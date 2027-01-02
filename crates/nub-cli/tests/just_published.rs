//! A command that means the newest version of a package gets one that was published a
//! moment ago, although the metadata from before is still in the cache and fresh.
//! Offline by construction: the registry is in-process.

mod scratch;

use base64::Engine as _;
use serde_json::{Value, json};
use sha2::{Digest, Sha512};
use std::io::{Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::Output;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

/// A registry with one package, `tool`. Its command prints the version.
struct Registry {
    url: String,
    shared: Arc<Shared>,
    server: Option<thread::JoinHandle<()>>,
}

#[derive(Default)]
struct Shared {
    published: Mutex<Vec<&'static str>>,
    /// How often the metadata was asked for.
    asked: Mutex<usize>,
    stop: AtomicBool,
}

impl Registry {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let url = format!("http://{}/", listener.local_addr().unwrap());
        let shared = Arc::new(Shared::default());
        let server = thread::spawn({
            let (url, shared) = (url.clone(), shared.clone());
            move || {
                while !shared.stop.load(Ordering::Relaxed) {
                    match listener.accept() {
                        Ok((stream, _)) => {
                            let (url, shared) = (url.clone(), shared.clone());
                            thread::spawn(move || {
                                let _ = answer(stream, &url, &shared);
                            });
                        }
                        Err(_) => thread::sleep(Duration::from_millis(5)),
                    }
                }
            }
        });
        Self {
            url,
            shared,
            server: Some(server),
        }
    }

    fn publish(&self, version: &'static str) {
        self.shared.published.lock().unwrap().push(version);
        *self.shared.asked.lock().unwrap() = 0;
    }

    fn asked(&self) -> usize {
        *self.shared.asked.lock().unwrap()
    }

    fn stop(&mut self) {
        self.shared.stop.store(true, Ordering::Relaxed);
        if let Some(server) = self.server.take() {
            server.join().unwrap();
        }
    }
}

impl Drop for Registry {
    fn drop(&mut self) {
        self.stop();
    }
}

fn manifest(version: &str) -> Value {
    json!({ "name": "tool", "version": version, "bin": "cli.js" })
}

fn archive(version: &str) -> Vec<u8> {
    let gzip = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    let mut archive = tar::Builder::new(gzip);
    let manifest = manifest(version).to_string();
    let command = format!("#!/usr/bin/env node\nconsole.log('ran {version}')\n");
    for (name, text) in [
        ("package/package.json", manifest),
        ("package/cli.js", command),
    ] {
        let mut header = tar::Header::new_gnu();
        header.set_size(text.len() as u64);
        header.set_mode(0o755);
        archive
            .append_data(&mut header, name, text.as_bytes())
            .unwrap();
    }
    archive.into_inner().unwrap().finish().unwrap()
}

fn metadata(url: &str, published: &[&str]) -> Vec<u8> {
    let version = |version: &&str| {
        let digest = Sha512::digest(archive(version));
        let integrity = base64::engine::general_purpose::STANDARD.encode(digest);
        let mut manifest = manifest(version);
        manifest["dist"] = json!({
            "tarball": format!("{url}tool-{version}.tgz"),
            "integrity": format!("sha512-{integrity}"),
        });
        (version.to_string(), manifest)
    };
    let times = published
        .iter()
        .map(|it| (it.to_string(), json!("2020-01-01T00:00:00.000Z")));
    let document = json!({
        "name": "tool",
        "dist-tags": { "latest": published.last() },
        "versions": published.iter().map(version).collect::<serde_json::Map<_, _>>(),
        "time": times.collect::<serde_json::Map<_, _>>(),
    });
    document.to_string().into_bytes()
}

/// Reads the request to its end, then half-closes and drains: closing a socket with unread
/// bytes aborts the response the client is still reading. BSD `accept` also inherits the
/// listener's non-blocking flag, hence the explicit reset.
fn answer(mut stream: TcpStream, url: &str, shared: &Shared) -> std::io::Result<()> {
    stream.set_nonblocking(false)?;
    stream.set_read_timeout(Some(Duration::from_secs(10)))?;
    let mut buf = [0_u8; 4096];
    let mut request = Vec::new();
    while !request.windows(4).any(|w| w == b"\r\n\r\n") {
        match stream.read(&mut buf)? {
            0 => break,
            size => request.extend_from_slice(&buf[..size]),
        }
    }
    let request = String::from_utf8_lossy(&request).into_owned();
    let path = request.split_whitespace().nth(1).unwrap_or("/");
    let published = shared.published.lock().unwrap().clone();
    let etag = format!("\"{}\"", published.len());
    let archived = path
        .strip_prefix("/tool-")
        .and_then(|it| it.strip_suffix(".tgz"));
    let (status, body) = if let Some(version) = archived {
        ("200 OK", archive(version))
    } else if path == "/tool" {
        *shared.asked.lock().unwrap() += 1;
        if request.contains(&etag) {
            ("304 Not Modified", Vec::new())
        } else {
            ("200 OK", metadata(url, &published))
        }
    } else {
        ("404 Not Found", b"{}".to_vec())
    };
    let length = body.len();
    let head = format!(
        "HTTP/1.1 {status}\r\netag: {etag}\r\ncontent-length: {length}\r\nconnection: close\r\n\r\n"
    );
    stream.write_all(head.as_bytes())?;
    stream.write_all(&body)?;
    stream.shutdown(Shutdown::Write)?;
    while stream.read(&mut buf)? > 0 {}
    Ok(())
}

