//! A global install, a `dlx` scratch project and the global-links commands act on
//! directories Nub owns, so the project they run from neither blocks them nor
//! shapes what they install. Offline by construction: the registry is
//! in-process.

mod scratch;

use base64::Engine as _;
use sha2::{Digest, Sha512};
use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

// Inline `npm pack` output, so the fixture needs no test-only tar dependency.
// `tool` has a `tool` bin that prints the version of its `dep@^1.0.0`; `dep` has
// 1.0.0, published in 2020, and 1.1.0, published in 2024.
// `builder`'s postinstall writes `String(process.versions.pnp)` to
// `pnp-mark.txt` in its own directory. `@acme/tool` is an empty package.
const TOOL_TGZ: &str = "H4sIACF2J2sAA+2XUU7bMBjHC489hcleQELJ5ziOC4iHgkBUQhPdpEnwMMlLPkGgtUOSVkWot+AqSDvMbrBLzF1XoQWxFpEWrfXvxXIcx46dn//KmRycoIwx81IZ3chLrFUPAAjOyag0lEsAnwKhnFEaCgYBJUB9TqFGBnOYyzN6eSEzM5W3Pqf8cv8JDEi3SLq4T8WOEEHD58INmdmNBqWizgU5bR00Px2etL4cuQNZFJkb6a4r07SDbprpPiqpItxvtlvN+ONdEPpXx8VFux7skM+m0+n5vzqtrdeKH99/Xh09PtTfex1WlT/We/McY5r/o8rf/kPoG//5PCc1YcX9n+z/WTkH3Otcq2rGMOsRBsFrzn8O3J7/C+GF8z8QPjBmz/+lZ+J/9dY/Mc1/ymjJf0aB1sibnZyFFff/3lGyi86uU2jdcbadPmZ5opW5QF1wwVz5lpja/bh914k6iflGnOG2E2OKKkYVJZiPbjB10/513G04fO8Xs8zE8/wf73CVY7w+/1kYCpv/i+Cl/79GA1hg83/pmfhfvfVPTPMfwnL+U+H7Nv8XwYcNr5dnngl5D1WfKB1jPdIq10bVjr7czPC2l2S4+Tvet7b2rKgWi8WyHPwCaIC70AAaAAA=";
const DEP_1_0_0_TGZ: &str = "H4sIACF2J2sAA+2W3U7CMBSA0UueotkNN2acdu3KNFygwUBCDGhioncNawR1PxmDzBjfwlcx8WF8A1/CYpjEoaJhQIR+N02bdD3r9p1z2iJpSOHKqByK7o24koX8AQDOGBqPiuwIQDAgzCyMbW4BxQgwYRgKKFlCLDMMB7GIVCiLPif7cv8EC5AX9z1ZxdzhnFYI46ZNLbCwQ1mRcdRqHtZOjxrN87qZiDiOzG7gmSIMb6UZRsFI+sLvymqt06y5J3fUJr3j+LJTpA46U5taFz9t2tktxC/Pr73602Nx3fewrUysLy/zjHn+jyef/QebKP/ZMoNK2XL/0+/f/qgDfd+ViXk9yO8MdR82pX/J/5QQrvP/Kvgu/3NKK1zn/40n9T9/66fM8181G9n+T/2GBbSwk79hy/33AneorJRJGETxAFVRCZtgQulg3YFpVsJs/Z+sqFwQ+PmcMbf+A8/4z4DZuv6vAuJ8Vf+JY2OL6PK/+aT+52/9lLn13yYZ/y0MVNf/VXBv+MKTxr7hytDYM0YyGvQDX83f2wC14on+eJr2h8bDuiPWaDQaTR68AYJcN0IAGgAA";
const DEP_1_1_0_TGZ: &str = "H4sIACF2J2sAA+2X3UrDMBSAq5d7itAbb6RL0qTplF1MmWwwZFMQ9C6swVXtD203KuJb+CqCD+Mb+BJmsjrsmHOs63DLdxMSSHOa9jsn6fK0JbgjomrI+/f8VmjFAyFklIJxK8m3EGIEAaImQhYzIUEAIkwR1EC6hlhmGMYJj2Qoqz4n/3L/BBMCL3E9UUesxhixMWWGRbFtY2zZFcpAp33SuDhtta+aRsqTJDL6gWfwMHwQRhgFI+Fzvy/qjV674Zw/EgsPzpKbXoXUwKWc1Ln+bdLevpa8v30Mmq8vlU3vw64ysb66zjUW+T/u/PQfWlj6T9cZVMaO+599/+53HXB9R6TGXVzcGnI/LEKWyf8EY6byfxnMyf81ExFmqfy/9WT+F2/9lEX+QxPlz3/yN9TAyk7+hR333wucobRSpGEQJTGogwNkIAMeHG86MEUpzNb/yYjMBYFfzBrL138Kqbr/lcK8+x+ybYpU/d96Mv+Lt37Kwvpv4Zz/JoJE1f8yeNJ97gn9SHdEqB/qIxHFbuDL/tcxQI543B13s/Oh/rzpiBUKhUJRBJ+I2bDJABoAAA==";
const ACME_TOOL_TGZ: &str = "H4sIAKePJ2sAA+2V3UrDMBSAq5d7itBryU66JIcKA6dMNhiyKQh6F7rgpmtTujgn4lv4KoIP4xv4EnbgEOvYEDrFLd9NyB/nJOE76appS6u+zqqpim7UlfbKBwBQCDJrc4otQMCAMFFjDAElRwKMc1HzyHQNuXzjdmxVlqeSGWOXrbsbaD1aMl883D+hBiS2w1jXGYaIgmPIKAtkyEFyVhFIOu3DxulRq33epFNlbUYjE1OVpiNN08xMdKKSSNcbvXajf3LPZTA4tpe9Cg/JWb6pc7Fs086uZ19f3gbN56fKX9/DtvJhfXWdMVb5P+t89T8QMvdfrDOpOVvu//z9u8V/gF6PTVJOjPw+JOc/qf8IzNX/X2Fx/UcIEAPp6v/GM/e/fOs/WeU/iKL/Ajj3CJSdyCK23P8HP1Gx9vf9AxXFumqNGfl7/kRn46FJ8mFGgYL/6Px0OByODeMdIp/eTAASAAA=";
const BUILDER_TGZ: &str = "H4sIABaMJ2sAA+2W0U7bMBiFu132KSxftRIzv5s4Tpm46CYQldAEVELa7rzUoxmJk9kuFCHeYq+CxMPsDfYSGNQOLYhWSGmnrv5urDi2/MfOOcdHYnIgxVDq7VIk5+JMNuoHADhj6KF1VFuADgVEWUAphwg6EQIahiFtoMkSannG2FihXSm6KOy8cZcjKbM576sftyYEgHKb5nKX8i7nLIh5TFgcxUAjGjcZR4f9D72Tjwf90z0yEdZqkhQ5EWWZSVLq4kIqoRK52zvu94afrsKoM9q3X46bYRcN3KTDz/MmvXnbsL/ufo/2bn82//U+bCpT1W8vc41F+n94+Fv/Hcac/tkyi5qx4fqfnf/RnxzIhT4n302Na7j9iMLwNf4fAQTe/1fBC/7fdYfi/X8DmOm/ftU/sUj/lAbV+x8EYQPBUqqpsOH61/LHONWyhb8Z3CaXOrVyP83k4EolLVyq8t3jj2EnFm+hgdWpOms5BSfSGHIhtUkLZYgb1m6/9xJeR57n/7THmUGh6lnj9fnPnSn4/F8FL+S/Oy/gkc///56Z/utX/ROL8z+q6J9BwHz+r4JrrEQu8Q7+Ok4zZ/94C09z3fVRAgRcj0l0WlqDd65xWRibKrdnWeYGqGIo0fTqiG9uvIo9Ho9nbbgHzQvdmgAaAAA=";

