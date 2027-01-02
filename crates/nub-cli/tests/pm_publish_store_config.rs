//! Publish + store/config family verbs end-to-end through the real binary:
//! `nub pack`, `nub publish --dry-run`, `nub store path`, and the
//! npmrc-first `config get`/`set` routing. All offline (pack/publish
//! --dry-run never touch the registry; store path only opens the local
//! store) — no `#[ignore]` legs.
//!
//! Every run asserts the brand boundary: no `aube`/`AUBE` token and no
//! engine doc URL may appear in stdout or stderr.

mod scratch;

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

/// A new folder in the test's own temp folder (never under $HOME, so
/// manifest/lockfile walk-ups can't escape into stray ancestors).
fn pm_tmpdir(tag: &str) -> PathBuf {
    use std::sync::atomic::{AtomicU64, Ordering};
    static N: AtomicU64 = AtomicU64::new(0);
    let dir = scratch::dir().join(format!(
        "nub-pmfam-{tag}-{}-{}",
        std::process::id(),
        N.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// One invocation context: a project dir plus a user's home of its own.
struct Ctx {
    project: PathBuf,
    home: PathBuf,
}

impl Ctx {
    fn new(tag: &str, manifest: &str) -> Self {
        let project = pm_tmpdir(tag);
        let home = pm_tmpdir(&format!("{tag}-home"));
        std::fs::write(project.join("package.json"), manifest).unwrap();
        Ctx { project, home }
    }

    fn run(&self, args: &[&str]) -> (String, String, i32) {
        self.run_env_in(&self.project, args, &[])
    }

    /// Like [`Ctx::run`], from an explicit working directory. Store resolution
    /// walks UP from the cwd, so a test that must distinguish "anchored at the
    /// project root" from "anchored at the cwd" has to invoke from somewhere
    /// other than the root itself.
    fn run_in(&self, cwd: &Path, args: &[&str]) -> (String, String, i32) {
        self.run_env_in(cwd, args, &[])
    }

    /// Like [`Ctx::run`], with extra environment variables.
    fn run_env(&self, args: &[&str], envs: &[(&str, &str)]) -> (String, String, i32) {
        self.run_env_in(&self.project, args, envs)
    }

    /// The one spawn site: an explicit working directory plus extra environment.
    fn run_env_in(
        &self,
        cwd: &Path,
        args: &[&str],
        envs: &[(&str, &str)],
    ) -> (String, String, i32) {
        let mut cmd = scratch::nub();
        cmd.args(args)
            .current_dir(cwd)
            // The fixture pins a differing `nub@<v>` to exercise nub identity, not
            // the self-shim — opt out so a PM verb doesn't provision that nub.
            .env("NUB_SELF_SHIM", "0")
            .envs(scratch::home_env(&self.home));
        for (name, value) in envs {
            cmd.env(name, value);
        }
        let out = cmd.output().expect("failed to spawn nub");
        let stdout = String::from_utf8_lossy(&out.stdout).to_string();
        let stderr = String::from_utf8_lossy(&out.stderr).to_string();
        assert_brand_clean(args, &stdout, &stderr);
        (stdout, stderr, out.status.code().unwrap_or(-1))
    }
}

/// The hard requirement: no engine branding and no engine doc URLs in
/// anything nub prints. Real on-disk paths under an `aube`-named segment
/// can't occur here because every test isolates HOME/XDG into fresh roots
/// whose paths carry no such segment.
fn assert_brand_clean(args: &[&str], stdout: &str, stderr: &str) {
    for (stream, text) in [("stdout", stdout), ("stderr", stderr)] {
        assert!(
            !text.to_lowercase().contains("aube"),
            "`nub {}` leaked engine branding on {stream}:\n{text}",
            args.join(" ")
        );
        assert!(
            !text.contains("jdx.dev"),
            "`nub {}` leaked an engine doc URL on {stream}:\n{text}",
            args.join(" ")
        );
    }
}

fn read(path: &Path) -> String {
    std::fs::read_to_string(path).unwrap_or_default()
}

const MANIFEST: &str = r#"{"name":"pmfam-fixture","version":"1.2.3","files":["index.js"]}"#;

/// A workspace in which `@acme/b` depends on `@acme/a`, and `n` has no version.
fn packable(manager: &str) -> Ctx {
    let mut root = serde_json::json!({ "name": "app", "version": "1.0.0", "private": true,
        "files": [], "workspaces": ["packages/*"] });
    if !manager.is_empty() {
        root["packageManager"] = manager.into();
    }
    let ctx = Ctx::new("pack", &root.to_string());
    if manager.starts_with("pnpm") {
        let yaml = ctx.project.join("pnpm-workspace.yaml");
        std::fs::write(yaml, "packages: ['packages/*']\n").unwrap();
    }
    for (folder, manifest) in [
        ("a", r#"{"name":"@acme/a","version":"1.2.0"}"#),
        (
            "b",
            r#"{"name":"@acme/b","version":"2.0.0","private":true,"dependencies":{"@acme/a":"workspace:*"}}"#,
        ),
        ("n", r#"{"name":"n"}"#),
    ] {
        let dir = ctx.project.join("packages").join(folder);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("package.json"), manifest).unwrap();
        std::fs::write(dir.join("index.js"), "").unwrap();
    }
    ctx
}

/// Scripts read `pack --json`, so it has the shape that the project's own package manager
/// prints. pnpm prints one package as an object and several as a list. npm prints a list,
/// and since 12 an object with the packages by name. Yarn and Bun have nothing like it.
#[test]
fn pack_prints_the_json_that_the_projects_package_manager_does() {
    for (manager, shape) in [
        ("", "pnpm"),
        ("pnpm@10.34.10", "pnpm"),
        ("pnpm@12.30.1", "pnpm"),
        ("npm@11.21.3", "list"),
        ("npm@12.0.0", "by name"),
        ("yarn@4.19.0", "list"),
        ("bun@1.5.0", "list"),
    ] {
        let ctx = packable(manager);
        let pack = |args: &[&str]| -> serde_json::Value {
            let args = [&["pack", "--json"], args].concat();
            let (stdout, stderr, code) = ctx.run(&args);
            assert_eq!(code, 0, "{manager}: {stdout}\n{stderr}");
            serde_json::from_str(&stdout)
                .unwrap_or_else(|e| panic!("{manager} {args:?} must print JSON ({e}): {stdout}"))
        };
        let is_pnpm = shape == "pnpm";
        let tarball = ctx.project.join("acme-a-1.2.0.tgz");
        for is_dry in [false, true] {
            let one = pack(&["--filter", "@acme/a", "--dry-run"][..2 + usize::from(is_dry)]);
            let a = match shape {
                "pnpm" => &one,
                "list" => &one[0],
                _ => &one["@acme/a"],
            };
            assert_eq!(a["name"], "@acme/a", "{manager}: {one}");
            // npm names the file alone, wherever it is.
            let filename = match is_pnpm {
                true => tarball.to_str().unwrap(),
                false => "acme-a-1.2.0.tgz",
            };
            assert_eq!(a["filename"], filename, "{manager}: {one}");
            assert_eq!(a["files"][0]["path"], "index.js", "{manager}: {one}");
            // pnpm has them for a tarball that it wrote.
            let bytes = std::fs::read(&tarball).unwrap();
            let archive = match is_pnpm && is_dry {
                true => [serde_json::Value::Null, serde_json::Value::Null],
                false => [
                    aube_store::sha512_integrity(&bytes).into(),
                    bytes.len().into(),
                ],
            };
            assert_eq!(
                [&a["integrity"], &a["size"]],
                [&archive[0], &archive[1]],
                "{manager}: {one}"
            );
        }

        // A person reads where the tarball is, in every project.
        let (stdout, _, _) = ctx.run(&["pack", "--filter", "@acme/a"]);
        assert!(
            stdout.contains(tarball.to_str().unwrap()),
            "{manager}: {stdout}"
        );

        let all = pack(&["-r", "--dry-run"]);
        let last = match shape {
            "by name" => &all["@acme/b"],
            _ => &all[2],
        };
        assert_eq!(last["version"], "2.0.0", "{manager}: {all}");
        // The manifest in the tarball, which has a version for `workspace:*`.
        let depends = &last["manifest"]["dependencies"]["@acme/a"];
        assert_eq!(
            depends.as_str(),
            is_pnpm.then_some("1.2.0"),
            "{manager}: {all}"
        );
    }
}

/// Every tarball goes where the command was started, by `--out` or `--pack-destination`
/// from there, and the report names it so that a script finds it.
#[test]
fn pack_writes_the_tarballs_where_the_command_was_started() {
    fn files(dir: &Path, found: &mut Vec<PathBuf>) {
        for entry in std::fs::read_dir(dir).unwrap().flatten() {
            match entry.path() {
                path if path.is_dir() => files(&path, found),
                path => found.push(path),
            }
        }
    }
    let ctx = packable("");
    let mut sources = Vec::new();
    files(&ctx.project, &mut sources);
    for (started_in, args, expected) in [
        ("packages/a", &["pack"][..], &["acme-a-1.2.0.tgz"][..]),
        ("packages/a", &["pack", "--out", "my.tgz"], &["my.tgz"]),
        (
            "packages/a",
            &["pack", "--out", "./x/%s-%v.tgz"],
            &["x/acme-a-1.2.0.tgz"],
        ),
        ("", &["pack", "--filter", "@acme/a"], &["acme-a-1.2.0.tgz"]),
        (
            "packages/b",
            &["pack", "--filter", "@acme/a"],
            &["acme-a-1.2.0.tgz"],
        ),
        (
            "",
            &["-r", "pack", "--out", "x/%s.tgz"],
            &["x/acme-a.tgz", "x/acme-b.tgz", "x/app.tgz"],
        ),
        (
            "",
            &["pack", "-r", "--pack-destination", "./x"],
            &[
                "x/acme-a-1.2.0.tgz",
                "x/acme-b-2.0.0.tgz",
                "x/app-1.0.0.tgz",
            ],
        ),
        ("", &["pack", "--filter", "n"], &[]),
        ("", &["pack", "--filter", "nobody"], &[]),
    ] {
        let dir = ctx.project.join(started_in);
        let (stdout, stderr, code) = ctx.run_in(&dir, args);
        assert_eq!(code, 0, "{args:?}: {stdout}\n{stderr}");
        let mut written = Vec::new();
        files(&ctx.project, &mut written);
        written.retain(|file| !sources.contains(file));
        written.sort();
        let at = |file: &str| -> PathBuf { dir.join(file).components().collect() };
        let expected: Vec<PathBuf> = expected.iter().map(|file| at(file)).collect();
        assert_eq!(written, expected, "{args:?}: {stdout}\n{stderr}");

        // As text, since a path equals the same one with a `.` in it.
        let named = stdout.lines().map(str::trim);
        let mut named: Vec<String> = named
            .filter(|line| line.ends_with(".tgz"))
            .map(|line| match Path::new(line).is_absolute() {
                true => line.to_string(),
                false => at(line).display().to_string(),
            })
            .collect();
        named.sort();
        let paths = expected.iter().map(|path| path.display().to_string());
        assert_eq!(named, paths.collect::<Vec<_>>(), "{args:?}: {stdout}");
        assert_eq!(
            expected.is_empty(),
            stderr.contains("No projects matched") || stderr.contains("There are no packages"),
            "{args:?}: {stderr}"
        );
        written
            .iter()
            .for_each(|file| std::fs::remove_file(file).unwrap());
    }
    for args in [
        &["pack", "--out", "x.tgz", "--pack-destination", "x"][..],
        &["pack", "--out", ".."],
    ] {
        let (_, stderr, code) = ctx.run_in(&ctx.project.join("packages/a"), args);
        assert!(code != 0 && stderr.contains("--out"), "{args:?}: {stderr}");
    }

    // A published folder gets its own tarball, unless a filter selected the project.
    let ctx = packable("pnpm@10.34.10");
    let manifest = r#"{"name":"@acme/a","version":"1.2.0","publishConfig":{"directory":"dist"}}"#;
    let project = ctx.project.join("packages/a");
    std::fs::create_dir_all(project.join("dist")).unwrap();
    for file in ["package.json", "dist/package.json"] {
        std::fs::write(project.join(file), manifest).unwrap();
    }
    for (args, expected) in [
        (&["pack"][..], "dist/acme-a-1.2.0.tgz"),
        (&["pack", "--filter", "@acme/a"], "acme-a-1.2.0.tgz"),
    ] {
        let (stdout, stderr, code) = ctx.run_in(&project, args);
        assert_eq!(code, 0, "{args:?}: {stdout}\n{stderr}");
        assert!(project.join(expected).is_file(), "{args:?}: {stdout}");
    }
}

/// The tarball is written all the same, as npm does, so the warning is all that
/// tells a broken package from a fresh clone apart.
#[test]
fn packing_without_the_bundled_dependencies_installed_warns() {
    let ctx = Ctx::new(
        "pack-bundle",
        r#"{"name":"pmfam-bundle","version":"1.0.0","dependencies":{"here":"1","gone":"1"},"optionalDependencies":{"opt":"1"},"bundleDependencies":["here","gone","opt"]}"#,
    );
    let here = ctx.project.join("node_modules/here");
    std::fs::create_dir_all(&here).unwrap();
    std::fs::write(
        here.join("package.json"),
        r#"{"name":"here","version":"1.0.0","dependencies":{"nested":"1"}}"#,
    )
    .unwrap();

    let publish = ["publish", "--dry-run", "--no-git-checks", "--json"];
    for args in [&["pack", "--json"][..], &publish] {
        let (stdout, stderr, code) = ctx.run(args);
        assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
        assert!(
            stderr.contains("not installed, so the tarball lacks them: gone. Run `nub install`"),
            "{args:?} must name what is missing: {stderr}"
        );
        assert_eq!(stderr.matches("tarball lacks").count(), 1, "{stderr}");
        serde_json::from_str::<serde_json::Value>(&stdout)
            .unwrap_or_else(|e| panic!("{args:?} stdout must stay JSON ({e}): {stdout}"));
    }
}

/// An install copies an injected workspace member into the virtual store, by the
/// manifest it is developed with. The tarball gets the same member either way.
#[test]
fn an_injected_workspace_member_is_bundled_like_a_linked_one() {
    let packed = |injected: bool| {
        let (ctx, app) = workspace("pack-injected");
        let app_manifest = format!(
            r#"{{"name":"app","version":"1.0.0","dependencies":{{"ui":"workspace:*"}},"bundleDependencies":["ui"],"dependenciesMeta":{{"ui":{{"injected":{injected}}}}}}}"#
        );
        for (path, contents) in [
            ("app/package.json", app_manifest.as_str()),
            (
                "ui/package.json",
                r#"{"name":"ui","version":"1.2.0","main":"src/index.js","files":["*.md"],"dependencies":{"leaf":"workspace:^"},"publishConfig":{"main":"dist/index.js"}}"#,
            ),
            ("ui/src/index.js", ""),
            ("ui/dist/index.js", ""),
            ("leaf/package.json", r#"{"name":"leaf","version":"3.1.0"}"#),
        ] {
            let path = ctx.project.join("packages").join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, contents).unwrap();
        }
        let (stdout, stderr, code) = ctx.run(&["install"]);
        assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
        let installed = app.join("node_modules/ui").canonicalize().unwrap();
        let source = ctx.project.join("packages/ui").canonicalize().unwrap();
        assert_eq!(installed != source, injected, "{}", installed.display());

        let (stdout, stderr, code) = ctx.run_in(&app, &["pack", "--json"]);
        assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
        let json: serde_json::Value = serde_json::from_str(&stdout).unwrap();
        let files = json["files"].as_array().expect("the packed files");
        files
            .iter()
            .map(|file| file["path"].as_str().unwrap().to_string())
            .collect::<Vec<_>>()
    };
    let expected = [
        "node_modules/leaf/package.json",
        "node_modules/ui/dist/index.js",
        "node_modules/ui/package.json",
        "package.json",
    ];
    assert_eq!(packed(false), expected);
    assert_eq!(packed(true), expected);
}

/// What serves only a project's own checkout stays out of the package where pnpm
/// takes it out, which is in no other project.
#[test]
fn a_pnpm_project_is_packed_without_its_own_scripts_and_settings() {
    let source = serde_json::json!({
        "name": "acme-lib",
        "version": "1.0.0",
        "packageManager": "",
        "scripts": {
            "prepublish": "node 1", "prepublishOnly": "node 1", "prepack": "node -v",
            "prepare": "node -v", "postpack": "node -v", "publish": "node 1",
            "postpublish": "node 1", "postinstall": "node -v", "build": "node 1",
        },
        "pnpm": { "overrides": {} },
    });
    let packed = |manager: &str, yaml: &str| {
        let mut manifest = source.clone();
        manifest["packageManager"] = manager.into();
        let ctx = Ctx::new("pack-own", &manifest.to_string());
        if !yaml.is_empty() {
            std::fs::write(ctx.project.join("pnpm-workspace.yaml"), yaml).unwrap();
        }
        let (stdout, stderr, code) = ctx.run(&["pack"]);
        assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
        let sent = scratch::command("tar")
            .args(["-xzOf", "acme-lib-1.0.0.tgz", "package/package.json"])
            .current_dir(&ctx.project)
            .output()
            .unwrap();
        let sent: serde_json::Value = serde_json::from_slice(&sent.stdout).unwrap();
        (manifest, sent)
    };

    for manager in ["pnpm@10.34.4", "pnpm@11.29.1", "pnpm@12.30.1"] {
        let (mut expected, sent) = packed(manager, "");
        let fields = expected.as_object_mut().unwrap();
        fields.shift_remove("packageManager");
        fields.shift_remove("pnpm");
        fields["scripts"] = serde_json::json!({
            "prepublish": "node 1", "postinstall": "node -v", "build": "node 1",
        });
        assert_eq!(sent, expected, "{manager}");
    }

    let (mut expected, sent) = packed("pnpm@11.29.1", "skipManifestObfuscation: true\n");
    expected.as_object_mut().unwrap().shift_remove("pnpm");
    assert_eq!(sent, expected, "with skipManifestObfuscation");

    let (expected, sent) = packed("npm@12.2.3", "");
    assert_eq!(sent, expected, "npm");
}

/// `nub publish --dry-run` runs the full pre-publish chain (archive build
/// included) without any network and exits 0; nothing is uploaded, no
/// tarball is left behind.
#[test]
fn publish_dry_run_stays_offline_and_exits_clean() {
    let ctx = Ctx::new("publish-dry", MANIFEST);
    std::fs::write(ctx.project.join("index.js"), "module.exports = 1;\n").unwrap();

    // --no-git-checks: the temp dir may live inside an unrelated git
    // worktree on a non-release branch; the gate under test is dry-run.
    let (stdout, stderr, code) = ctx.run(&["publish", "--dry-run", "--no-git-checks", "--json"]);
    assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
    let json: serde_json::Value = serde_json::from_str(&stdout)
        .unwrap_or_else(|e| panic!("publish --json stdout must be JSON ({e}): {stdout}"));
    assert_eq!(json["name"].as_str(), Some("pmfam-fixture"), "{stdout}");
    assert_eq!(json["version"].as_str(), Some("1.2.3"), "{stdout}");
}

/// A registry that has no package and takes every one: its url, and the method,
/// path, token, way to log in and dist-tag of each request.
fn registry() -> (String, Arc<Mutex<Vec<String>>>) {
    registry_with(None)
}

/// [`registry`], with this answer to every read. The first request for `cut-off` gets
/// none. The answer to a write is that to the start of a web login.
fn registry_with(packument: Option<serde_json::Value>) -> (String, Arc<Mutex<Vec<String>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/", listener.local_addr().unwrap());
    let started = serde_json::json!({
        "loginUrl": format!("{url}login"), "doneUrl": format!("{url}-/v1/done"),
    });
    let seen = Arc::new(Mutex::new(Vec::new()));
    let log = seen.clone();
    std::thread::spawn(move || {
        let mut cut_off = false;
        for stream in listener.incoming() {
            let mut stream = BufReader::new(stream.unwrap());
            let mut line = String::new();
            stream.read_line(&mut line).unwrap();
            let request = line.trim_end_matches(" HTTP/1.1\r\n").to_string();
            if request.ends_with("cut-off") && !std::mem::replace(&mut cut_off, true) {
                continue;
            }
            let (mut token, mut login, mut length) = (String::new(), String::new(), 0);
            loop {
                line.clear();
                stream.read_line(&mut line).unwrap();
                match line.trim_end().split_once(": ") {
                    None => break,
                    Some((name, value)) => match name.to_ascii_lowercase().as_str() {
                        "authorization" => token = value.replace("Bearer ", " with "),
                        "npm-auth-type" => login = format!(" by {value}"),
                        "content-length" => length = value.parse().unwrap(),
                        _ => {}
                    },
                }
            }
            let mut body = vec![0; length];
            stream.read_exact(&mut body).unwrap();
            let body: serde_json::Value = serde_json::from_slice(&body).unwrap_or_default();
            let tags = body["dist-tags"].as_object().into_iter().flatten();
            let tag: String = tags.map(|(tag, _)| format!(" as {tag}")).collect();
            let (status, answer) = match (request.starts_with("GET"), &packument) {
                (true, Some(packument)) => ("200 OK", packument.to_string()),
                (true, None) => ("404 Not Found", "{}".to_string()),
                (false, _) => ("201 Created", started.to_string()),
            };
            log.lock()
                .unwrap()
                .push(format!("{request}{token}{login}{tag}"));
            let head = format!(
                "content-type: application/json\r\ncontent-length: {}\r\nconnection: close",
                answer.len()
            );
            let _ = write!(
                stream.get_mut(),
                "HTTP/1.1 {status}\r\n{head}\r\n\r\n{answer}"
            );
        }
    });
    (url, seen)
}

/// `registry=${VAR}` with a variable that is empty sends a package nowhere, neither to
/// npm's registry nor to the one of another file. `--registry` still names one.
#[test]
fn a_registry_that_is_no_address_gets_no_package() {
    let (url, seen) = registry();
    let ctx = Ctx::new("publish-blank", MANIFEST);
    std::fs::write(ctx.project.join("index.js"), "").unwrap();
    let blank = "the `registry` setting is empty";
    let own = format!("registry={url}");
    for (user, project, error) in [
        ("registry=${NPM_REGISTRY}", "", blank),
        (own.as_str(), "registry=", blank),
        (
            own.as_str(),
            "registry=nowhere",
            "`nowhere/` is not the address",
        ),
    ] {
        let login = format!("{user}\n{}:_authToken=t\n", &url["http:".len()..]);
        std::fs::write(ctx.home.join(".npmrc"), login).unwrap();
        std::fs::write(ctx.project.join(".npmrc"), project).unwrap();
        let empty = [("NPM_REGISTRY", "")];
        let publish = ["publish", "--no-git-checks"];
        for args in [
            &publish[..],
            &[&publish[..], &["--dry-run"]].concat()[..],
            &["unpublish", "pmfam-fixture@1.2.3"],
        ] {
            let (stdout, stderr, code) = ctx.run_env(args, &empty);
            assert_eq!(code, 1, "{user} {project} {args:?}\n{stdout}\n{stderr}");
            assert!(
                stderr.contains(error),
                "{user} {project} {args:?}\n{stderr}"
            );
        }
        assert_eq!(std::mem::take(&mut *seen.lock().unwrap()), [""; 0]);
        let typed = [&publish[..], &["--registry", &url]].concat();
        let (stdout, stderr, code) = ctx.run_env(&typed, &empty);
        assert_eq!(code, 0, "{user} {project}\n{stdout}\n{stderr}");
        let sent = std::mem::take(&mut *seen.lock().unwrap());
        let sent = sent.last().map(String::as_str);
        assert_eq!(sent, Some("PUT /pmfam-fixture with t as latest"));
    }
}

/// What reads from a blank `registry` does what the project's package manager does: Bun
/// and Yarn 1 ask npm's registry, the others none.
#[test]
fn a_blank_registry_is_not_read_from_or_stands_for_npms() {
    let install = &["install", "--no-frozen-lockfile"][..];
    let view = &["view", "dep"][..];
    for (manager, commands, asks) in [
        (
            concat!("nub@", env!("CARGO_PKG_VERSION")),
            &[install, view][..],
            false,
        ),
        ("npm@11.6.0", &[install, view], false),
        ("pnpm@11.29.1", &[install, view], false),
        ("bun@1.3.14", &[install, view], true),
        // It has no `yarn.lock`, and Nub writes none.
        ("yarn@1.22.22", &[view], true),
    ] {
        let manifest = serde_json::json!({
            "name": "app", "packageManager": manager, "dependencies": { "dep": "1.0.0" },
        });
        let ctx = Ctx::new("registry-blank", &manifest.to_string());
        // No package is in this scope, so its registry isn't asked either.
        let user = "registry=https://registry.example.com/\n\
                    @acme:registry=https://acme.example.com/\n";
        std::fs::write(ctx.home.join(".npmrc"), user).unwrap();
        std::fs::write(ctx.project.join(".npmrc"), "registry=\n").unwrap();
        for command in commands {
            // It hears which hosts are asked, and gives no answer of theirs.
            let (proxy, seen) = registry();
            let env = [("HTTPS_PROXY", &*proxy), ("npm_config_fetch_retries", "0")];
            let (_, stderr, code) = ctx.run_env(command, &env);
            assert_ne!(code, 0, "{manager} {command:?}\n{stderr}");
            let no_address = stderr.contains("HTTP error: builder error");
            assert_eq!(no_address, !asks, "{manager} {command:?}\n{stderr}");
            let seen = seen.lock().unwrap();
            let npm = |request: &String| request == "CONNECT registry.npmjs.org:443";
            let as_expected = seen.is_empty() != asks && seen.iter().all(npm);
            assert!(as_expected, "{manager} {command:?}: {seen:?}\n{stderr}");
        }
    }
}

/// Bun and Yarn 1 read from npm's registry where `registry` is set to nothing. What would
/// change something there stops, as `publish` does, unless the scope has its own.
#[test]
fn a_blank_registry_is_not_written_to_as_npms() {
    let own = registry();
    let user = format!(
        "registry=https://registry.example.com/\n@acme:registry={}\n",
        own.0
    );
    for manager in ["bun@1.3.14", "yarn@1.22.22"] {
        let manifest = serde_json::json!({ "name": "app", "packageManager": manager });
        let ctx = Ctx::new("registry-blank-write", &manifest.to_string());
        std::fs::write(ctx.home.join(".npmrc"), &user).unwrap();
        std::fs::write(ctx.project.join(".npmrc"), "registry=\n").unwrap();
        let (proxy, seen) = registry();
        let env = [("HTTPS_PROXY", &*proxy), ("npm_config_fetch_retries", "0")];
        for command in [
            "dist-tag add dep@1.0.0 next",
            "dist-tag rm dep next",
            "owner add dep octocat",
            "owner rm dep octocat",
            // Stops before it waits for a password.
            "token create",
            "token revoke abcdef",
            "deprecate dep old",
            "undeprecate dep",
            "unpublish dep@1.0.0",
            "login",
        ] {
            let args: Vec<&str> = command.split(' ').collect();
            let (_, stderr, code) = ctx.run_env(&args, &env);
            assert_ne!(code, 0, "{manager} {command}\n{stderr}");
            let stopped = stderr.contains("the `registry` setting is empty");
            assert!(stopped, "{manager} {command}\n{stderr}");
        }
        assert_eq!(*seen.lock().unwrap(), [""; 0], "{manager}");

        let (_, stderr, code) = ctx.run(&["dist-tag", "add", "@acme/ui@1.0.0", "next"]);
        assert_eq!(code, 0, "{manager}\n{stderr}");
        let written = std::mem::take(&mut *own.1.lock().unwrap());
        assert_eq!(
            written,
            ["PUT /-/package/@acme%2Fui/dist-tags/next"],
            "{manager}"
        );
    }
}

/// One without a scheme has the login first, where nothing else takes it out.
#[test]
fn a_proxy_that_is_no_address_is_named_without_its_login() {
    let ctx = Ctx::new("proxy-no-address", MANIFEST);
    let npmrc = format!(
        "registry={}\nhttps-proxy=octocat:hunter2@proxy.example.com:port\n",
        registry().0
    );
    std::fs::write(ctx.home.join(".npmrc"), npmrc).unwrap();
    let (_, stderr, _) = ctx.run(&["view", "dep"]);
    let named = stderr.contains("ignoring https-proxy \"proxy.example.com:port\"");
    assert!(named && !stderr.contains("hunter2"), "{stderr}");
}

/// A registry set for a scope, by the package or by the configuration, says where
/// the scope's packages go. No other registry hears of one, whatever the options say.
#[test]
fn a_scoped_package_goes_to_the_registry_of_its_scope() {
    let (default, own) = (registry(), registry());
    for (publish_config, scope, place) in [
        (
            serde_json::json!({ "@acme:registry": own.0, "registry": default.0 }),
            String::new(),
            "`publishConfig`",
        ),
        (
            serde_json::json!({ "access": "public" }),
            format!("@acme:registry={}\n", own.0),
            "the configuration",
        ),
    ] {
        let member = serde_json::json!({
            "name": "@acme/ui", "version": "1.0.0", "publishConfig": publish_config,
        });
        let root = r#"{"name":"root","private":true,"workspaces":["ui"]}"#;
        let ctx = Ctx::new("publish-scope", root);
        let ui = ctx.project.join("ui");
        std::fs::create_dir_all(&ui).unwrap();
        std::fs::write(ui.join("package.json"), member.to_string()).unwrap();
        let token = |url: &str, token| format!("{}:_authToken={token}\n", &url["http:".len()..]);
        let tokens = token(&default.0, "default") + &token(&own.0, "own");
        let npmrc = format!("registry={}\n{scope}{tokens}", default.0);
        std::fs::write(ctx.project.join(".npmrc"), npmrc).unwrap();

        let typed = ["--registry", default.0.as_str()];
        let commands: [(&Path, &[&str], bool); 4] = [
            (&ui, &[], false),
            (&ui, &typed, true),
            (&ctx.project, &["-r"], false),
            (&ctx.project, &["-r", typed[0], typed[1]], true),
        ];
        for (dir, options, overruled) in commands {
            let args = [&["publish", "--no-git-checks"], options].concat();
            let (stdout, stderr, code) = ctx.run_in(dir, &[&args[..], &["--dry-run"]].concat());
            assert_eq!(code, 0, "{place}, {args:?}\n{stderr}");
            assert!(
                stdout.contains(&format!("would PUT to {}@acme%2Fui", own.0)),
                "{place}, {args:?}\n{stdout}"
            );
            own.1.lock().unwrap().clear();
            let (_, stderr, code) = ctx.run_in(dir, &args);
            assert_eq!(code, 0, "{place}, {args:?}\n{stderr}");
            let sent = own.1.lock().unwrap().clone();
            assert!(
                sent.contains(&"PUT /@acme%2Fui with own as latest".to_string()),
                "{place}, {args:?}: {sent:?}\n{stderr}"
            );
            let reason = format!("not to `--registry`, because `@acme:registry` is set in {place}");
            assert_eq!(stderr.contains(&reason), overruled, "{args:?}\n{stderr}");
            let code = "WARN_NUB_PUBLISH_REGISTRY_OVERRULED";
            assert_eq!(stderr.contains(code), overruled, "{args:?}\n{stderr}");
        }
        // `unpublish` takes it from there, unless told otherwise. A package of
        // another name isn't this one.
        let other = if scope.is_empty() { &default.0 } else { &own.0 };
        for (package, from) in [
            (&[][..], &own.0),
            (&["@acme/ui@1.0.0"], &own.0),
            (&["@acme/ui@1.0.0", typed[0], typed[1]], &default.0),
            (&["@acme/other@1.0.0"], other),
        ] {
            let args = [&["unpublish", "--dry-run"], package].concat();
            let (stdout, stderr, code) = ctx.run_in(&ui, &args);
            assert_eq!(code, 0, "{place}, {args:?}\n{stderr}");
            assert!(
                stdout.contains(&format!("would unpublish from {from})")),
                "{place}, {args:?}\n{stdout}"
            );
        }
    }
    assert_eq!(*default.1.lock().unwrap(), Vec::<String>::new());
}

/// `publish` and `unpublish` agree on the registry. `--registry` with the address
/// that `publishConfig` has changes nothing, and it counts where the scope's own is
/// empty or the one that installs from JSR use.
#[test]
fn a_typed_registry_that_changes_nothing_or_has_no_rival() {
    let (own, typed) = ("https://own.example.com/", "https://typed.example.com/");
    let scoped = "@acme:registry=https://scope.example.com/\n";
    for (name, publish_config, npmrc, option, expected) in [
        (
            "@acme/ui",
            serde_json::json!({ "registry": own }),
            scoped,
            "",
            own,
        ),
        (
            "@acme/ui",
            serde_json::json!({ "registry": own }),
            scoped,
            own,
            own,
        ),
        (
            "@acme/ui",
            serde_json::json!({}),
            "@acme:registry=\n",
            typed,
            typed,
        ),
        ("@jsr/acme__ui", serde_json::json!({}), "", typed, typed),
    ] {
        let manifest = serde_json::json!({
            "name": name, "version": "1.0.0", "publishConfig": publish_config,
        });
        let ctx = Ctx::new("publish-typed", &manifest.to_string());
        std::fs::write(ctx.project.join(".npmrc"), npmrc).unwrap();
        for command in ["publish", "unpublish"] {
            let mut args = vec![command, "--dry-run"];
            if command == "publish" {
                args.push("--no-git-checks");
            }
            if !option.is_empty() {
                args.extend(["--registry", option]);
            }
            let (stdout, stderr, code) = ctx.run(&args);
            assert_eq!(code, 0, "{name}, {npmrc:?}, {args:?}\n{stderr}");
            assert!(
                stdout.contains(expected),
                "{name}, {npmrc:?}, {args:?}\n{stdout}"
            );
        }
    }
}

/// The `package.json` that is published says where a package is, and not the
/// project's own: the other registry can have the same version of the same name.
#[test]
fn a_packed_folder_says_where_its_package_is() {
    let default = registry_with(Some(serde_json::json!({
        "name": "@acme/ui", "_rev": "1", "versions": { "1.0.0": {} },
    })));
    let own = registry();
    let root = r#"{"name":"root","private":true,"packageManager":"pnpm@10.34.4"}"#;
    let ctx = Ctx::new("publish-folder", root);
    std::fs::write(ctx.project.join("pnpm-workspace.yaml"), "packages: [ui]\n").unwrap();
    let ui = ctx.project.join("ui");
    std::fs::create_dir_all(ui.join("dist")).unwrap();
    let project = serde_json::json!({
        "name": "@acme/ui", "version": "0.0.0", "publishConfig": { "directory": "dist" },
    });
    std::fs::write(ui.join("package.json"), project.to_string()).unwrap();
    let packed = |registry: &str| {
        let packed = serde_json::json!({
            "name": "@acme/ui", "version": "1.0.0", "publishConfig": { "@acme:registry": registry },
        });
        std::fs::write(ui.join("dist/package.json"), packed.to_string()).unwrap();
    };
    let token = |url: &str| format!("{}:_authToken=t\n", &url["http:".len()..]);
    let npmrc = format!(
        "registry={}\n{}{}",
        default.0,
        token(&default.0),
        token(&own.0)
    );
    std::fs::write(ctx.project.join(".npmrc"), &npmrc).unwrap();

    packed(&own.0);
    let (stdout, stderr, code) = ctx.run(&["publish", "-r", "--no-git-checks"]);
    assert_eq!(code, 0, "{stdout}\n{stderr}");
    let sent = own.1.lock().unwrap().clone();
    let put = "PUT /@acme%2Fui with t as latest";
    assert!(
        sent.iter().any(|request| request == put),
        "{sent:?}\n{stdout}"
    );

    let unpublish = |options: &[&str]| ctx.run_in(&ui, &[&["unpublish"], options].concat());
    for package in [&["--dry-run"][..], &["--dry-run", "@acme/ui@1.0.0"]] {
        let (stdout, stderr, code) = unpublish(package);
        assert_eq!(code, 0, "{package:?}\n{stderr}");
        let from = format!("@acme/ui@1.0.0 (dry run, would unpublish from {})", own.0);
        assert!(stdout.contains(&from), "{package:?}\n{stdout}");
    }

    // One that names no registry goes where the project's own says.
    for key in ["registry", "@acme:registry"] {
        let mut project = project.clone();
        project["publishConfig"][key] = own.0.as_str().into();
        std::fs::write(ui.join("package.json"), project.to_string()).unwrap();
        let built = r#"{ "name": "@acme/ui", "version": "1.0.0" }"#;
        std::fs::write(ui.join("dist/package.json"), built).unwrap();
        for args in [&["publish", "--no-git-checks"][..], &["unpublish"]] {
            let (stdout, stderr, code) = ctx.run_in(&ui, &[args, &["--dry-run"]].concat());
            assert_eq!(code, 0, "{key}, {args:?}\n{stderr}");
            assert!(stdout.contains(&own.0), "{key}, {args:?}\n{stdout}");
        }
    }
    std::fs::write(ui.join("package.json"), project.to_string()).unwrap();

    // A login in the address is printed nowhere, and a refused connection names it.
    let refused = "http://user:secret@127.0.0.1:1/";
    packed(refused);
    let refusing = format!("{npmrc}fetch-retries=0\n{}", token(refused));
    std::fs::write(ctx.project.join(".npmrc"), refusing).unwrap();
    let publish = ["publish", "--no-git-checks", "--dry-run"];
    let runs = [
        unpublish(&["--dry-run"]),
        unpublish(&[]),
        ctx.run_in(&ui, &publish),
        ctx.run_in(&ui, &publish[..2]),
    ];
    for (stdout, stderr, _) in runs {
        assert!(
            stderr.contains("127.0.0.1:1/") || stdout.contains("127.0.0.1:1/"),
            "{stderr}"
        );
        assert!(
            !format!("{stdout}{stderr}").contains("secret"),
            "{stdout}\n{stderr}"
        );
    }

    std::fs::remove_dir_all(ui.join("dist")).unwrap();
    for package in [&[][..], &["@acme/ui@1.0.0"]] {
        let (stdout, stderr, code) = unpublish(package);
        assert_ne!(code, 0, "{package:?}\n{stdout}");
        assert!(stderr.contains("--registry"), "{package:?}\n{stderr}");
    }
    let (stdout, stderr, code) = unpublish(&["--dry-run", "--registry", &own.0]);
    assert_eq!(code, 0, "{stderr}");
    assert!(stdout.contains(&own.0), "{stdout}");
    let deleted = |request: &String| request.starts_with("DELETE") || request.contains("-rev");
    assert!(
        !default.1.lock().unwrap().iter().any(deleted),
        "the other registry lost a version"
    );
}

/// A folder is published as its project is configured, like a build output that has
/// nothing but a `package.json`, unless it has an `.npmrc` or is another project's.
#[test]
fn a_published_folder_goes_to_the_registry_of_its_project() {
    let (project, own) = (registry(), registry());
    let npmrc = |registry: &str, token: &str| {
        format!(
            "registry={registry}\n{}:_authToken={token}\n",
            &registry["http:".len()..]
        )
    };
    let ctx = Ctx::new("publish-build-output", MANIFEST);
    std::fs::write(ctx.project.join(".npmrc"), npmrc(&project.0, "project")).unwrap();
    for (folder, configured) in [("dist", false), ("other", true)] {
        let dir = ctx.project.join(folder);
        std::fs::create_dir_all(&dir).unwrap();
        let manifest = format!(r#"{{"name":"{folder}","version":"1.0.0"}}"#);
        std::fs::write(dir.join("package.json"), manifest).unwrap();
        if configured {
            std::fs::write(dir.join(".npmrc"), npmrc(&own.0, "own")).unwrap();
        }
    }
    let elsewhere = pm_tmpdir("publish-elsewhere");
    let whole = ctx.project.to_str().unwrap();
    for (from, folder, to, sent) in [
        (
            &ctx.project,
            "./dist",
            &project.1,
            "PUT /dist with project as latest",
        ),
        (
            &ctx.project,
            "other",
            &own.1,
            "PUT /other with own as latest",
        ),
        (
            &elsewhere,
            whole,
            &project.1,
            "PUT /pmfam-fixture with project as latest",
        ),
    ] {
        let (_, stderr, code) = ctx.run_in(from, &["publish", "--no-git-checks", folder]);
        assert_eq!(code, 0, "{folder}\n{stderr}");
        let requests = to.lock().unwrap().clone();
        assert!(
            requests.contains(&sent.to_string()),
            "{folder}: {requests:?}"
        );
    }
}

/// `--tag`, then the package's own, then the project's setting, which each
/// package manager keeps in its own file. An unwanted `latest` reaches everybody.
#[test]
fn a_publish_takes_its_dist_tag_from_the_nearest_place_that_names_one() {
    let (url, seen) = registry();
    let (npm, p10, p11) = ("npm@12.2.3", "pnpm@10.34.4", "pnpm@11.29.1");
    for (manager, own, npmrc, yaml, typed, expected) in [
        (npm, None, "", "", None, "latest"),
        (npm, None, "tag=beta", "", None, "beta"),
        (npm, Some("next"), "tag=beta", "", None, "next"),
        (npm, Some("next"), "tag=beta", "", Some("rc"), "rc"),
        (p10, None, "tag=beta", "", None, "beta"),
        (p11, None, "tag=beta", "", None, "latest"),
        (p11, None, "", "tag: beta\n", None, "beta"),
        (p11, Some("next"), "", "tag: beta\n", None, "next"),
    ] {
        let mut manifest = serde_json::json!({
            "name": "acme-lib", "version": "1.0.0", "packageManager": manager,
        });
        if let Some(own) = own {
            manifest["publishConfig"] = serde_json::json!({ "tag": own });
        }
        let ctx = Ctx::new("publish-tag", &manifest.to_string());
        let token = format!("{}:_authToken=t", &url["http:".len()..]);
        let npmrc = format!("registry={url}\n{token}\n{npmrc}\n");
        std::fs::write(ctx.project.join(".npmrc"), &npmrc).unwrap();
        if !yaml.is_empty() {
            std::fs::write(ctx.project.join("pnpm-workspace.yaml"), yaml).unwrap();
        }
        let mut args = vec!["publish", "--no-git-checks"];
        args.extend(typed.iter().flat_map(|tag| ["--tag", tag]));
        seen.lock().unwrap().clear();
        let (_, stderr, code) = ctx.run(&args);
        let case = format!("{manager}, {own:?}, {npmrc:?}, {yaml:?}, {typed:?}");
        assert_eq!(code, 0, "{case}\n{stderr}");
        let sent = seen.lock().unwrap().clone();
        assert_eq!(
            sent.last().map(String::as_str),
            Some(format!("PUT /acme-lib with t as {expected}").as_str()),
            "{case}: {sent:?}"
        );
    }
}

/// A recursive publish takes a package's own siblings first, so the registry
/// never offers one whose dependency is not there yet.
#[test]
fn a_recursive_publish_takes_dependencies_first() {
    let root = r#"{"name":"root","version":"1.0.0","private":true,"workspaces":["packages/*"]}"#;
    let ctx = Ctx::new("publish-order", root);
    for (name, fields) in [
        ("a", r#","dependencies":{"c":"workspace:^"}"#),
        ("b", ""),
        ("c", r#","peerDependencies":{"b":"^1.0.0"}"#),
    ] {
        let dir = ctx.project.join("packages").join(name);
        std::fs::create_dir_all(&dir).unwrap();
        let manifest = format!(r#"{{"name":"{name}","version":"1.0.0"{fields}}}"#);
        std::fs::write(dir.join("package.json"), manifest).unwrap();
    }
    let args = ["publish", "-r", "--dry-run", "--no-git-checks", "--json"];
    let (stdout, stderr, code) = ctx.run(&args);
    assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
    let json: serde_json::Value = serde_json::from_str(&stdout)
        .unwrap_or_else(|e| panic!("publish --json stdout must be JSON ({e}): {stdout}"));
    let names: Vec<_> = json
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["name"].as_str())
        .collect();
    assert_eq!(names, [Some("b"), Some("c"), Some("a")], "{stdout}");
}

/// `nub store path` prints the resolved store-version dir — under nub's
/// embedder defaults that is `$XDG_DATA_HOME/nub/store/v1`, never an
/// `aube`-named location.
#[test]
fn store_path_prints_the_nub_namespaced_store() {
    let ctx = Ctx::new("store-path", MANIFEST);
    let (stdout, stderr, code) = ctx.run(&["store", "path"]);
    assert_eq!(code, 0, "stderr: {stderr}");
    // Separator-normalize before comparing: on Windows the engine prints
    // native `\` components while the expectation is joined with `/`.
    let expected = ctx.home.join(".local/share/nub/store/v1");
    assert_eq!(
        stdout.trim().replace('\\', "/"),
        expected.to_string_lossy().replace('\\', "/"),
        "store path must resolve through nub's storeDir default"
    );
}

/// `nub config path` prints the global settings file under the resolved config
/// home. The fixture never creates it: the path must print for a machine with no
/// settings yet (`$EDITOR "$(nub config path)"`), and printing it must not
/// materialize the file. The `c` alias reaches the same subcommand.
#[test]
fn config_path_prints_the_unwritten_global_settings_file() {
    let ctx = Ctx::new("config-path", MANIFEST);
    let expected = ctx.home.join(".config/nub/nub.jsonc");

    let (stdout, stderr, code) = ctx.run(&["config", "path"]);
    assert_eq!(code, 0, "stderr: {stderr}");
    assert_eq!(
        stdout.trim().replace('\\', "/"),
        expected.to_string_lossy().replace('\\', "/"),
        "config path must resolve through nub's config home"
    );
    assert!(
        !expected.exists(),
        "printing the path must not create the settings file"
    );

    let (alias_stdout, alias_stderr, alias_code) = ctx.run(&["c", "path"]);
    assert_eq!(alias_code, 0, "stderr: {alias_stderr}");
    assert_eq!(
        alias_stdout, stdout,
        "the `c` alias must print the same path"
    );
}

/// The setting takes the store ROOT; `store path` prints the `v1` dir under it.
///
/// Both sides are canonicalized, which is the only comparison that survives
/// Windows: its `canonicalize` returns a `\\?\` verbatim path AND expands 8.3
/// short names (`RUNNER~1` → `runneradmin`). Normalizing one side only — or just swapping separators — leaves a real
/// match reading as a failure. `canonicalize` needs the path to exist, and
/// `store path` creates nothing, so both are materialized first.
fn assert_store_path(stdout: &str, stderr: &str, code: i32, root: &Path) {
    assert_eq!(code, 0, "stderr: {stderr}");
    let printed = PathBuf::from(stdout.trim());
    let expected = root.join("v1");
    std::fs::create_dir_all(&printed).unwrap();
    std::fs::create_dir_all(&expected).unwrap();
    assert_eq!(
        printed.canonicalize().unwrap(),
        expected.canonicalize().unwrap(),
        "store path must resolve to the configured store-dir plus the v1 suffix \
         (printed {}, expected {})",
        printed.display(),
        expected.display()
    );
}

#[test]
fn store_path_honors_npm_config_store_dir_env() {
    let ctx = Ctx::new("store-env", MANIFEST);
    let relocated = ctx.home.join("relocated-store");
    let (stdout, stderr, code) = ctx.run_env(
        &["store", "path"],
        &[("npm_config_store_dir", relocated.to_str().unwrap())],
    );
    assert_store_path(&stdout, &stderr, code, &relocated);
}

#[test]
fn store_path_honors_project_npmrc_store_dir() {
    let ctx = Ctx::new("store-npmrc", MANIFEST);
    let relocated = ctx.home.join("npmrc-store");
    std::fs::write(
        ctx.project.join(".npmrc"),
        format!("store-dir={}\n", relocated.display()),
    )
    .unwrap();
    let (stdout, stderr, code) = ctx.run(&["store", "path"]);
    assert_store_path(&stdout, &stderr, code, &relocated);
}

/// From inside a workspace MEMBER, `store path` must report the store the
/// workspace root configures — which is the store installs from that member
/// actually use. Anchoring at the nearest `package.json` reported the default
/// instead, so the command contradicted the installs it describes. Real pnpm
/// reports the override from both locations.
#[test]
fn store_path_reports_the_workspace_store_from_a_member() {
    let (ctx, member) = workspace("store-ws-path");
    let relocated = ctx.home.join("ws-path-store");
    // The override lives at the workspace ROOT only; the member declares nothing.
    std::fs::write(
        ctx.project.join(".npmrc"),
        format!("store-dir={}\n", relocated.display()),
    )
    .unwrap();

    let (stdout, stderr, code) = ctx.run_in(&member, &["store", "path"]);
    assert_store_path(&stdout, &stderr, code, &relocated);
}

#[test]
fn store_path_resolves_relative_store_dir_against_the_project() {
    let ctx = Ctx::new("store-rel", MANIFEST);
    std::fs::write(ctx.project.join(".npmrc"), "store-dir=local-store\n").unwrap();
    // Invoked from a SUBDIRECTORY, so "against the project root" and "against
    // the cwd" are different answers and the test can tell them apart. Running
    // at the root makes both the same directory and asserts nothing.
    let nested = ctx.project.join("src/nested");
    std::fs::create_dir_all(&nested).unwrap();
    let (stdout, stderr, code) = ctx.run_env_in(&nested, &["store", "path"], &[]);
    let project = ctx.project.canonicalize().unwrap();
    assert_store_path(&stdout, &stderr, code, &project.join("local-store"));
}

#[test]
fn store_dir_env_wins_over_project_npmrc() {
    let ctx = Ctx::new("store-prec", MANIFEST);
    let from_env = ctx.home.join("env-store");
    std::fs::write(
        ctx.project.join(".npmrc"),
        format!("store-dir={}\n", ctx.home.join("npmrc-store").display()),
    )
    .unwrap();
    let (stdout, stderr, code) = ctx.run_env(
        &["store", "path"],
        &[("npm_config_store_dir", from_env.to_str().unwrap())],
    );
    assert_store_path(&stdout, &stderr, code, &from_env);
}

/// Pack a fixture whose undeclared import gives the extract-time phantom scan
/// a verdict to record — without one, the sidecar tier is empty and a test
/// asserting on its location passes for the wrong reason.
fn pack_phantom_fixture(tag: &str) -> PathBuf {
    let packer = Ctx::new(tag, MANIFEST);
    std::fs::write(
        packer.project.join("index.js"),
        "require('undeclared-phantom');\n",
    )
    .unwrap();
    let (stdout, stderr, code) = packer.run(&["pack"]);
    assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
    let tarball = packer.project.join("pmfam-fixture-1.2.3.tgz");
    assert!(tarball.is_file(), "pack must produce the fixture tarball");
    tarball
}

/// Every store tier — CAS and phantom sidecar alike — landed under `relocated`,
/// and the default store location was never even created.
fn assert_every_tier_relocated(home: &Path, relocated: &Path) {
    assert!(
        relocated.join("v1/files").is_dir(),
        "the CAS files tier must land under the override"
    );
    assert!(
        count_files(&relocated.join("v1/phantom")) > 0,
        "the phantom sidecar tier must move with the store override"
    );
    let default_store = home.join(".local/share/nub/store");
    assert!(
        !default_store.exists(),
        "an overridden install must write NOTHING to the default store location: {:?}",
        std::fs::read_dir(&default_store).map(|it| it
            .filter_map(|e| e.ok().map(|e| e.path()))
            .collect::<Vec<_>>())
    );
}

/// A relocated store must take every tier with it — the phantom sidecar tier
/// used to stay at the default data dir, leaking writes into the real store
/// and leaving detection reading a store the packages aren't in (#643).
#[test]
fn store_dir_override_relocates_every_store_tier() {
    let tarball = pack_phantom_fixture("store-tiers-pack");
    let ctx = Ctx::new(
        "store-tiers",
        r#"{"name":"store-tiers-consumer","version":"1.0.0"}"#,
    );
    std::fs::copy(&tarball, ctx.project.join("pmfam-fixture-1.2.3.tgz")).unwrap();
    let relocated = ctx.home.join("relocated-store");
    let (stdout, stderr, code) = ctx.run_env(
        &["add", "./pmfam-fixture-1.2.3.tgz"],
        &[("npm_config_store_dir", relocated.to_str().unwrap())],
    );
    assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
    assert_every_tier_relocated(&ctx.home, &relocated);
}

/// The same invariant from inside a workspace MEMBER, with the override
/// declared at the workspace root — the shape a monorepo actually installs in.
///
/// This is the case an anchor bug hides in: `.npmrc` and `pnpm-workspace.yaml`
/// discovery does not walk up, while the install pipeline anchors at the
/// walked-up workspace root. A sidecar tier resolved against the raw process
/// cwd therefore sees no override at all and silently returns to the default
/// store, even though the CAS correctly relocates (#643).
#[test]
fn store_dir_override_relocates_every_tier_from_a_workspace_member() {
    let tarball = pack_phantom_fixture("store-ws-pack");

    let (ctx, member) = workspace("store-ws");
    let relocated = ctx.home.join("ws-relocated-store");
    // The override lives at the workspace ROOT only; the member declares nothing.
    std::fs::write(
        ctx.project.join(".npmrc"),
        format!("store-dir={}\n", relocated.display()),
    )
    .unwrap();
    std::fs::copy(&tarball, member.join("pmfam-fixture-1.2.3.tgz")).unwrap();

    let (stdout, stderr, code) = ctx.run_in(&member, &["add", "./pmfam-fixture-1.2.3.tgz"]);
    assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
    assert_every_tier_relocated(&ctx.home, &relocated);
}

/// Recursive file count under `dir`; 0 when the directory does not exist.
fn count_files(dir: &Path) -> usize {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    entries
        .filter_map(|e| e.ok())
        .map(|e| {
            let path = e.path();
            if path.is_dir() { count_files(&path) } else { 1 }
        })
        .sum()
}

/// The default initializer creates a behavior-neutral project file: editor
/// metadata is active, every project setting is discoverable, and the
/// machine-wide `dlx` policy is absent.
#[test]
fn config_init_creates_the_commented_project_template() {
    let ctx = Ctx::new("config-init-project", MANIFEST);
    let path = ctx.project.join("nub.jsonc");

    let (stdout, stderr, code) = ctx.run(&["config", "init"]);
    assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
    assert!(
        stdout.contains(&path.to_string_lossy().to_string()),
        "{stdout}"
    );
    let body = read(&path);
    assert!(
        body.contains(r#""$schema": "https://nubjs.com/schema/latest.json""#),
        "{body}"
    );
    for field in [
        "preload",
        "nodeOptions",
        "v8Flags",
        "nodeCompat",
        "envFile",
        "loader",
        "conditions",
        "tsconfig",
        "verifyDeps",
        "install",
        "linker",
        "publicHoist",
        "minimumReleaseAge",
        "minimumReleaseAgeExclude",
    ] {
        assert!(
            body.contains(&format!(r#""{field}":"#)),
            "omits {field}: {body}"
        );
    }
    assert!(
        !body.contains(r#""dlx":"#),
        "project lists global dlx: {body}"
    );

    let (value, stderr, code) = ctx.run(&["config", "get", "nodeCompat"]);
    assert_eq!(code, 0, "stderr: {stderr}");
    assert_eq!(value.trim(), "undefined", "template changed a default");
}

/// Initialization uses the same project-file resolver as `config set`: from a
/// package subdirectory it creates at the package.json root, and an existing
/// up-tree config is the file protected by the no-clobber guarantee.
#[test]
fn config_init_from_a_subdirectory_targets_the_project_file() {
    let ctx = Ctx::new("config-init-nested", MANIFEST);
    let nested = ctx.project.join("packages/app");
    std::fs::create_dir_all(&nested).unwrap();
    let project_file = ctx.project.join("nub.jsonc");

    let (stdout, stderr, code) = ctx.run_in(&nested, &["config", "init"]);
    assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
    assert!(project_file.is_file(), "{stdout}");
    assert!(!nested.join("nub.jsonc").exists(), "{stdout}");

    let before = std::fs::read(&project_file).unwrap();
    let (_, stderr, code) = ctx.run_in(&nested, &["config", "init"]);
    assert_eq!(code, 1, "stderr: {stderr}");
    assert!(
        stderr.contains(&project_file.display().to_string()),
        "{stderr}"
    );
    assert_eq!(std::fs::read(&project_file).unwrap(), before);
}

/// A workspace root holding one member at `packages/app`, both with manifests.
fn workspace(tag: &str) -> (Ctx, PathBuf) {
    let ctx = Ctx::new(
        tag,
        r#"{"name":"ws-root","version":"1.0.0","private":true,"workspaces":["packages/*"]}"#,
    );
    let member = ctx.project.join("packages/app");
    std::fs::create_dir_all(&member).unwrap();
    std::fs::write(
        member.join("package.json"),
        r#"{"name":"app","version":"1.0.0"}"#,
    )
    .unwrap();
    (ctx, member)
}

/// A workspace member is not its own config scope. One workspace materializes
/// one tree under one engine, so `init` from a member anchors at the workspace
/// root instead of dropping a `nub.jsonc` in every package — and `set` resolves
/// the same file, so the two cannot disagree about where the config lives.
#[test]
fn config_init_from_a_workspace_member_targets_the_workspace_root() {
    let (ctx, member) = workspace("config-init-workspace");
    let root_file = ctx.project.join("nub.jsonc");

    let (stdout, stderr, code) = ctx.run_in(&member, &["config", "init"]);
    assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
    assert!(
        stdout.contains(&root_file.display().to_string()),
        "init must report the workspace-root path: {stdout}"
    );
    assert!(
        root_file.is_file(),
        "no file at the workspace root: {stdout}"
    );
    assert!(
        !member.join("nub.jsonc").exists(),
        "init created a second config in the member: {stdout}"
    );
}

/// The write path resolves the same root. Deliberately a FRESH workspace with no
/// `init` first: the template comments out every project field, so `"nodeCompat":
/// true` appears in an initialized file whether or not the write landed, and the
/// assertion would hold on the template alone.
#[test]
fn config_set_from_a_workspace_member_writes_the_workspace_root() {
    let (ctx, member) = workspace("config-set-workspace");
    let root_file = ctx.project.join("nub.jsonc");

    let (_, stderr, code) = ctx.run_in(&member, &["config", "set", "nodeCompat", "true"]);
    assert_eq!(code, 0, "stderr: {stderr}");
    let body = read(&root_file);
    assert!(
        body.contains("\"nodeCompat\": true"),
        "a member `set` must write the workspace-root file: {body}"
    );
    assert!(
        !member.join("nub.jsonc").exists(),
        "a member `set` forked a second config"
    );
}

/// Deliberate, and it reads like a gap: `detect_project` never glob-matches the
/// cwd against the workspace patterns, so a nested package the patterns EXCLUDE
/// anchors at the root too. That is the point — absent a local file the root
/// config is already what a run there READS, so the write edits the file that
/// governs it, where minting a local one would shadow the root for that subtree.
///
/// Nothing writes before this, deliberately: once a root `nub.jsonc` exists,
/// plain up-tree discovery resolves it and the workspace rung this pins is never
/// consulted.
#[test]
fn config_set_from_an_excluded_nested_package_writes_the_workspace_root() {
    let (ctx, _member) = workspace("config-set-excluded");
    let excluded = ctx.project.join("examples/demo");
    std::fs::create_dir_all(&excluded).unwrap();
    std::fs::write(excluded.join("package.json"), r#"{"name":"demo"}"#).unwrap();

    let (_, stderr, code) = ctx.run_in(&excluded, &["config", "set", "tsconfig", "./t.json"]);
    assert_eq!(code, 0, "stderr: {stderr}");
    assert!(
        !excluded.join("nub.jsonc").exists(),
        "an excluded package must not shadow the workspace config"
    );
    let body = read(&ctx.project.join("nub.jsonc"));
    assert!(body.contains("./t.json"), "write missed the root: {body}");
}

/// Both public global spellings create the user template and add the
/// global-only consent example without enabling it.
#[test]
fn config_init_global_spellings_create_the_global_template() {
    for (name, args) in [
        ("flag", &["config", "init", "--global"][..]),
        ("short-flag", &["config", "init", "-g"][..]),
        ("prefix", &["global", "config", "init"][..]),
    ] {
        let ctx = Ctx::new(&format!("config-init-{name}"), MANIFEST);
        let path = ctx.home.join(".config/nub/nub.jsonc");

        let (stdout, stderr, code) = ctx.run(args);
        assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
        let reported = stdout
            .trim()
            .strip_prefix("Created ")
            .unwrap_or_else(|| panic!("{stdout}"));
        assert_eq!(
            std::fs::canonicalize(reported).unwrap(),
            std::fs::canonicalize(&path).unwrap(),
            "{stdout}"
        );
        let body = read(&path);
        assert!(body.contains(r#""dlx": { "consent": "prompt" }"#), "{body}");
        assert!(
            !ctx.project.join("nub.jsonc").exists(),
            "a user-global init must not create a project file"
        );

        let (value, stderr, code) = ctx.run(&["config", "get", "dlx.consent"]);
        assert_eq!(code, 0, "stderr: {stderr}");
        assert_eq!(value.trim(), "undefined", "template enabled consent");
    }
}

/// Credentials default to the user file so an unqualified write cannot place
/// a token in a commonly tracked project `.npmrc`. The report is redacted,
/// deletion follows the same default, and explicit `--local` remains available.
#[test]
fn config_auth_defaults_to_user_scope_unless_local_is_explicit() {
    let ctx = Ctx::new("config-auth-scope", MANIFEST);
    let key = "//registry.example.test/:_authToken";
    let token = "scope-secret";

    let (stdout, stderr, code) = ctx.run(&["config", "set", key, token]);
    assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
    assert!(
        !stdout.contains(token) && !stderr.contains(token),
        "{stdout}{stderr}"
    );
    assert!(stderr.contains("(protected)"), "{stderr}");
    assert!(read(&ctx.home.join(".npmrc")).contains(&format!("{key}={token}")));
    assert!(!read(&ctx.project.join(".npmrc")).contains(key));

    let nub_routed_key = "_machineCredential";
    let nub_routed_token = "another-secret";
    let (_, stderr, code) = ctx.run(&["config", "set", nub_routed_key, nub_routed_token]);
    assert_eq!(code, 0, "stderr: {stderr}");
    assert!(!stderr.contains(nub_routed_token), "{stderr}");
    assert!(stderr.contains("(protected)"), "{stderr}");
    assert!(
        read(&ctx.home.join(".npmrc")).contains(&format!("{nub_routed_key}={nub_routed_token}"))
    );

    let (_, stderr, code) = ctx.run(&["config", "delete", key]);
    assert_eq!(code, 0, "stderr: {stderr}");
    assert!(!read(&ctx.home.join(".npmrc")).contains(key));

    let (stdout, stderr, code) = ctx.run(&["config", "set", "--local", key, token]);
    assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
    assert!(
        !stdout.contains(token) && !stderr.contains(token),
        "{stdout}{stderr}"
    );
    assert!(read(&ctx.project.join(".npmrc")).contains(&format!("{key}={token}")));
    assert!(!read(&ctx.home.join(".npmrc")).contains(key));
}

/// npm's registry turns away a web login that doesn't say it is one.
#[test]
fn a_web_login_says_that_it_is_one() {
    let (url, seen) = registry_with(Some(serde_json::json!({ "token": "npm_new" })));
    let ctx = Ctx::new("web-login", MANIFEST);
    let (_, stderr, code) = ctx.run(&["login", "--auth-type", "web", "--registry", &url]);
    assert_eq!(code, 0, "{stderr}");
    let requests = ["POST /-/v1/login by web", "GET /-/v1/done"];
    assert_eq!(*seen.lock().unwrap(), requests);
    let saved = format!("{}:_authToken=npm_new\n", &url["http:".len()..]);
    assert_eq!(read(&ctx.home.join(".npmrc")), saved);
}

/// A login closes the file to other users, also one that names no registry. Any other
/// setting leaves the file as it is.
#[cfg(unix)]
#[test]
fn a_saved_login_is_for_the_files_owner_alone() {
    use std::os::unix::fs::PermissionsExt;
    let ctx = Ctx::new("config-login-mode", MANIFEST);
    for (key, mode) in [
        ("//registry.example.test/:_authToken", 0o600),
        ("_authToken", 0o600),
        ("_auth", 0o600),
        ("username", 0o600),
        ("save-exact", 0o644),
    ] {
        for (scope, dir) in [("--global", &ctx.home), ("--local", &ctx.project)] {
            let npmrc = dir.join(".npmrc");
            std::fs::write(&npmrc, "fetch-retries=3\n").unwrap();
            std::fs::set_permissions(&npmrc, PermissionsExt::from_mode(0o644)).unwrap();
            let (_, stderr, code) = ctx.run(&["config", "set", scope, key, "true"]);
            assert_eq!(code, 0, "{key}, {scope}: {stderr}");
            assert_eq!(read(&npmrc), format!("fetch-retries=3\n{key}=true\n"));
            let found = std::fs::metadata(&npmrc).unwrap().permissions().mode() & 0o777;
            assert_eq!(found, mode, "{key}, {scope}: {found:o}");
        }
    }
}

#[test]
fn config_init_refuses_existing_files_and_removed_location_flag() {
    let ctx = Ctx::new("config-init-refuse", MANIFEST);
    let path = ctx.project.join("nub.jsonc");
    let original = b"{\n  // mine\n}\n";
    std::fs::write(&path, original).unwrap();

    let (_, stderr, code) = ctx.run(&["config", "init", "--local"]);
    assert_eq!(code, 1, "stderr: {stderr}");
    assert!(stderr.contains("already exists"), "{stderr}");
    assert!(stderr.contains("nothing was written"), "{stderr}");
    assert_eq!(std::fs::read(&path).unwrap(), original);

    std::fs::remove_file(&path).unwrap();
    let (_, stderr, code) = ctx.run(&["config", "init", "--location", "user"]);
    assert_eq!(code, 2, "stderr: {stderr}");
    assert!(
        stderr.contains("unexpected argument '--location'"),
        "{stderr}"
    );
    assert!(!path.exists(), "invalid scope must not create the file");
}

/// A pnpm-**v11** manifest. v11 reads scalar settings solely from
/// `pnpm-workspace.yaml`, so non-shared scalars route there.
const PNPM11_MANIFEST: &str =
    r#"{"name":"pmfam-fixture","version":"1.2.3","packageManager":"pnpm@11.3.0"}"#;

/// A pnpm-**v10** manifest. v10 reads scalars from `.npmrc`, so non-shared
/// scalars route to the project `.npmrc` (round-trips with real pnpm@10) —
/// NOT to `pnpm-workspace.yaml` (the bug this guards against).
const PNPM10_MANIFEST: &str =
    r#"{"name":"pmfam-fixture","version":"1.2.3","packageManager":"pnpm@10.15.1"}"#;

/// A pnpm incumbent with NO declared version: `packageManager: "pnpm"` (bare
/// name, no `@version`) resolves to a pnpm surface with an unknown major,
/// exercising the unknown-version default. (A versionless name is what
/// `declared_pm_raw` returns name=pnpm/version=None for.)
const PNPM_UNVERSIONED_MANIFEST: &str =
    r#"{"name":"pmfam-fixture","version":"1.2.3","packageManager":"pnpm"}"#;

/// Generic pnpm-incumbent manifest used where the SCALAR home is irrelevant
/// (the global read/write tests). Points at v11.
const PNPM_MANIFEST: &str = PNPM11_MANIFEST;

/// Write routing under a pnpm-**v11** incumbent: a non-shared scalar lands in
/// `pnpm-workspace.yaml` (created if absent) for round-trip fidelity with pnpm
/// v11; an npm-shared key (registry) delegates to the engine and lands in the
/// project `.npmrc`. No `config.toml` is ever written, and `config get` reads
/// both values back.
#[test]
fn config_set_under_pnpm_v11_incumbent_routes_scalar_to_workspace_yaml() {
    let ctx = Ctx::new("config-pnpm11", PNPM11_MANIFEST);

    // Non-shared scalar → pnpm-workspace.yaml (top-level `set` shorthand).
    let (_, stderr, code) = ctx.run(&["set", "auto-install-peers", "false"]);
    assert_eq!(code, 0, "stderr: {stderr}");
    let ws_yaml = read(&ctx.project.join("pnpm-workspace.yaml"));
    assert!(
        ws_yaml.contains("autoInstallPeers") && ws_yaml.contains("false"),
        "non-shared scalar must land in pnpm-workspace.yaml under a pnpm incumbent: {ws_yaml:?}"
    );
    assert!(
        !read(&ctx.project.join(".npmrc")).contains("auto-install-peers"),
        "under a pnpm incumbent the scalar must NOT go to the project .npmrc"
    );

    // npm-shared key → project .npmrc via the engine's own writer.
    let (_, stderr, code) = ctx.run(&["config", "set", "registry", "https://r.example.test/"]);
    assert_eq!(code, 0, "stderr: {stderr}");
    assert!(
        read(&ctx.project.join(".npmrc")).contains("registry=https://r.example.test/"),
        "npm-shared key must land in the project .npmrc"
    );

    // No config.toml anywhere (the hard line — nub never writes config.toml).
    for forbidden in [ctx.home.join(".config"), ctx.project.join(".config")] {
        assert!(
            !forbidden.join("aube/config.toml").exists()
                && !forbidden.join("nub/config.toml").exists(),
            "config set must never write a config.toml under {}",
            forbidden.display()
        );
    }

    // Read-back: the YAML value resolves (YAML outranks .npmrc, pnpm v11).
    let (stdout, _, code) = ctx.run(&["get", "autoInstallPeers"]);
    assert_eq!((stdout.trim(), code), ("false", 0));
    let (stdout, _, code) = ctx.run(&["config", "get", "registry"]);
    assert_eq!((stdout.trim(), code), ("https://r.example.test/", 0));

    // Workspace map settings are refused with the pnpm-workspace.yaml
    // pointer instead of writing a package.json field or an unread line.
    let (_, stderr, code) = ctx.run(&["set", "allowBuilds.esbuild", "true"]);
    assert_ne!(code, 0, "map-entry write must be refused");
    assert!(
        stderr.contains("pnpm-workspace.yaml"),
        "refusal must point at pnpm-workspace.yaml: {stderr}"
    );
    assert!(
        !read(&ctx.project.join("package.json")).contains("allowBuilds"),
        "refused map write must not touch package.json"
    );
}

/// Layout settings use the neutral `.npmrc` even under pnpm 11, while ordinary
/// pnpm 11 scalars continue to use `pnpm-workspace.yaml`. Delete removes both
/// the current `.npmrc` value and any stale workspace-YAML copy left by an older
/// Nub build.
#[test]
fn config_set_and_delete_pnpm_v11_layout_through_npmrc() {
    let ctx = Ctx::new("config-pnpm11-layout", PNPM11_MANIFEST);

    let (_, stderr, code) = ctx.run(&["config", "set", "node-linker", "hoisted"]);
    assert_eq!(code, 0, "stderr: {stderr}");
    assert!(
        read(&ctx.project.join(".npmrc")).contains("node-linker=hoisted"),
        "the layout setting must land in the neutral project .npmrc"
    );
    assert!(
        !read(&ctx.project.join("pnpm-workspace.yaml")).contains("nodeLinker"),
        "pnpm 11 workspace YAML is not a readable layout source"
    );

    let (stdout, stderr, code) = ctx.run(&["config", "get", "node-linker"]);
    assert_eq!(code, 0, "stderr: {stderr}");
    assert_eq!(stdout.trim(), "hoisted");

    std::fs::write(
        ctx.project.join("pnpm-workspace.yaml"),
        "nodeLinker: isolated\nautoInstallPeers: false\n",
    )
    .unwrap();
    let (_, stderr, code) = ctx.run(&["config", "delete", "node-linker"]);
    assert_eq!(code, 0, "stderr: {stderr}");
    assert!(
        !read(&ctx.project.join(".npmrc")).contains("node-linker"),
        "delete must remove the value from the file config set populated"
    );
    let ws_yaml = read(&ctx.project.join("pnpm-workspace.yaml"));
    assert!(
        !ws_yaml.contains("nodeLinker"),
        "delete must also remove a stale workspace-YAML layout value: {ws_yaml:?}"
    );
    assert!(
        ws_yaml.contains("autoInstallPeers"),
        "delete must preserve unrelated workspace-YAML settings: {ws_yaml:?}"
    );

    let (stdout, stderr, code) = ctx.run(&["config", "get", "node-linker"]);
    assert_eq!(code, 0, "stderr: {stderr}");
    assert_eq!(stdout.trim(), "isolated");

    let (_, stderr, code) = ctx.run(&["config", "delete", "node-linker"]);
    assert_ne!(code, 0, "deleting an absent setting must fail");
    assert!(
        stderr.contains("not set") && stderr.contains(".npmrc"),
        "the error must name the swept neutral config surface: {stderr}"
    );
}

/// A nub-identity manifest (declares `packageManager: nub@…`), so the config
/// surface resolves to nub identity. Non-shared scalars route to the NEUTRAL
/// project `.npmrc` — never a pnpm-branded `pnpm-workspace.yaml`, never
/// `config.toml` (brand boundary). An npm-shared key still goes to `.npmrc`.
const NUB_MANIFEST: &str =
    r#"{"name":"pmfam-fixture","version":"1.2.3","packageManager":"nub@0.1.0"}"#;

#[test]
fn config_set_under_nub_identity_routes_scalar_to_neutral_npmrc() {
    let ctx = Ctx::new("config-nub", NUB_MANIFEST);

    // Non-shared scalar → project .npmrc (the neutral home); NO pnpm-branded
    // file is emitted under nub identity.
    let (_, stderr, code) = ctx.run(&["set", "auto-install-peers", "false"]);
    assert_eq!(code, 0, "stderr: {stderr}");
    assert!(
        read(&ctx.project.join(".npmrc")).contains("auto-install-peers=false"),
        "under nub identity a non-shared scalar must land in the neutral project .npmrc"
    );
    assert!(
        !ctx.project.join("pnpm-workspace.yaml").exists(),
        "nub identity must NEVER write a pnpm-branded pnpm-workspace.yaml (brand boundary)"
    );

    // No config.toml under nub identity either.
    for forbidden in [ctx.home.join(".config"), ctx.project.join(".config")] {
        assert!(
            !forbidden.join("aube/config.toml").exists()
                && !forbidden.join("nub/config.toml").exists(),
            "config set must never write a config.toml under {}",
            forbidden.display()
        );
    }

    let (stdout, _, code) = ctx.run(&["get", "autoInstallPeers"]);
    assert_eq!((stdout.trim(), code), ("false", 0));
}

/// Write routing under a pnpm-**v10** incumbent: v10 reads scalar settings
/// from `.npmrc`, so a non-shared scalar must land there (and round-trip), NOT
/// in `pnpm-workspace.yaml`. This is the correctness bug the version-aware
/// router fixes: a v11-shaped yaml write would silently no-op on v10.
#[test]
fn config_set_under_pnpm_v10_incumbent_routes_scalar_to_npmrc() {
    let ctx = Ctx::new("config-pnpm10", PNPM10_MANIFEST);

    let (_, stderr, code) = ctx.run(&["set", "auto-install-peers", "false"]);
    assert_eq!(code, 0, "stderr: {stderr}");
    assert!(
        read(&ctx.project.join(".npmrc")).contains("auto-install-peers=false"),
        "under a pnpm-v10 incumbent a non-shared scalar must land in the project .npmrc"
    );
    assert!(
        !ctx.project.join("pnpm-workspace.yaml").exists(),
        "pnpm-v10 scalar must NOT be written to pnpm-workspace.yaml (v10 wouldn't read it back)"
    );

    // Read-back works (the resolver reads scalars from .npmrc too).
    let (stdout, _, code) = ctx.run(&["get", "autoInstallPeers"]);
    assert_eq!((stdout.trim(), code), ("false", 0));
}

/// Unknown pnpm version (no `packageManager` pin) → the dominant/most-
/// compatible default: the v10 `.npmrc` model. A non-shared scalar lands in
/// `.npmrc`, never a pnpm-branded yaml.
#[test]
fn config_set_under_unversioned_pnpm_defaults_to_npmrc() {
    let ctx = Ctx::new("config-pnpm-unversioned", PNPM_UNVERSIONED_MANIFEST);

    let (_, stderr, code) = ctx.run(&["set", "auto-install-peers", "false"]);
    assert_eq!(code, 0, "stderr: {stderr}");
    assert!(
        read(&ctx.project.join(".npmrc")).contains("auto-install-peers=false"),
        "unknown pnpm version must default to the .npmrc model"
    );
    assert!(
        !ctx.project.join("pnpm-workspace.yaml").exists(),
        "unknown-version default must NOT write pnpm-workspace.yaml"
    );
}

/// An UNKNOWN declared PM name at a high major must NOT leak a pnpm-branded
/// file. `resolve_config_surface` maps an unknown declared tool (`deno`, …) to
/// the pnpm-shaped surface (conservative), so a `packageManager: "deno@11.0.0"`
/// reaches the scalar router with `pnpm_incumbent = true` — but the version
/// gate only applies to a name of literally `pnpm`, so the major-11 here is
/// ignored and the scalar lands in the neutral `.npmrc`, never
/// `pnpm-workspace.yaml`. (Regression guard for the discarded-name bug.)
#[test]
fn config_set_under_unknown_pm_name_at_high_major_does_not_leak_yaml() {
    const UNKNOWN_PM_HIGH_MAJOR: &str =
        r#"{"name":"pmfam-fixture","version":"1.2.3","packageManager":"deno@11.0.0"}"#;
    let ctx = Ctx::new("config-unknown-pm", UNKNOWN_PM_HIGH_MAJOR);

    let (_, stderr, code) = ctx.run(&["set", "auto-install-peers", "false"]);
    assert_eq!(code, 0, "stderr: {stderr}");
    assert!(
        read(&ctx.project.join(".npmrc")).contains("auto-install-peers=false"),
        "an unknown PM name must route the scalar to the neutral .npmrc"
    );
    assert!(
        !ctx.project.join("pnpm-workspace.yaml").exists(),
        "an unknown PM name at major >=11 must NEVER leak a pnpm-workspace.yaml (brand boundary)"
    );
}

/// pnpm's global `config.yaml` and `auth.ini` are pnpm-named, per-major sources. Nub
/// reads them under a v11+ incumbent, in the folder where that release of pnpm looks:
/// `PNPM_CONFIG_HOME` came with 12.23.0. It doesn't under pnpm 10's rc model, and never
/// in a Nub-identity project.
#[cfg(unix)]
#[test]
fn global_pnpm_config_is_read_as_the_projects_pnpm_does() {
    let home = pm_tmpdir("global-read-home");
    let (xdg, own) = (home.join(".config"), home.join("own"));
    for (folder, name, concurrency) in [(xdg.join("pnpm"), "xdg", 7), (own.clone(), "own", 9)] {
        std::fs::create_dir_all(&folder).unwrap();
        let yaml = format!("networkConcurrency: {concurrency}\n");
        std::fs::write(folder.join("config.yaml"), yaml).unwrap();
        let ini = format!("registry=https://{name}.example.test/\n");
        std::fs::write(folder.join("auth.ini"), ini).unwrap();
    }
    let own = own.to_str().unwrap();
    for (pin, config_home, from) in [
        ("pnpm@11.29.1", own, Some("xdg")),
        ("pnpm@12.22.0", own, Some("xdg")),
        ("pnpm@12.23.0", own, Some("own")),
        ("pnpm@12.23.0", "", Some("xdg")),
        ("pnpm@10.34.10", own, None),
        ("nub@0.11.0", own, None),
    ] {
        let project = pm_tmpdir("global-read");
        let manifest = format!(r#"{{"name":"app","version":"1.0.0","packageManager":"{pin}"}}"#);
        std::fs::write(project.join("package.json"), manifest).unwrap();
        let get = |key: &str| {
            let out = scratch::nub()
                .args(["config", "get", key])
                .current_dir(&project)
                .env("NUB_SELF_SHIM", "0")
                .envs(scratch::home_env(&home))
                .env("PNPM_CONFIG_HOME", config_home)
                .output()
                .expect("failed to spawn nub");
            assert!(out.status.success(), "{pin}, {key}: {out:?}");
            String::from_utf8_lossy(&out.stdout).trim().to_string()
        };
        let (concurrency, registry) = match from {
            Some("own") => ("9", "https://own.example.test/"),
            Some(_) => ("7", "https://xdg.example.test/"),
            None => ("undefined", "https://registry.npmjs.org/"),
        };
        let read = (get("networkConcurrency"), get("registry"));
        let expected = (concurrency.to_string(), registry.to_string());
        assert_eq!(read, expected, "{pin}, PNPM_CONFIG_HOME={config_home:?}");
    }
}

/// GLOBAL writes (`config set --global` / `global config set`) are NEUTRAL-ONLY: Nub
/// never writes back a PM-branded global file (pnpm's `config.yaml`/`auth.ini`)
/// nor a `config.toml`. A non-shared scalar lands in the user `~/.npmrc` (the
/// neutral global home), regardless of the cwd's incumbent PM — even under a
/// pnpm incumbent, where a PROJECT write would go to `pnpm-workspace.yaml`. A
/// pnpm 11 project doesn't read it from there, so the command says what works.
#[cfg(unix)]
#[test]
fn global_set_writes_neutral_never_a_pm_branded_global_file() {
    // pnpm incumbent cwd — the case where the project path WOULD pick a
    // pnpm-branded file; the global path must not.
    let ctx = Ctx::new("global-write", PNPM_MANIFEST);

    let (_, stderr, code) = ctx.run(&["config", "set", "--global", "network-concurrency", "5"]);
    assert_eq!(code, 0, "stderr: {stderr}");
    let (_, note) = stderr.split_once('\n').unwrap();
    let expected = "\
nub: this project uses pnpm 11.3.0, which doesn't read `network-concurrency` from .npmrc
  for this project: nub config set network-concurrency <value>
  for every project on pnpm 11 or later: pnpm config set --global networkConcurrency <value>
";
    assert_eq!(note, expected);

    // Neutral home: user ~/.npmrc carries the value.
    assert!(
        read(&ctx.home.join(".npmrc")).contains("network-concurrency=5"),
        "global non-shared scalar must land in the neutral user ~/.npmrc"
    );
    // NOT a pnpm-branded global file, NOT config.toml, NOT the project.
    let pnpm_cfg = ctx.home.join(".config").join("pnpm");
    assert!(
        !pnpm_cfg.join("config.yaml").exists(),
        "global write must NEVER create pnpm's global config.yaml"
    );
    assert!(
        !ctx.home.join(".config/aube/config.toml").exists()
            && !ctx.home.join(".config/nub/config.toml").exists(),
        "global write must never create a config.toml"
    );
    assert!(
        !ctx.project.join("pnpm-workspace.yaml").exists(),
        "a GLOBAL write must not touch the project pnpm-workspace.yaml"
    );

    // An auth/registry key at global scope → the neutral user ~/.npmrc too
    // (the engine's own user-scope writer), never a pnpm-branded global file.
    let (_, stderr, code) = ctx.run(&[
        "global",
        "config",
        "set",
        "registry",
        "https://g.example.test/",
    ]);
    assert_eq!(code, 0, "stderr: {stderr}");
    assert!(
        read(&ctx.home.join(".npmrc")).contains("registry=https://g.example.test/"),
        "global auth/registry key must land in the neutral user ~/.npmrc"
    );
    assert!(
        !pnpm_cfg.join("auth.ini").exists(),
        "global write must NEVER create pnpm's global auth.ini"
    );
}

/// In a pnpm workspace, a setting goes to the root's `pnpm-workspace.yaml` from a member
/// too, where an install there reads it, and `delete` finds it there. Under pnpm 10 that
/// is so where the file gives the setting already, since it outranks `.npmrc`.
#[test]
fn config_set_changes_the_workspace_yaml_an_install_reads() {
    for (pin, given) in [("pnpm@11.29.1", ""), ("pnpm@10.34.9", "fetchRetries: 1\n")] {
        let manifest = format!(r#"{{"name":"root","packageManager":"{pin}"}}"#);
        let ctx = Ctx::new("config-member", &manifest);
        let member = ctx.project.join("packages/a");
        std::fs::create_dir_all(&member).unwrap();
        std::fs::write(member.join("package.json"), r#"{"name":"a"}"#).unwrap();
        let yaml = ctx.project.join("pnpm-workspace.yaml");
        std::fs::write(&yaml, format!("packages:\n  - packages/*\n{given}")).unwrap();

        let (_, stderr, code) = ctx.run_in(&member, &["config", "set", "fetch-retries", "5"]);
        assert_eq!(code, 0, "{pin}: {stderr}");
        assert_eq!(
            read(&yaml),
            "packages:\n  - packages/*\nfetchRetries: 5\n",
            "{pin}"
        );
        for dir in [&member, &ctx.project] {
            assert!(!dir.join(".npmrc").exists(), "{pin}: {stderr}");
            let (value, ..) = ctx.run_in(dir, &["config", "get", "fetch-retries"]);
            assert_eq!(value.trim(), "5", "{pin}, {}", dir.display());
        }

        let (_, stderr, code) = ctx.run_in(&member, &["config", "delete", "fetch-retries"]);
        assert_eq!(code, 0, "{pin}: {stderr}");
        assert_eq!(read(&yaml), "packages:\n  - packages/*\n", "{pin}");
    }
}

/// The flag and prefix select the same user scope for the whole config family,
/// while unflagged commands retain the project-first view. The old scope flag
/// is absent from the parser rather than retained as an alias.
#[cfg(unix)]
#[test]
fn config_global_scope_is_consistent_across_read_list_write_and_delete() {
    let ctx = Ctx::new("global-config-family", MANIFEST);

    let (_, stderr, code) = ctx.run(&["config", "set", "scope-probe", "project"]);
    assert_eq!(code, 0, "stderr: {stderr}");
    let (_, stderr, code) = ctx.run(&["global", "config", "set", "scope-probe", "user"]);
    assert_eq!(code, 0, "stderr: {stderr}");

    let (value, stderr, code) = ctx.run(&["config", "get", "scope-probe"]);
    assert_eq!(code, 0, "stderr: {stderr}");
    assert_eq!(value.trim(), "project");

    for args in [
        &["config", "get", "--global", "scope-probe"][..],
        &["config", "get", "-g", "scope-probe"][..],
        &["config", "--global", "get", "scope-probe"][..],
        &["global", "config", "get", "scope-probe"][..],
    ] {
        let (value, stderr, code) = ctx.run(args);
        assert_eq!(code, 0, "stderr: {stderr}");
        assert_eq!(value.trim(), "user");
    }

    let (list, stderr, code) = ctx.run(&["config", "list", "--global"]);
    assert_eq!(code, 0, "stderr: {stderr}");
    assert!(list.contains("scope-probe=user"), "{list}");
    assert!(!list.contains("scope-probe=project"), "{list}");

    let (list, stderr, code) = ctx.run(&["config", "--global", "list", "--local"]);
    assert_eq!(code, 0, "stderr: {stderr}");
    assert!(list.contains("scope-probe=project"), "{list}");
    assert!(!list.contains("scope-probe=user"), "{list}");

    let (list, stderr, code) = ctx.run(&["config", "--local", "list", "--global"]);
    assert_eq!(code, 0, "stderr: {stderr}");
    assert!(list.contains("scope-probe=user"), "{list}");
    assert!(!list.contains("scope-probe=project"), "{list}");

    let (_, stderr, code) = ctx.run(&["config", "--global", "set", "parent-scope-probe", "user"]);
    assert_eq!(code, 0, "stderr: {stderr}");
    let (value, stderr, code) = ctx.run(&["config", "get", "--global", "parent-scope-probe"]);
    assert_eq!(code, 0, "stderr: {stderr}");
    assert_eq!(value.trim(), "user");
    let (value, stderr, code) = ctx.run(&["config", "get", "--local", "parent-scope-probe"]);
    assert_eq!(code, 0, "stderr: {stderr}");
    assert_eq!(value.trim(), "undefined");

    let (_, stderr, code) = ctx.run(&["global", "config", "delete", "scope-probe"]);
    assert_eq!(code, 0, "stderr: {stderr}");
    let (value, stderr, code) = ctx.run(&["config", "get", "--global", "scope-probe"]);
    assert_eq!(code, 0, "stderr: {stderr}");
    assert_eq!(value.trim(), "undefined");
    let (value, stderr, code) = ctx.run(&["config", "get", "scope-probe"]);
    assert_eq!(code, 0, "stderr: {stderr}");
    assert_eq!(value.trim(), "project");

    let (_, stderr, code) = ctx.run(&[
        "config",
        "set",
        "--location",
        "user",
        "scope-probe",
        "ignored",
    ]);
    assert_eq!(code, 2, "stderr: {stderr}");
    assert!(
        stderr.contains("unexpected argument '--location'"),
        "{stderr}"
    );
    assert!(
        !std::fs::read_to_string(ctx.home.join(".npmrc"))
            .unwrap_or_default()
            .contains("ignored")
    );
}

/// An unset `registry` reports the effective default at the (default)
/// merged view — what install would actually use — instead of the engine's
/// `undefined` (pnpm parity; reviewer #7). A restricted location still
/// reports `undefined` (that file genuinely doesn't set it), as do other
/// unset keys (engine behavior, documented in the family module doc).
#[test]
fn config_get_registry_resolves_the_default_when_unset() {
    let ctx = Ctx::new("get-reg", MANIFEST);
    let (stdout, _, code) = ctx.run(&["config", "get", "registry"]);
    assert_eq!((stdout.trim(), code), ("https://registry.npmjs.org/", 0));
    let (stdout, _, code) = ctx.run(&["config", "get", "--json", "registry"]);
    assert_eq!(
        (stdout.trim(), code),
        ("\"https://registry.npmjs.org/\"", 0)
    );
    let (stdout, _, code) = ctx.run(&["config", "get", "--local", "registry"]);
    assert_eq!((stdout.trim(), code), ("undefined", 0));

    // A configured value passes through byte-identical (no substitution).
    std::fs::write(
        ctx.project.join(".npmrc"),
        "registry=https://mirror.example.test/\n",
    )
    .unwrap();
    let (stdout, _, code) = ctx.run(&["config", "get", "registry"]);
    assert_eq!((stdout.trim(), code), ("https://mirror.example.test/", 0));
}

/// `pkg` and `set-script` are native package.json editors — fully offline.
/// Round-trip a set → get and a set-script, asserting the manifest is
/// edited in place (and key order preserved).
#[test]
fn pkg_and_set_script_edit_the_manifest_in_place() {
    let ctx = Ctx::new("pkg", MANIFEST);

    // get an existing field.
    let (stdout, _, code) = ctx.run(&["pkg", "get", "name"]);
    assert_eq!((stdout.trim(), code), ("pmfam-fixture", 0));

    // set a nested field, then read it back.
    let (_, _, code) = ctx.run(&["pkg", "set", "scripts.test=vitest"]);
    assert_eq!(code, 0);
    let (stdout, _, code) = ctx.run(&["pkg", "get", "scripts.test"]);
    assert_eq!((stdout.trim(), code), ("vitest", 0));

    // An option after the fields is an option, not one more field.
    let (_, stderr, code) = ctx.run(&["pkg", "set", "private=true", "--json"]);
    assert_eq!(code, 0, "{stderr}");
    let (stdout, _, _) = ctx.run(&["pkg", "get", "private"]);
    assert_eq!(stdout.trim(), "true");
    let (stdout, _, _) = ctx.run(&["pkg", "get", "name", "--json"]);
    assert_eq!(stdout.trim(), "\"pmfam-fixture\"");
    let sub = ctx.project.join("sub");
    std::fs::create_dir(&sub).unwrap();
    std::fs::write(sub.join("package.json"), r#"{"name":"inner"}"#).unwrap();
    let (stdout, _, _) = ctx.run(&["pkg", "get", "name", "-C", "sub"]);
    assert_eq!(stdout.trim(), "inner");

    // set-script is the scripts-map sugar.
    let (_, _, code) = ctx.run(&["set-script", "build", "tsc", "-p", "."]);
    assert_eq!(code, 0);
    let (stdout, _, code) = ctx.run(&["pkg", "get", "scripts.build"]);
    assert_eq!((stdout.trim(), code), ("tsc -p .", 0));

    // The original top-level fields survive the edits.
    let (stdout, _, code) = ctx.run(&["pkg", "get", "version"]);
    assert_eq!((stdout.trim(), code), ("1.2.3", 0));
}

/// `whoami` / `search` / `owner` / `token` are native registry verbs now,
/// not npm-only fallbacks — they must NOT emit the old npm-only diagnostic
/// or point the user at npm. (They still fail offline / unauthenticated,
/// but with their own engine error, not `ERR_NUB_NPM_ONLY_COMMAND`.)
#[test]
fn registry_verbs_are_native_not_npm_only_fallbacks() {
    let ctx = Ctx::new("registry-verbs", MANIFEST);
    for args in [
        vec!["whoami"],
        vec!["search", "lodash"],
        vec!["owner", "ls", "lodash"],
        vec!["token", "list"],
    ] {
        let (_stdout, stderr, _code) = ctx.run(&args);
        assert!(
            !stderr.contains("ERR_NUB_NPM_ONLY_COMMAND"),
            "{args:?}: must not surface the npm-only diagnostic: {stderr}"
        );
        assert!(
            !stderr.contains("npm-only command") && !stderr.contains("run it with `npm"),
            "{args:?}: must not steer the user to npm: {stderr}"
        );
    }
}

/// A whole token goes to the registry as it is, so one that has leaked can be revoked
/// with nothing else at hand. The list shows tokens shortened, if there is one. Only a
/// key is printed.
#[test]
fn a_whole_token_is_revoked_by_itself() {
    let listed = serde_json::json!({ "key": "abc123", "token": "npm_aBcD...7890" });
    let list = serde_json::json!({ "objects": [listed] });
    let whole = "npm_aBcDXXXXXXXX7890";
    let ctx = Ctx::new("token-revoke", MANIFEST);
    for (list, typed, sent) in [
        (Some(&list), whole, whole),
        (None, whole, whole),
        (None, "npm_cut-off", "npm_cut-off"),
        (Some(&list), "npm_aBcD...7890", "abc123"),
        (Some(&list), "abc", "abc123"),
        (Some(&list), "", ""),
    ] {
        let (url, seen) = registry_with(list.cloned());
        let npmrc = format!("registry={url}\n{}:_authToken=t\n", &url["http:".len()..]);
        std::fs::write(ctx.project.join(".npmrc"), npmrc).unwrap();
        let soon = [("npm_config_fetch_retry_mintimeout", "1")];
        let (stdout, stderr, code) = ctx.run_env(&["token", "revoke", typed], &soon);
        assert_eq!(code == 0, !typed.is_empty(), "{typed}\n{stdout}\n{stderr}");
        for token in [whole, "cut-off"] {
            let printed = format!("{stdout}{stderr}").contains(token);
            assert!(!printed, "{stdout}{stderr}");
        }
        let again = stderr.contains("retrying HTTP request after transport error");
        assert_eq!(again, typed.ends_with("cut-off"), "{stderr}");
        let seen = seen.lock().unwrap();
        let deleted = seen.iter().filter(|request| request.starts_with("DELETE"));
        let expected = format!("DELETE /-/npm/v1/tokens/token/{sent} with t");
        let expected = [expected].into_iter().filter(|_| !sent.is_empty());
        assert!(
            deleted.eq(expected.collect::<Vec<_>>().iter()),
            "{typed}: {seen:?}"
        );
    }
}

/// `logout` edits the user's `.npmrc` and nothing else. It says where a login for the same
/// registry is left that the next request would send.
#[test]
fn logout_names_the_logins_it_leaves() {
    let user = "registry=https://npm.example.com/\n//npm.example.com/:_authToken=secret\n";
    let token = "//npm.example.com/:_authToken=secret\n";
    let scoped = "//npm.example.com/:@acme:_authToken=secret\n";
    let yaml = "npmRegistries:\n  //npm.example.com:\n    npmAuthToken: secret\n";
    let toml = "[install.registry]\nurl = \"https://npm.example.com/\"\ntoken = \"secret\"\n";
    let auth_ini = "home/.config/pnpm/auth.ini";
    let (npmrc, own) = ("project/.npmrc", "home/.npmrc");
    let basic = &*format!("{user}_auth=c2VjcmV0\n");
    let [all, acme]: [&[&str]; 2] = [&["logout"], &["logout", "--scope=@acme"]];
    // The file, what it says, and what `logout` calls it if it is to name it.
    for (pm, args, file, content, named) in [
        ("pnpm@11.29.1", all, auth_ini, token, Some(auth_ini)),
        ("pnpm@11.29.1", all, auth_ini, scoped, Some(auth_ini)),
        ("pnpm@10.34.10", all, auth_ini, token, None),
        ("npm@11.21.3", all, npmrc, token, Some(npmrc)),
        (
            "npm@11.21.3",
            all,
            npmrc,
            "//npm.example.org/:_authToken=secret\n",
            None,
        ),
        ("npm@11.21.3", all, own, basic, Some(own)),
        ("npm@11.21.3", acme, npmrc, scoped, Some(npmrc)),
        ("npm@11.21.3", acme, npmrc, token, None),
        (
            "yarn@4.18.0",
            all,
            "home/.yarnrc.yml",
            yaml,
            Some("home/.yarnrc.yml"),
        ),
        ("npm@11.21.3", all, "home/.yarnrc.yml", yaml, None),
        (
            "bun@1.5.0",
            all,
            "project/bunfig.toml",
            toml,
            Some("bunfig.toml"),
        ),
    ] {
        let manifest = format!(r#"{{ "name": "app", "packageManager": "{pm}" }}"#);
        let ctx = Ctx::new("logout", &manifest);
        let path = |name: &str| {
            let parts = |name: &str| name.split('/').collect::<PathBuf>();
            match name.split_once('/') {
                Some(("home", name)) => ctx.home.join(parts(name)),
                Some((_, name)) => ctx.project.join(parts(name)),
                None => name.into(),
            }
        };
        std::fs::write(ctx.home.join(".npmrc"), format!("{user}{scoped}")).unwrap();
        std::fs::create_dir_all(path(file).parent().unwrap()).unwrap();
        std::fs::write(path(file), content).unwrap();
        let registry = "--registry=https://npm.example.com/";
        let (_, stderr, code) = ctx.run(&[args, &[registry]].concat());
        let row = format!("{pm} {args:?} {file}: {stderr}");
        assert_eq!(code, 0, "{row}");
        assert!(!stderr.contains("secret"), "{row}");
        let left: Vec<&str> = stderr.lines().filter(|it| it.contains("still")).collect();
        let place = named.map(|name| path(name).display().to_string());
        let says = place.map(|place| {
            format!(
                "There is still a login for https://npm.example.com/ in {place}. \
                 Remove it there to log out."
            )
        });
        assert_eq!(left, says.iter().collect::<Vec<_>>(), "{row}");
        assert_eq!(stderr.contains("Logged out of"), named.is_none(), "{row}");
        let user = ctx.home.join(".npmrc");
        let from = format!(" from {}", user.display());
        assert_eq!(stderr.contains(&from), named.is_some(), "{row}");
        let kept = read(&user);
        assert!(
            !kept.contains(if args == all { ":_authToken" } else { "@acme" }),
            "{row}"
        );
    }

    let ctx = Ctx::new("logout-env", MANIFEST);
    let env = [("npm_config_//npm.example.com/:_authToken", "secret")];
    let args = ["logout", "--registry=https://npm.example.com/"];
    let (_, stderr, code) = ctx.run_env(&args, &env);
    assert_eq!(code, 0, "{stderr}");
    assert!(stderr.contains(" in the environment. "), "{stderr}");
}

/// A `nub.jsonc` field round-trips through `set` and `get`, lands typed (not as
/// the shell's string), and stays out of `.npmrc`. The reverse direction is the
/// other half of the boundary: a setting key that is not a field must not
/// materialize a `nub.jsonc`.
#[test]
fn nub_jsonc_fields_round_trip_and_stay_out_of_npmrc() {
    let ctx = Ctx::new("field-roundtrip", MANIFEST);
    let file = ctx.project.join("nub.jsonc");

    for (key, value) in [
        ("nodeCompat", "true"),
        ("preload", r#"["./a.ts","./b.ts"]"#),
        (
            "runtime.nodeOptions",
            r#"["--enable-source-maps","--trace-warnings"]"#,
        ),
        ("install.linker", "hoisted"),
        ("install.minimumReleaseAge", "3d"),
    ] {
        let (_, stderr, code) = ctx.run(&["config", "set", key, "--", value]);
        assert_eq!(code, 0, "set {key}: {stderr}");
        let (stdout, stderr, code) = ctx.run(&["config", "get", key]);
        assert_eq!((stdout.trim(), code), (value, 0), "get {key}: {stderr}");
    }

    let written: serde_json::Value = serde_json::from_str(&read(&file)).unwrap();
    assert_eq!(written["nodeCompat"], serde_json::json!(true), "{written}");
    assert_eq!(
        written["preload"],
        serde_json::json!(["./a.ts", "./b.ts"]),
        "{written}"
    );
    assert_eq!(
        written["nodeOptions"],
        serde_json::json!(["--enable-source-maps", "--trace-warnings"]),
        "{written}"
    );
    assert_eq!(read(&ctx.project.join(".npmrc")), "", "{written}");

    // A key with no field row keeps its `.npmrc` routing untouched.
    let (_, stderr, code) = ctx.run(&["config", "set", "auto-install-peers", "false"]);
    assert_eq!(code, 0, "stderr: {stderr}");
    assert!(read(&ctx.project.join(".npmrc")).contains("auto-install-peers=false"));
    assert!(
        !read(&file).contains("auto-install-peers"),
        "an .npmrc key must not leak into nub.jsonc: {}",
        read(&file)
    );
}

/// `config list` has the fields of `nub.jsonc`, and not the `.npmrc` settings that
/// they decide.
#[test]
fn config_list_has_the_fields_of_both_nub_jsonc_files() {
    let ctx = Ctx::new("field-list", MANIFEST);
    let npmrc = "node-linker=isolated\nauto-install-peers=false\n";
    std::fs::write(ctx.project.join(".npmrc"), npmrc).unwrap();
    std::fs::write(
        ctx.project.join("nub.jsonc"),
        r#"{ "install": { "linker": "hoisted" } }"#,
    )
    .unwrap();
    let (_, stderr, code) = ctx.run(&["global", "config", "set", "dlx.consent", "never"]);
    assert_eq!(code, 0, "stderr: {stderr}");

    for (args, expected) in [
        (&["config", "list"][..], [false, true, true, true]),
        (&["config", "list", "--local"], [true, true, true, false]),
        (&["config", "list", "--global"], [false, false, false, true]),
    ] {
        let (list, stderr, code) = ctx.run(args);
        assert_eq!(code, 0, "{args:?}: {stderr}");
        let has = [
            "nodeLinker=isolated",
            "auto-install-peers=false",
            "install.linker=hoisted",
            "dlx.consent=never",
        ]
        .map(|line| list.lines().any(|l| l == line));
        assert_eq!(has, expected, "{args:?}:\n{list}");
        // `config` alone takes the same options and prints the same.
        let bare = [&args[..1], &args[2..]].concat();
        assert_eq!(ctx.run(&bare).0, list, "{bare:?}");
    }
}

/// `nodeOptions` is a pnpm-compatible engine key, so the bare spelling must
/// stay on the `.npmrc` route. Nub's runtime array uses the explicitly
/// namespaced address, while retaining `nodeOptions` as its JSON path.
#[test]
fn node_options_keeps_the_engine_route_and_runtime_alias_is_distinct() {
    let ctx = Ctx::new("node-options-routes", MANIFEST);
    let npmrc = ctx.project.join(".npmrc");
    let nub_jsonc = ctx.project.join("nub.jsonc");
    std::fs::write(&npmrc, "nodeOptions=--trace-warnings\n").unwrap();

    let (stdout, stderr, code) = ctx.run(&["config", "get", "nodeOptions"]);
    assert_eq!((stdout.trim(), code), ("--trace-warnings", 0), "{stderr}");

    let (_, stderr, code) = ctx.run(&[
        "config",
        "set",
        "--local",
        "nodeOptions",
        "--",
        "--no-warnings",
    ]);
    assert_eq!(code, 0, "{stderr}");
    assert!(
        read(&npmrc).contains("nodeOptions=--no-warnings"),
        "the bare engine key must still update .npmrc: {}",
        read(&npmrc)
    );
    assert!(
        !nub_jsonc.exists(),
        "bare nodeOptions must not create nub.jsonc"
    );

    let (_, stderr, code) = ctx.run(&["config", "delete", "--local", "nodeOptions"]);
    assert_eq!(code, 0, "{stderr}");
    assert!(
        !read(&npmrc).contains("nodeOptions="),
        "engine delete must clear the .npmrc key: {}",
        read(&npmrc)
    );

    let (_, stderr, code) = ctx.run(&[
        "config",
        "set",
        "runtime.nodeOptions",
        r#"["--enable-source-maps","--trace-warnings"]"#,
    ]);
    assert_eq!(code, 0, "{stderr}");
    let written: serde_json::Value = serde_json::from_str(&read(&nub_jsonc)).unwrap();
    assert_eq!(
        written["nodeOptions"],
        serde_json::json!(["--enable-source-maps", "--trace-warnings"]),
        "{written}"
    );
    assert!(
        !read(&npmrc).contains("runtime.nodeOptions"),
        "the runtime address must never enter .npmrc"
    );
}

/// The whole reason writes go through a CST edit: `nub.jsonc` is JSON *with
/// comments*, and a `set` that touches one key must leave a hand-authored file
/// intact everywhere else — comments, blank lines, trailing commas, and key
/// order included.
#[test]
fn set_preserves_comments_in_a_hand_authored_project_file() {
    let ctx = Ctx::new("field-comments", MANIFEST);
    let file = ctx.project.join("nub.jsonc");
    let before = "{\n  \
        // relative paths or bare specifiers, loaded in order\n  \
        \"preload\": [\"./setup.ts\"],\n\n  \
        /* the whole V8 flag set is available here */\n  \
        \"v8Flags\": [\"--expose-gc\"],\n  \
        \"install\": {\n    \
            // \"global-virtual-store\" (default) | \"isolated\" | \"hoisted\"\n    \
            \"linker\": \"isolated\",\n  \
        },\n\
        }\n";
    std::fs::write(&file, before).unwrap();

    let (_, stderr, code) = ctx.run(&["config", "set", "install.minimumReleaseAge", "3d"]);
    assert_eq!(code, 0, "stderr: {stderr}");

    let after = read(&file);
    for fragment in [
        "// relative paths or bare specifiers, loaded in order",
        "/* the whole V8 flag set is available here */",
        "// \"global-virtual-store\" (default) | \"isolated\" | \"hoisted\"",
        "\"preload\": [\"./setup.ts\"],",
        "\"v8Flags\": [\"--expose-gc\"],",
        "\"linker\": \"isolated\",",
    ] {
        assert!(after.contains(fragment), "lost {fragment:?}:\n{after}");
    }
    assert!(after.contains("\"minimumReleaseAge\": \"3d\""), "{after}");
}

/// An invalid value is refused with the FILE PARSER's own message, and nothing
/// is written — the writer must never accept a value that would make the next
/// run fail on a file the user did not hand-edit.
#[test]
fn an_invalid_field_value_is_refused_before_anything_is_written() {
    let ctx = Ctx::new("field-invalid", MANIFEST);
    let file = ctx.project.join("nub.jsonc");

    for (key, value, expected) in [
        ("install.minimumReleaseAge", "3", "invalid duration `3`"),
        ("nodeCompat", "yes", "must be a boolean"),
        ("install.linker", "flat", "unknown strategy `flat`"),
    ] {
        let (_, stderr, code) = ctx.run(&["config", "set", key, value]);
        assert_eq!(code, 1, "set {key}={value} must fail: {stderr}");
        assert!(stderr.contains(expected), "set {key}={value}: {stderr}");
    }
    assert!(!file.exists(), "a refused set must not create the file");
}

/// The `dlx` section configures the machine, not a checkout, so it is written to
/// the GLOBAL file with no scope flag and refused at an explicit project scope.
#[test]
fn dlx_consent_targets_the_global_file() {
    let ctx = Ctx::new("field-dlx", MANIFEST);
    let global = ctx.home.join(".config/nub/nub.jsonc");

    let (_, stderr, code) = ctx.run(&["config", "set", "dlx.consent", "never"]);
    assert_eq!(code, 0, "stderr: {stderr}");
    let body = read(&global);
    assert!(body.contains("\"consent\": \"never\""), "{body}");
    assert!(
        !ctx.project.join("nub.jsonc").exists(),
        "a global-only field must not create a project file"
    );

    let (stdout, _, code) = ctx.run(&["config", "get", "dlx.consent"]);
    assert_eq!((stdout.trim(), code), ("never", 0));

    let (_, stderr, code) = ctx.run(&["config", "set", "--local", "dlx.consent", "prompt"]);
    assert_eq!(code, 1, "stderr: {stderr}");
    assert!(stderr.contains("configured globally"), "{stderr}");
}

/// Help must advertise exactly the surface that runs: `init` and `path` are
/// nub's own subcommands, while `explain`/`find`/`tui` are listed by the engine
/// and error on use.
#[test]
fn config_help_lists_the_wired_subcommands_only() {
    let ctx = Ctx::new("config-help", MANIFEST);
    let (stdout, stderr, code) = ctx.run(&["config", "--help"]);
    assert_eq!(code, 0, "stderr: {stderr}");

    let commands = stdout
        .split("Flags:")
        .next()
        .expect("help starts with the command list");
    for wired in ["get", "set", "delete", "list", "init", "path"] {
        assert!(
            commands.contains(wired),
            "{wired} must be listed:\n{stdout}"
        );
    }
    for unwired in ["explain", "find", "tui"] {
        assert!(
            !commands.contains(unwired),
            "{unwired} is refused and must not be listed:\n{stdout}"
        );
    }

    let (path_help, stderr, code) = ctx.run(&["config", "path", "--help"]);
    assert_eq!(code, 0, "stderr: {stderr}");
    assert!(path_help.contains("Usage: nub config path"), "{path_help}");

    let (path_short, stderr, code) = ctx.run(&["config", "path", "-g"]);
    assert_eq!(code, 0, "stderr: {stderr}");
    assert!(path_short.contains("nub.jsonc"), "{path_short}");

    let (init_help, stderr, code) = ctx.run(&["config", "init", "--help"]);
    assert_eq!(code, 0, "stderr: {stderr}");
    assert!(init_help.contains("Usage: nub config init"), "{init_help}");
    assert!(init_help.contains("--global"), "{init_help}");
    assert!(!init_help.contains("--location"), "{init_help}");

    let (set_help, stderr, code) = ctx.run(&["config", "set", "--help"]);
    assert_eq!(code, 0, "stderr: {stderr}");
    assert!(set_help.contains("--global"), "{set_help}");
    assert!(!set_help.contains("--location"), "{set_help}");

    let (global_help, stderr, code) = ctx.run(&["global", "--help"]);
    assert_eq!(code, 0, "stderr: {stderr}");
    assert!(global_help.contains("nub global config"), "{global_help}");

    // `path` is claimed ahead of the parse, so the interception must also
    // survive a bare `config` — no subcommand, no args at all.
    let (_, stderr, code) = ctx.run(&["config"]);
    assert!(!stderr.contains("panicked"), "a bare `config`: {stderr}");
    assert_eq!(code, 0, "{stderr}");
}

/// `stage` is not a real npm/pnpm command and is no longer in the verb
/// table — it falls through to the generic unknown-command path, never the
/// npm-only diagnostic.
#[test]
fn stage_is_an_unknown_command_not_an_npm_only_fallback() {
    let ctx = Ctx::new("stage", MANIFEST);
    let (_stdout, stderr, code) = ctx.run(&["stage"]);
    assert_ne!(code, 0);
    assert!(
        !stderr.contains("ERR_NUB_NPM_ONLY_COMMAND"),
        "stage must not be an npm-only fallback: {stderr}"
    );
}

#[cfg(unix)]
#[test]
fn store_status_checks_bundled_dependencies_in_the_declaring_variant() {
    let ctx = Ctx::new("store-status", MANIFEST);
    let status = || ctx.run(&["store", "status"]);
    assert_eq!(status().2, 0);
    let root = ctx.home.join(".cache/nub/pm/store/v1");
    let modules = root.join("broken/node_modules");
    let parent = modules.join("parent");
    let child = parent.join("node_modules/child");
    let target = root.join("other/node_modules/@scope/dep");
    std::fs::create_dir_all(&target).unwrap();
    std::fs::create_dir_all(&child).unwrap();
    std::fs::write(
        parent.join("package.json"),
        r#"{"dependencies":{"child":"1","removed":"1","platform":"1"},"optionalDependencies":{"platform":"1"}}"#,
    )
    .unwrap();
    std::fs::write(child.join("package.json"), r#"{"dependencies":{"@scope/dep":"1","optional":"1"},"optionalDependencies":{"optional":"1"}}"#).unwrap();
    std::fs::create_dir_all(modules.join("@scope")).unwrap();
    let link = modules.join("@scope/dep");
    std::os::unix::fs::symlink(&target, &link).unwrap();
    std::fs::remove_file(&link).unwrap();
    let (stdout, _, code) = status();
    assert_ne!(code, 0);
    assert!(
        stdout.contains(
            "broken/node_modules/parent/node_modules/child: missing dependency @scope/dep"
        ),
        "{stdout}"
    );
    std::os::unix::fs::symlink(target.join("missing"), &link).unwrap();
    assert_ne!(status().2, 0);
    std::fs::remove_file(&link).unwrap();
    std::os::unix::fs::symlink(target, link).unwrap();
    assert_eq!(status().2, 0);
}