/// A user whose cache has the metadata from before 1.1.0 was published.
struct User {
    registry: Registry,
    home: PathBuf,
    /// A project with `tool` 1.0.0, in the range `^1.0.0`.
    project: PathBuf,
    /// One without a dependency.
    empty: PathBuf,
}

impl User {
    fn new() -> Self {
        Self::with("")
    }

    /// A user with these lines in the `.npmrc`.
    fn with(settings: &str) -> Self {
        let registry = Registry::start();
        registry.publish("1.0.0");
        let root = scratch::dir().join(registry.url.replace(['/', ':'], "-"));
        let [home, project, empty] = ["home", "project", "empty"].map(|it| root.join(it));
        for dir in [&home, &project, &empty] {
            std::fs::create_dir_all(dir).unwrap();
        }
        let npmrc = format!("registry={}\nfetch-retries=0\n{settings}", registry.url);
        std::fs::write(home.join(".npmrc"), npmrc).unwrap();
        for dir in [&project, &empty] {
            std::fs::write(dir.join("package.json"), r#"{"name":"app"}"#).unwrap();
        }
        let user = Self {
            registry,
            home,
            project,
            empty,
        };
        user.run(&user.project, &["add", "tool@^1.0.0"]);
        user.run(&user.empty, &["dlx", "tool"]);
        assert_eq!(installed(&user.project), "1.0.0");
        user.registry.publish("1.1.0");
        user
    }

    fn output(&self, dir: &Path, args: &[&str]) -> Output {
        scratch::nub()
            .args(args)
            .current_dir(dir)
            .envs(scratch::home_env(&self.home))
            .env("CI", "false")
            .output()
            .expect("spawn nub")
    }

    fn run(&self, dir: &Path, args: &[&str]) {
        let out = self.output(dir, args);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "{}:\n{stderr}", args.join(" "));
    }
}

fn installed(dir: &Path) -> String {
    let text = std::fs::read_to_string(dir.join("node_modules/tool/package.json")).unwrap();
    let manifest: Value = serde_json::from_str(&text).unwrap();
    manifest["version"].as_str().unwrap().to_string()
}

#[test]
fn a_command_that_means_the_newest_version_asks_the_registry() {
    let mut got = Vec::new();
    // Without these two checks, Nub reads the short form of the metadata.
    for settings in ["", "minimumReleaseAge=0\ntrustPolicy=off\n"] {
        for (args, adds) in [
            (&["add", "tool@latest"][..], true),
            (&["add", "tool@^1.0.0"], true),
            (&["update"], false),
            (&["update", "--latest"], false),
        ] {
            let user = User::with(settings);
            let dir = if adds { &user.empty } else { &user.project };
            user.run(dir, args);
            let what = format!("{} with {settings:?}", args.join(" "));
            got.push((what, installed(dir)));
        }
    }

    // `old` needs the same metadata first, and is content with the cached one.
    for (spec, old) in [
        ("latest", "npm:tool@1.0.0"),
        ("work:tool@latest", "work:tool@1.0.0"),
    ] {
        let user = User::new();
        let registries = format!("namedRegistries:\n  work: {}\n", user.registry.url);
        std::fs::write(user.empty.join("pnpm-workspace.yaml"), registries).unwrap();
        let manifest = json!({
            "packageManager": "pnpm@11.5.0", "dependencies": { "old": old, "tool": spec },
        });
        std::fs::write(user.empty.join("package.json"), manifest.to_string()).unwrap();
        user.run(&user.empty, &["install"]);
        got.push((format!("install of {spec}"), installed(&user.empty)));
    }

    // These print the version.
    let user = User::new();
    user.run(&user.empty, &["add", "-g", "tool"]);
    for (user, args) in [
        (User::new(), &["dlx", "tool"][..]),
        (User::new(), &["view", "tool", "version"]),
        (User::new(), &["outdated"]),
        (user, &["ls", "-g", "--json"]),
    ] {
        // `dlx` would run the installed one.
        let dir = match args[0] {
            "dlx" => &user.empty,
            _ => &user.project,
        };
        let stdout = String::from_utf8(user.output(dir, args).stdout).unwrap();
        let version = ["1.1.0", "1.0.0"]
            .into_iter()
            .find(|it| stdout.contains(it));
        got.push((args.join(" "), version.unwrap_or(&stdout).to_string()));
    }

    got.retain(|(_, version)| version != "1.1.0");
    assert!(got.is_empty(), "not the newest version: {got:#?}");
}

#[test]
fn the_cache_answers_for_an_exact_version_and_where_the_registry_does_not() {
    let user = User::new();
    user.run(&user.empty, &["add", "tool@1.0.0"]);
    assert_eq!(
        (installed(&user.empty).as_str(), user.registry.asked()),
        ("1.0.0", 0)
    );

    let user = User::new();
    user.run(&user.empty, &["add", "--prefer-offline", "tool"]);
    assert_eq!(
        (installed(&user.empty).as_str(), user.registry.asked()),
        ("1.0.0", 0)
    );

    let mut user = User::new();
    user.registry.stop();
    user.run(&user.empty, &["add", "tool"]);
    assert_eq!(installed(&user.empty), "1.0.0", "with no registry to ask");
}