struct Registry {
    url: String,
    stop: Arc<AtomicBool>,
    server: Option<thread::JoinHandle<()>>,
}

impl Registry {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let url = format!("http://{}/", listener.local_addr().unwrap());

        let mut responses = HashMap::new();
        let mut packument = |name: &str, versions: &[(&str, &str, serde_json::Value)]| {
            let mut entries = serde_json::Map::new();
            let mut times = serde_json::Map::new();
            for (version, encoded, dependencies) in versions {
                let tarball = base64::engine::general_purpose::STANDARD
                    .decode(encoded)
                    .unwrap();
                let integrity = format!(
                    "sha512-{}",
                    base64::engine::general_purpose::STANDARD.encode(Sha512::digest(&tarball))
                );
                let file = format!("{name}-{version}.tgz");
                entries.insert(
                    version.to_string(),
                    serde_json::json!({
                        "name": name,
                        "version": version,
                        "dependencies": dependencies,
                        "bin": if name == "tool" { serde_json::json!({ "tool": "cli.js" }) } else { serde_json::json!({}) },
                        "scripts": if name == "builder" { serde_json::json!({ "postinstall": "node mark.js" }) } else { serde_json::json!({}) },
                        "hasInstallScript": name == "builder",
                        "dist": { "tarball": format!("{url}{file}"), "integrity": integrity },
                    }),
                );
                let year = if *version == "1.1.0" { 2024 } else { 2020 };
                times.insert(
                    version.to_string(),
                    format!("{year}-01-01T00:00:00.000Z").into(),
                );
                responses.insert(format!("/{file}"), tarball);
            }
            let latest = versions.last().unwrap().0;
            let body = serde_json::json!({
                "name": name,
                "dist-tags": { "latest": latest },
                "versions": entries,
                "time": times,
            });
            let route = format!("/{}", name.replace('/', "%2F"));
            responses.insert(route, serde_json::to_vec(&body).unwrap());
        };
        packument(
            "tool",
            &[("1.0.0", TOOL_TGZ, serde_json::json!({ "dep": "^1.0.0" }))],
        );
        packument("builder", &[("1.0.0", BUILDER_TGZ, serde_json::json!({}))]);
        packument(
            "@acme/tool",
            &[("1.0.0", ACME_TOOL_TGZ, serde_json::json!({}))],
        );
        packument(
            "dep",
            &[
                ("1.0.0", DEP_1_0_0_TGZ, serde_json::json!({})),
                ("1.1.0", DEP_1_1_0_TGZ, serde_json::json!({})),
            ],
        );

