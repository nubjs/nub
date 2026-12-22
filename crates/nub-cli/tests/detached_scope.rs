//! `nub dlx` installs its tool into a scratch project of its own, so nothing the
//! caller's project says about its own files shapes that install. Offline by
//! construction: the registry is in-process.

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
use std::time::Duration;

fn nub_binary() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_nub"))
}

// Inline `npm pack` output, so the fixture needs no test-only tar dependency.
// `tool` has a `tool` bin and depends on `dep@^1.0.0`; `dep` has 1.0.0 and 1.1.0.
const TOOL_TGZ: &str = "H4sIACF2J2sAA+2XUU7bMBjHC489hcleQELJ5ziOC4iHgkBUQhPdpEnwMMlLPkGgtUOSVkWot+AqSDvMbrBLzF1XoQWxFpEWrfXvxXIcx46dn//KmRycoIwx81IZ3chLrFUPAAjOyag0lEsAnwKhnFEaCgYBJUB9TqFGBnOYyzN6eSEzM5W3Pqf8cv8JDEi3SLq4T8WOEEHD58INmdmNBqWizgU5bR00Px2etL4cuQNZFJkb6a4r07SDbprpPiqpItxvtlvN+ONdEPpXx8VFux7skM+m0+n5vzqtrdeKH99/Xh09PtTfex1WlT/We/McY5r/o8rf/kPoG//5PCc1YcX9n+z/WTkH3Otcq2rGMOsRBsFrzn8O3J7/C+GF8z8QPjBmz/+lZ+J/9dY/Mc1/ymjJf0aB1sibnZyFFff/3lGyi86uU2jdcbadPmZ5opW5QF1wwVz5lpja/bh914k6iflGnOG2E2OKKkYVJZiPbjB10/513G04fO8Xs8zE8/wf73CVY7w+/1kYCpv/i+Cl/79GA1hg83/pmfhfvfVPTPMfwnL+U+H7Nv8XwYcNr5dnngl5D1WfKB1jPdIq10bVjr7czPC2l2S4+Tvet7b2rKgWi8WyHPwCaIC70AAaAAA=";
const DEP_1_0_0_TGZ: &str = "H4sIACF2J2sAA+2W3U7CMBSA0UueotkNN2acdu3KNFygwUBCDGhioncNawR1PxmDzBjfwlcx8WF8A1/CYpjEoaJhQIR+N02bdD3r9p1z2iJpSOHKqByK7o24koX8AQDOGBqPiuwIQDAgzCyMbW4BxQgwYRgKKFlCLDMMB7GIVCiLPif7cv8EC5AX9z1ZxdzhnFYI46ZNLbCwQ1mRcdRqHtZOjxrN87qZiDiOzG7gmSIMb6UZRsFI+sLvymqt06y5J3fUJr3j+LJTpA46U5taFz9t2tktxC/Pr73602Nx3fewrUysLy/zjHn+jyef/QebKP/ZMoNK2XL/0+/f/qgDfd+ViXk9yO8MdR82pX/J/5QQrvP/Kvgu/3NKK1zn/40n9T9/66fM8181G9n+T/2GBbSwk79hy/33AneorJRJGETxAFVRCZtgQulg3YFpVsJs/Z+sqFwQ+PmcMbf+A8/4z4DZuv6vAuJ8Vf+JY2OL6PK/+aT+52/9lLn13yYZ/y0MVNf/VXBv+MKTxr7hytDYM0YyGvQDX83f2wC14on+eJr2h8bDuiPWaDQaTR68AYJcN0IAGgAA";
const DEP_1_1_0_TGZ: &str = "H4sIACF2J2sAA+2X3UrDMBSAq5d7itAbb6RL0qTplF1MmWwwZFMQ9C6swVXtD203KuJb+CqCD+Mb+BJmsjrsmHOs63DLdxMSSHOa9jsn6fK0JbgjomrI+/f8VmjFAyFklIJxK8m3EGIEAaImQhYzIUEAIkwR1EC6hlhmGMYJj2Qoqz4n/3L/BBMCL3E9UUesxhixMWWGRbFtY2zZFcpAp33SuDhtta+aRsqTJDL6gWfwMHwQRhgFI+Fzvy/qjV674Zw/EgsPzpKbXoXUwKWc1Ln+bdLevpa8v30Mmq8vlU3vw64ysb66zjUW+T/u/PQfWlj6T9cZVMaO+599/+53HXB9R6TGXVzcGnI/LEKWyf8EY6byfxnMyf81ExFmqfy/9WT+F2/9lEX+QxPlz3/yN9TAyk7+hR333wucobRSpGEQJTGogwNkIAMeHG86MEUpzNb/yYjMBYFfzBrL138Kqbr/lcK8+x+ybYpU/d96Mv+Lt37Kwvpv4Zz/JoJE1f8yeNJ97gn9SHdEqB/qIxHFbuDL/tcxQI543B13s/Oh/rzpiBUKhUJRBJ+I2bDJABoAAA==";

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
                        "dist": { "tarball": format!("{url}{file}"), "integrity": integrity },
                    }),
                );
                times.insert(version.to_string(), "2020-01-01T00:00:00.000Z".into());
                responses.insert(format!("/{file}"), tarball);
            }
            let latest = versions.last().unwrap().0;
            let body = serde_json::json!({
                "name": name,
                "dist-tags": { "latest": latest },
                "versions": entries,
                "time": times,
            });
            responses.insert(format!("/{name}"), serde_json::to_vec(&body).unwrap());
        };
        packument(
            "tool",
            &[("1.0.0", TOOL_TGZ, serde_json::json!({ "dep": "^1.0.0" }))],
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
    let dir = std::env::temp_dir().join(format!(
        "nub-detached-scope-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// Every root nub writes under (data, bins, profiles, user config) points into
/// `home`, so nothing reaches the real user environment.
fn nub(project: &Path, home: &Path, args: &[&str]) -> Output {
    Command::new(nub_binary())
        .args(args)
        .current_dir(project)
        .env_remove("CI")
        .env_remove("NODE_COMPAT")
        .env_remove("NUB_HOME")
        .env_remove("npm_config_registry")
        .env_remove("NPM_CONFIG_REGISTRY")
        .env("HOME", home)
        .env("USERPROFILE", home)
        .env("LOCALAPPDATA", home.join("local"))
        .env("APPDATA", home.join("roaming"))
        .env("SHELL", "/bin/sh")
        .env("XDG_CONFIG_HOME", home.join("config"))
        .env("XDG_DATA_HOME", home.join("data"))
        .env("XDG_CACHE_HOME", home.join("cache"))
        .env("XDG_STATE_HOME", home.join("state"))
        .env("XDG_BIN_HOME", home.join("bin"))
        .env("NUB_SELF_SHIM", "0")
        .output()
        .expect("spawn nub")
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

fn assert_ok(out: &Output, what: &str) {
    assert!(
        out.status.success(),
        "{what} failed:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn dlx_runs_no_project_pnpmfile() {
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
    assert!(
        !install.status.success() && stderr.contains("project hook ran"),
        "the project's own install should run the hook: {stderr}"
    );
    assert_ok(&nub(&hooked, &home, &["dlx", "tool"]), "dlx tool");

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