        let stop = Arc::new(AtomicBool::new(false));
        let server_stop = stop.clone();
        let responses = Arc::new(responses);
        let server = thread::spawn(move || {
            while !server_stop.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let responses = responses.clone();
                        thread::spawn(move || {
                            let _ = serve_one(stream, &responses);
                        });
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(error) => panic!("registry fixture failed: {error}"),
                }
            }
        });
        Self {
            url,
            stop,
            server: Some(server),
        }
    }
}

impl Drop for Registry {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(server) = self.server.take() {
            let _ = server.join();
        }
    }
}

/// Reads the request to its end, then half-closes and drains: closing a socket
/// with unread bytes aborts the response the client is still reading. BSD `accept`
/// also inherits the listener's non-blocking flag, hence the explicit reset.
fn serve_one(mut stream: TcpStream, responses: &HashMap<String, Vec<u8>>) -> std::io::Result<()> {
    stream.set_nonblocking(false)?;
    stream.set_read_timeout(Some(Duration::from_secs(10)))?;
    stream.set_write_timeout(Some(Duration::from_secs(10)))?;

    let mut buf = [0_u8; 4096];
    let mut request = Vec::new();
    while !request.windows(4).any(|w| w == b"\r\n\r\n") {
        match stream.read(&mut buf)? {
            0 => break,
            size => request.extend_from_slice(&buf[..size]),
        }
    }
    let request = String::from_utf8_lossy(&request);
    let path = request.split_whitespace().nth(1).unwrap_or("/");
    let (status, body) = match responses.get(path) {
        Some(body) => ("200 OK", body.as_slice()),
        None => ("404 Not Found", b"not found".as_slice()),
    };
    let headers = format!(
        "HTTP/1.1 {status}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
        body.len()
    );
    stream.write_all(headers.as_bytes())?;
    stream.write_all(body)?;
    stream.flush()?;

    stream.shutdown(Shutdown::Write)?;
    while stream.read(&mut buf)? > 0 {}
    Ok(())
}

fn tmpdir() -> PathBuf {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let dir = scratch::dir().join(format!(
        "nub-detached-scope-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn nub(project: &Path, home: &Path, args: &[&str]) -> Output {
    nub_command(project, home, args)
        .output()
        .expect("spawn nub")
}

/// Every folder a global command writes in (data, bins, profiles, user config) is
/// below `home`.
fn nub_command(project: &Path, home: &Path, args: &[&str]) -> Command {
    let mut command = scratch::nub();
    command
        .args(args)
        .current_dir(project)
        .env("CI", "false")
        .envs(scratch::home_env(home))
        .env("SHELL", "/bin/sh")
        .env("NUB_SELF_SHIM", "0");
    command
}

/// A home whose user `.npmrc` points at `registry`.
fn user_home(root: &Path, registry: &Registry) -> PathBuf {
    let home = root.join("home");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::write(
        home.join(".npmrc"),
        format!("registry={}\nfetch-retries=0\n", registry.url),
    )
    .unwrap();
    home
}

/// The last line a command printed: for `dlx`, what the tool it ran printed.
fn last_line(out: &Output) -> String {
    let stdout = String::from_utf8_lossy(&out.stdout);
    stdout.lines().last().unwrap_or_default().to_string()
}

fn assert_ok(out: &Output, what: &str) {
    assert!(
        out.status.success(),
        "{what} failed:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// Every file under `dir` named one of `names`. Symlinks are not followed:
/// each package directory is reached once, at its real path.
fn files_named(dir: &Path, names: &[&str]) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let Ok(entries) = std::fs::read_dir(dir) else {
        return found;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.is_dir() {
            found.extend(files_named(&path, names));
        } else if meta.is_file()
            && path
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| names.contains(&n))
        {
            found.push(path);
        }
    }
    found
}

/// The text of every lockfile under `dir`.
fn lockfiles_under(dir: &Path) -> String {
    files_named(dir, &["nub.lock", "pnpm-lock.yaml"])
        .iter()
        .map(|path| std::fs::read_to_string(path).unwrap())
        .collect()
}

#[test]
fn a_global_install_ignores_the_project_it_runs_from() {
    let registry = Registry::start();
    let root = tmpdir();
    let home = user_home(&root, &registry);
    // Relative global directories in the user's config are the user's: they
    // resolve against home, wherever a command runs.
    let mut npmrc = std::fs::read_to_string(home.join(".npmrc")).unwrap();
    npmrc.push_str("globalDir=global-root\nglobalBinDir=global-bin\n");
    std::fs::write(home.join(".npmrc"), npmrc).unwrap();

    // The project pins the tool's dependency below its latest, and its `.npmrc`
    // names other global directories. Both are the project's, not the global
    // install's.
    let pinned = root.join("pinned");
    std::fs::create_dir_all(pinned.join("node_modules")).unwrap();
    let manifest = r#"{"name":"pinned","version":"1.0.0","overrides":{"dep":"1.0.0"}}"#;
    std::fs::write(pinned.join("package.json"), manifest).unwrap();
    let elsewhere = root.join("elsewhere");
    std::fs::write(
        pinned.join(".npmrc"),
        format!("globalDir={0}\nglobalBinDir={0}\n", elsewhere.display()),
    )
    .unwrap();

    assert_ok(&nub(&pinned, &home, &["add", "-g", "tool"]), "add -g");
    let locks = lockfiles_under(&home);
    assert!(
        locks.contains("dep@1.1.0"),
        "the global install should resolve dep to its latest: {locks}"
    );
    assert!(
        !locks.contains("dep@1.0.0"),
        "the project's override must not reach the global install: {locks}"
    );
    assert_eq!(
        std::fs::read_to_string(pinned.join("package.json")).unwrap(),
        manifest
    );
    assert!(!pinned.join("nub.lock").exists());
    assert!(
        !pinned.join("node_modules/.nub-engine").exists(),
        "a global install must not stamp the project's tree as built"
    );
    assert!(
        !elsewhere.exists(),
        "a project's .npmrc must not move the global directories"
    );
    for (verb, leaf) in [("root", "global-root"), ("bin", "global-bin")] {
        for cwd in [&pinned, &root] {
            let out = nub(cwd, &home, &[verb, "-g"]);
            assert_ok(&out, verb);
            let path = String::from_utf8_lossy(&out.stdout);
            assert!(
                Path::new(path.trim()).starts_with(home.join(leaf)),
                "{verb} -g should report the directory add -g used: {path}"
            );
        }
    }
    let outdated = nub(&pinned, &home, &["outdated", "-g"]);
    assert_ok(&outdated, "outdated -g");
    assert!(
        !String::from_utf8_lossy(&outdated.stderr).contains("No lockfile"),
        "outdated -g reads the global packages, not the project's lockfile"
    );

    // A Yarn Plug'n'Play project, which nub refuses to install into. Its
    // `.pnp.cjs`, here only the `process.versions.pnp` mark Yarn's runtime
    // sets, belongs to that project alone.
    let pnp = root.join("pnp");
    std::fs::create_dir_all(&pnp).unwrap();
    std::fs::write(
        pnp.join("package.json"),
        r#"{"name":"pnp-app","version":"1.0.0"}"#,
    )
    .unwrap();
    std::fs::write(pnp.join("yarn.lock"), "# yarn lockfile v1\n").unwrap();
    std::fs::write(pnp.join(".yarnrc.yml"), "nodeLinker: pnp\n").unwrap();
    std::fs::write(pnp.join(".pnp.cjs"), "process.versions.pnp = \"3\";\n").unwrap();
    let refused = nub(&pnp, &home, &["install"]);
    assert!(
        !refused.status.success()
            && String::from_utf8_lossy(&refused.stderr).contains("ERR_NUB_PNP_UNSUPPORTED"),
        "the fixture must be a project nub refuses to install: {}",
        String::from_utf8_lossy(&refused.stderr)
    );
    for args in [
        &["dlx", "tool"][..],
        &["add", "-g", "tool"],
        &["link"],
        &["unlink", "-g"],
        &["remove", "-g", "tool"],
        &["add", "-g", "builder", "--allow-build=builder"],
        &["ls", "-g"],
        &["ignored-builds", "-g"],
    ] {
        assert_ok(&nub(&pnp, &home, args), &args.join(" "));
    }
    // A named global unlink reads no project at all.
    assert_ok(&nub(&pnp, &home, &["link"]), "link");
    assert_ok(
        &nub(&root, &home, &["unlink", "-g", "pnp-app"]),
        "unlink -g pnp-app",
    );
    let marks = files_named(&home, &["pnp-mark.txt"]);
    assert!(!marks.is_empty(), "the approved postinstall should run");
    for mark in marks {
        assert_eq!(
            std::fs::read_to_string(&mark).unwrap(),
            "undefined",
            "a global package's build must not load the caller's Plug'n'Play runtime"
        );
    }
    assert_eq!(
        std::fs::read_to_string(pnp.join("yarn.lock")).unwrap(),
        "# yarn lockfile v1\n"
    );

    let _ = std::fs::remove_dir_all(&root);
}

/// A global command touches the packages it names, as in pnpm. The exception is a
/// comma-separated list, whose packages come and go as one.
#[test]
fn a_global_command_leaves_the_packages_it_does_not_name() {
    let registry = Registry::start();
    let root = tmpdir();
    let home = user_home(&root, &registry);
    let run = |args: &[&str]| {
        let out = nub(&root, &home, args);
        assert_ok(&out, &args.join(" "));
        String::from_utf8_lossy(&out.stderr).into_owned()
    };
    let installed = || {
        let out = nub(&root, &home, &["ls", "-g", "--json"]);
        assert_ok(&out, "ls -g");
        let packages: Vec<serde_json::Value> = serde_json::from_slice(&out.stdout).unwrap();
        let mut packages: Vec<String> = packages
            .iter()
            .map(|package| format!("{}@{}", package["name"], package["version"]).replace('"', ""))
            .collect();
        packages.sort();
        packages.join(" ")
    };
    let bin = nub(&root, &home, &["bin", "-g"]);
    let bin = PathBuf::from(String::from_utf8(bin.stdout).unwrap().trim());
    let tool = bin.join(if cfg!(windows) { "tool.cmd" } else { "tool" });
    let installs = || {
        files_named(&home, &["package.json"])
            .into_iter()
            .filter(|path| {
                std::fs::read_to_string(path)
                    .unwrap()
                    .contains("aube-global")
            })
    };

    run(&["add", "-g", "tool", "dep@1.0.0"]);
    run(&["add", "-g", "dep"]);
    assert_eq!(installed(), "dep@1.1.0 tool@1.0.0");
    run(&["remove", "-g", "dep"]);
    assert_eq!(installed(), "tool@1.0.0");
    assert!(tool.exists());

    // Nub 0.11 put all that one command was given into one install, like a group
    // but without its name.
    let bundle = || {
        run(&["add", "-g", "tool,dep@1.0.0,@acme/tool"]);
        for manifest in installs() {
            let text = std::fs::read_to_string(&manifest).unwrap();
            std::fs::write(manifest, text.replace("aube-global-group", "aube-global")).unwrap();
        }
        assert_eq!(installs().count(), 1);
    };
    bundle();
    run(&["add", "-g", "dep"]);
    assert_eq!(installed(), "@acme/tool@1.0.0 dep@1.1.0 tool@1.0.0");
    assert_eq!(installs().count(), 2);
    assert!(tool.exists());
    run(&["update", "-g"]);
    assert_eq!(installed(), "@acme/tool@1.0.0 dep@1.1.0 tool@1.0.0");
    let locks = files_named(&home, &["nub.lock"]);
    let locks: Vec<(PathBuf, Vec<u8>)> = locks
        .into_iter()
        .map(|lock| (lock.clone(), std::fs::read(lock).unwrap()))
        .collect();
    for (lock, _) in &locks {
        std::fs::write(lock, "{").unwrap();
    }
    let failed = nub(&root, &home, &["remove", "-g", "tool"]);
    assert!(!failed.status.success() && tool.exists());
    for (lock, text) in locks {
        std::fs::write(lock, text).unwrap();
    }
    run(&["remove", "-g", "tool"]);
    assert_eq!(installed(), "@acme/tool@1.0.0 dep@1.1.0");
    assert!(tool.symlink_metadata().is_err());
    run(&["remove", "-g", "dep", "@acme/tool"]);
    assert_eq!(installs().count(), 0);

    run(&["add", "-g", "tool,dep@1.0.0"]);
    let replaced = run(&["add", "-g", "dep"]);
    assert_eq!(installed(), "dep@1.1.0");
    assert!(
        replaced.contains("WARN_NUB_GLOBAL_GROUP_REPLACED")
            && replaced.contains("nub add -g tool@1.0.0"),
        "{replaced}"
    );
    run(&["add", "-g", "tool,dep"]);
    let split = run(&["add", "-g", "tool", "dep"]);
    assert!(!split.contains("WARN_NUB_GLOBAL_GROUP_REPLACED"), "{split}");
    assert_eq!(installs().count(), 2);
    run(&["add", "-g", "tool,dep"]);
    assert_eq!(installs().count(), 1);
    let removed = run(&["remove", "-g", "dep"]);
    assert!(
        removed.contains("Removed global tool, installed in one group with dep"),
        "{removed}"
    );
    assert_eq!(installs().count(), 0);
    assert!(tool.symlink_metadata().is_err());

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn only_a_scratch_install_reads_the_project_registry_config() {
    let registry = Registry::start();
    let root = tmpdir();
    let home = user_home(&root, &registry);

    // A Bun project whose `bunfig.toml` sends a scope to a registry nothing
    // serves. A scope, because the user's own `registry` outranks a project's.
    let bun = root.join("bun");
    std::fs::create_dir_all(&bun).unwrap();
    std::fs::write(
        bun.join("package.json"),
        r#"{"name":"bun-app","version":"1.0.0","packageManager":"bun@1.2.0"}"#,
    )
    .unwrap();
    std::fs::write(
        bun.join("bunfig.toml"),
        "[install.scopes]\n\"@acme\" = \"http://127.0.0.1:9/\"\n",
    )
    .unwrap();

    // `dlx` fetches from the project's registry, as `bunx` does. It runs
    // first, so nothing is cached yet.
    let scratch = nub(&bun, &home, &["dlx", "@acme/tool"]);
    let stderr = String::from_utf8_lossy(&scratch.stderr);
    assert!(
        !scratch.status.success() && stderr.contains("127.0.0.1:9"),
        "dlx should fetch from the bunfig.toml registry: {stderr}"
    );
    // A global install reads the user's config alone.
    assert_ok(&nub(&bun, &home, &["add", "-g", "@acme/tool"]), "add -g");

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn a_detached_install_runs_no_project_pnpmfile() {
    let registry = Registry::start();
    let root = tmpdir();
    let home = user_home(&root, &registry);

    // A pnpm project whose `.npmrc` names a pnpmfile, by a path that means
    // nothing in the scratch project `dlx` copies that config to.
    let hooked = root.join("hooked");
    std::fs::create_dir_all(&hooked).unwrap();
    std::fs::write(
        hooked.join("package.json"),
        r#"{"name":"hooked","version":"1.0.0","packageManager":"pnpm@10.12.0","dependencies":{"dep":"1.0.0"}}"#,
    )
    .unwrap();
    std::fs::write(hooked.join(".npmrc"), "pnpmfile=hooks.cjs\n").unwrap();
    std::fs::write(
        hooked.join("hooks.cjs"),
        "module.exports = { hooks: { readPackage() { throw new Error('project hook ran'); } } };\n",
    )
    .unwrap();

    let install = nub(&hooked, &home, &["install"]);
    let stderr = String::from_utf8_lossy(&install.stderr);
    // Where the message wraps depends on the length of the temp path.
    let unwrapped: Vec<_> = stderr.split_whitespace().collect();
    assert!(
        !install.status.success() && unwrapped.join(" ").contains("project hook ran"),
        "the project's own install should run the hook: {stderr}"
    );
    for args in [&["dlx", "tool"][..], &["add", "-g", "tool"]] {
        assert_ok(&nub(&hooked, &home, args), &args.join(" "));
    }

    let _ = std::fs::remove_dir_all(&root);
}

/// The scratch install shares none of the project's directories. Sharing its
/// virtual store would remove the packages the project has installed there.
#[test]
fn dlx_leaves_the_projects_installed_packages_alone() {
    let registry = Registry::start();
    let root = tmpdir();
    let home = user_home(&root, &registry);
    let app = root.join("app");
    std::fs::create_dir_all(&app).unwrap();
    std::fs::write(
        app.join("package.json"),
        r#"{"name":"app","version":"1.0.0","packageManager":"pnpm@10.12.0","dependencies":{"dep":"1.0.0"}}"#,
    )
    .unwrap();
    let npmrc = format!(
        "virtual-store-dir={}/store\n",
        app.display().to_string().replace('\\', "/")
    );
    std::fs::write(app.join(".npmrc"), &npmrc).unwrap();

    assert_ok(&nub(&app, &home, &["install"]), "install");
    let installed = app.join("node_modules/dep/package.json");
    assert!(app.join("store").is_dir() && installed.is_file());

    // A linker the project's own install would refuse.
    std::fs::write(app.join(".npmrc"), npmrc + "node-linker=pnp\n").unwrap();
    assert_ok(&nub(&app, &home, &["dlx", "tool"]), "dlx tool");
    assert!(
        installed.is_file(),
        "dlx removed a package the project had installed"
    );

    let _ = std::fs::remove_dir_all(&root);
}

/// Days since 2022, between `dep`'s two releases, so a release age this long
/// picks 1.0.0.
fn days_since_2022() -> u64 {
    let today = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
    today.as_secs() / 86_400 - 18_993
}

/// A project's release age is its policy on what may be fetched, wherever its
/// package manager keeps it, so it covers a tool fetched from inside the project
/// and outranks the user's own. A global install is not the project's.
#[test]
fn only_a_scratch_install_takes_the_projects_release_age() {
    let registry = Registry::start();
    let root = tmpdir();
    let days = days_since_2022();
    let minutes = days * 1_440;
    let seconds = days * 86_400;
    for (package_manager, file, config) in [
        (
            "pnpm@10.12.0",
            ".npmrc",
            format!("minimum-release-age={minutes}\n"),
        ),
        (
            "",
            "nub.jsonc",
            format!(r#"{{ "install": {{ "minimumReleaseAge": "{days}d" }} }}"#),
        ),
        (
            "pnpm@10.12.0",
            "pnpm-workspace.yaml",
            format!("minimumReleaseAge: {minutes}\n"),
        ),
        (
            "pnpm@11.0.0",
            "pnpm-workspace.yaml",
            format!("minimumReleaseAge: {minutes}\n"),
        ),
        (
            "bun@1.3.0",
            "bunfig.toml",
            format!("[install]\nminimumReleaseAge = {seconds}\n"),
        ),
        (
            "yarn@4.10.3",
            ".yarnrc.yml",
            format!("npmMinimalAgeGate: {minutes}\n"),
        ),
    ] {
        let case = format!("{file} {package_manager}");
        let app = root.join("app");
        let subdir = app.join("src");
        std::fs::create_dir_all(&subdir).unwrap();
        let mut manifest = serde_json::json!({ "name": "app", "version": "1.0.0" });
        if !package_manager.is_empty() {
            manifest["packageManager"] = package_manager.into();
        }
        std::fs::write(app.join("package.json"), manifest.to_string()).unwrap();
        std::fs::write(app.join(file), config).unwrap();
        let home = user_home(&root.join("user"), &registry);
        let user_config = home.join(".config/nub");
        std::fs::create_dir_all(&user_config).unwrap();
        std::fs::write(
            user_config.join("nub.jsonc"),
            r#"{ "install": { "minimumReleaseAge": "1d" } }"#,
        )
        .unwrap();

        for dir in [&app, &subdir] {
            let dlx = nub(dir, &home, &["dlx", "tool"]);
            assert_ok(&dlx, &case);
            assert_eq!(last_line(&dlx), "1.0.0", "{case}: dlx in {dir:?}");
        }
        assert_ok(&nub(&app, &home, &["add", "-g", "tool"]), &case);
        let locks = lockfiles_under(&home);
        assert!(locks.contains("dep@1.1.0"), "{case}: add -g: {locks}");

        std::fs::remove_dir_all(&app).unwrap();
        std::fs::remove_dir_all(root.join("user")).unwrap();
    }

    let _ = std::fs::remove_dir_all(&root);
}

/// `nub.jsonc` in the user's config directory holds their defaults for every
/// install nub makes, whichever package manager the project uses.
#[test]
fn a_detached_install_reads_the_users_nub_jsonc() {
    let registry = Registry::start();
    let root = tmpdir();
    let app = root.join("app");
    std::fs::create_dir_all(&app).unwrap();
    let days = days_since_2022();

    for manifest in [
        r#"{"name":"app","version":"1.0.0"}"#,
        r#"{"name":"app","version":"1.0.0","packageManager":"pnpm@11.0.0"}"#,
    ] {
        std::fs::write(app.join("package.json"), manifest).unwrap();
        let home = user_home(&root.join("user"), &registry);
        let user_config = home.join(".config/nub");
        std::fs::create_dir_all(&user_config).unwrap();
        std::fs::write(
            user_config.join("nub.jsonc"),
            format!(r#"{{ "install": {{ "minimumReleaseAge": "{days}d" }} }}"#),
        )
        .unwrap();

        let dlx = nub(&app, &home, &["dlx", "tool"]);
        assert_ok(&dlx, "dlx tool");
        assert_eq!(last_line(&dlx), "1.0.0", "dlx in {manifest}");
        assert_ok(&nub(&app, &home, &["add", "-g", "tool"]), "add -g tool");
        let locks = lockfiles_under(&home);
        assert!(locks.contains("dep@1.0.0"), "add -g in {manifest}: {locks}");

        std::fs::remove_dir_all(root.join("user")).unwrap();
    }

    let _ = std::fs::remove_dir_all(&root);
}

/// `pnpm dlx tool@catalog:` runs the version the workspace pins. The workspace
/// needs no `package.json` of its own, and a member that declares `workspaces`
/// still finds the catalog above it, as in an install.
#[test]
fn dlx_reads_the_catalog_of_a_pnpm_workspace() {
    let registry = Registry::start();
    let root = tmpdir();
    let home = user_home(&root, &registry);
    let app = root.join("app");
    let member = app.join("member");
    std::fs::create_dir_all(&member).unwrap();
    std::fs::write(app.join("pnpm-workspace.yaml"), "catalog:\n  tool: 1.0.0\n").unwrap();
    std::fs::write(
        member.join("package.json"),
        r#"{"name":"member","packageManager":"pnpm@11.0.0","workspaces":["libs/*"]}"#,
    )
    .unwrap();

    for manifest in [app.join("package.json"), root.join("package.json")] {
        std::fs::write(
            &manifest,
            r#"{"name":"app","packageManager":"pnpm@11.0.0"}"#,
        )
        .unwrap();
        for dir in [&app, &member] {
            let case = format!("dlx tool@catalog: in {dir:?}, with {manifest:?}");
            let dlx = nub(dir, &home, &["dlx", "tool@catalog:"]);
            assert_ok(&dlx, &case);
            assert_eq!(last_line(&dlx), "1.1.0", "{case}");
        }
        std::fs::remove_file(&manifest).unwrap();
    }

    let _ = std::fs::remove_dir_all(&root);
}

/// Scaffolders pick the package manager they run from the user agent.
#[test]
fn a_fetched_tool_sees_the_package_manager_of_the_project_it_runs_in() {
    let registry = Registry::start();
    let root = tmpdir();
    let home = user_home(&root, &registry);
    let lockfile = "lockfileVersion: '9.0'\n";
    for (project, manifest, lockfile, leads) in [
        (
            "declared",
            r#"{"name":"app","packageManager":"pnpm@10.12.0"}"#,
            None,
            "pnpm/10.12.0 nub/",
        ),
        ("locked", r#"{"name":"app"}"#, Some(lockfile), "pnpm/"),
        ("plain", r#"{"name":"app"}"#, None, "nub/"),
    ] {
        let app = root.join(project);
        std::fs::create_dir_all(&app).unwrap();
        std::fs::write(app.join("package.json"), manifest).unwrap();
        if let Some(lockfile) = lockfile {
            std::fs::write(app.join("pnpm-lock.yaml"), lockfile).unwrap();
        }
        let print_user_agent = "node -p process.env.npm_config_user_agent";
        let out = nub(
            &app,
            &home,
            &["dlx", "--shell-mode", "-p", "tool", print_user_agent],
        );
        assert_ok(&out, project);
        assert!(
            last_line(&out).starts_with(leads),
            "{project}: the user agent should lead with {leads}: {}",
            last_line(&out)
        );
    }

    let _ = std::fs::remove_dir_all(&root);
}

/// `link <dir>` makes a junction on Windows, which `remove_file` refuses.
#[test]
fn unlink_removes_a_linked_directory_and_leaves_its_target() {
    let registry = Registry::start();
    let root = tmpdir();
    let home = user_home(&root, &registry);
    let app = root.join("app");
    std::fs::create_dir_all(&app).unwrap();
    std::fs::write(
        app.join("package.json"),
        r#"{"name":"app","version":"1.0.0"}"#,
    )
    .unwrap();

    for (name, dir, unlink) in [
        ("lib", "lib", &["unlink", "lib"][..]),
        ("@acme/lib", "scoped-lib", &["unlink"]),
    ] {
        let lib = root.join(dir);
        std::fs::create_dir_all(&lib).unwrap();
        let manifest = format!(r#"{{"name":"{name}","version":"1.0.0"}}"#);
        std::fs::write(lib.join("package.json"), &manifest).unwrap();

        assert_ok(&nub(&app, &home, &["link", &format!("../{dir}")]), "link");
        let linked = app.join("node_modules").join(name);
        assert!(
            linked.join("package.json").is_file(),
            "link should place {name} in node_modules"
        );
        assert_ok(&nub(&app, &home, unlink), &unlink.join(" "));
        assert!(linked.symlink_metadata().is_err(), "{name} should be gone");
        assert_eq!(
            std::fs::read_to_string(lib.join("package.json")).unwrap(),
            manifest,
            "unlink must leave the linked directory alone"
        );
    }

    let _ = std::fs::remove_dir_all(&root);
}

/// The global directory is wherever the user's data or `globalDir` is, which
/// can be inside a workspace.
#[test]
fn a_workspace_around_the_global_directory_does_not_take_in_its_installs() {
    let registry = Registry::start();
    let root = tmpdir();
    let cwd = root.join("cwd");
    std::fs::create_dir_all(&cwd).unwrap();

    let data = if cfg!(windows) {
        "home/AppData/Local"
    } else {
        "home/.local/share"
    };
    for (at, workspace, global, npmrc) in [
        ("default", "home", data, ""),
        (
            "custom",
            "monorepo",
            "monorepo/global",
            "globalDir=../monorepo/global\n",
        ),
    ] {
        let root = root.join(at);
        let home = user_home(&root, &registry);
        let user_npmrc = std::fs::read_to_string(home.join(".npmrc")).unwrap();
        std::fs::write(home.join(".npmrc"), user_npmrc + npmrc).unwrap();
        let workspace = root.join(workspace);
        std::fs::create_dir_all(&workspace).unwrap();
        let manifest = r#"{"name":"ws","private":true,"workspaces":["packages/*"],"overrides":{"dep":"1.0.0"}}"#;
        std::fs::write(workspace.join("package.json"), manifest).unwrap();

        for args in [
            &["add", "-g", "tool"][..],
            &["update", "-g"],
            &["remove", "-g", "tool"],
            &["add", "-g", "tool"],
        ] {
            assert_ok(
                &nub(&cwd, &home, args),
                &format!("{at}: {}", args.join(" ")),
            );
        }

        assert_eq!(
            std::fs::read_to_string(workspace.join("package.json")).unwrap(),
            manifest
        );
        for made in ["nub.lock", "node_modules"] {
            assert!(
                !workspace.join(made).exists(),
                "{at}: a global install must not create {made} in the workspace"
            );
        }
        let locks = lockfiles_under(&root.join(global));
        assert!(
            locks.contains("dep@1.1.0") && !locks.contains("dep@1.0.0"),
            "{at}: a global install resolves on its own, not under the workspace's overrides: {locks}"
        );
    }

    let _ = std::fs::remove_dir_all(&root);
}

/// A temp directory inside a workspace puts the scratch project there too, and
/// the workspace's own config is not the project's `dlx` was run from.
#[test]
fn a_workspace_around_the_temp_directory_does_not_configure_a_scratch_install() {
    let registry = Registry::start();
    let root = tmpdir();
    let home = user_home(&root, &registry);
    let temp = root.join("workspace/tmp");
    std::fs::create_dir_all(&temp).unwrap();
    std::fs::write(
        root.join("workspace/package.json"),
        r#"{"name":"ws","private":true,"workspaces":["packages/*"]}"#,
    )
    .unwrap();
    // A registry nothing serves, in each file a project's config can come from.
    for (file, config) in [
        (".npmrc", "registry=http://127.0.0.1:9/\n"),
        (
            ".yarnrc.yml",
            "npmRegistryServer: \"http://127.0.0.1:9/\"\n",
        ),
    ] {
        std::fs::write(root.join("workspace").join(file), config).unwrap();
    }

    for (caller, manifest) in [
        ("plain", r#"{"name":"app"}"#),
        ("yarn", r#"{"name":"app","packageManager":"yarn@4.1.0"}"#),
    ] {
        let app = root.join(caller);
        std::fs::create_dir_all(&app).unwrap();
        std::fs::write(app.join("package.json"), manifest).unwrap();
        let out = nub_command(&app, &home, &["dlx", "tool"])
            .envs(["TMPDIR", "TEMP", "TMP"].map(|name| (name, &temp)))
            .output()
            .expect("spawn nub");
        assert_ok(&out, &format!("dlx tool from the {caller} project"));
    }

    let _ = std::fs::remove_dir_all(&root);
}
