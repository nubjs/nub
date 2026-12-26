//! What an install links from a lockfile that leaves something out, and what
//! later commands make of that tree. The registry is in-process.

mod scratch;

use aube_lockfile::LockfileKind;
use base64::Engine as _;
use serde_json::{Map, Value, json};
use sha1::Sha1;
use sha2::{Digest, Sha512};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io::{Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

/// `name@version` specs throughout, and every range is that exact version.
#[derive(Clone, Copy, Default)]
struct Package {
    spec: &'static str,
    dependencies: &'static [&'static str],
    peers: &'static [&'static str],
    /// Peers named in `peerDependenciesMeta` alone.
    meta_peers: &'static [&'static str],
    optional: &'static [&'static str],
    /// The `os` list its manifest declares.
    os: &'static [&'static str],
    /// The `cpu` list its manifest declares.
    cpu: &'static [&'static str],
    /// The commands it provides, each of them its `index.js`.
    bin: &'static [&'static str],
    /// The `engines.node` its manifest declares.
    engine: &'static str,
    source: &'static str,
    /// Has a `postinstall` that writes a `built` file.
    builds: bool,
    /// More manifest fields, as a JSON object.
    manifest: &'static str,
    /// More files in the tarball, by path under `package/`. A file whose
    /// text starts with `#!` is executable.
    files: &'static [(&'static str, &'static str)],
    /// Packages the tarball ships in its `node_modules`, as `path@version`
    /// below it (`inner@1.0.0`, `inner/node_modules/deep@2.0.0`). Those at
    /// the top are its `bundleDependencies` unless `manifest` names them;
    /// each depends on those directly below it and exports what the first of
    /// them exports, or its name.
    bundled: &'static [&'static str],
    /// The program its `postinstall` runs, when that is another one.
    postinstall: &'static str,
    /// Has a command of its own name.
    runs: bool,
    /// The range of its versions that the registry has an advisory for.
    vulnerable: &'static str,
    /// Has the `deprecated` message in the registry.
    deprecated: bool,
    /// When it was published, if that isn't at the start of 2020.
    published: &'static str,
    /// The dist-tag that names it. `latest` names the last version otherwise.
    tag: &'static str,
    /// What the registry has on who published it: `publisher`, `provenance` and
    /// `approver`.
    evidence: &'static [&'static str],
    /// Its `package.json` starts with a byte order mark.
    marked: bool,
    /// The registry has its archive at another address than the usual one.
    moved: bool,
}

impl Package {
    /// Where its archive is, below the registry.
    fn archive(&self) -> String {
        let (name, version) = split(self.spec);
        match self.moved {
            true => format!("download/{name}/{version}"),
            false => archive_path(name, version),
        }
    }
}

/// `text` as Windows PowerShell and some Windows editors write it.
fn marked(text: &str) -> String {
    format!("\u{feff}{text}")
}

/// A publish time that no limit is short enough for.
const JUST_NOW: &str = "2999-01-01T00:00:00.000Z";

/// For a version that the registry has no publish time of.
const UNDATED: &str = "undated";

/// npm's lockfile, under each name npm gives it.
const NPM_LOCKFILES: [&str; 2] = ["package-lock.json", "npm-shrinkwrap.json"];

fn split(spec: &str) -> (&str, &str) {
    let at = spec.find("@npm:").or_else(|| spec.rfind('@')).unwrap();
    (&spec[..at], &spec[at + 1..])
}

/// An address as Yarn 2 and later escape one in their lockfile.
fn escaped(url: &str) -> String {
    url.replace(':', "%3A").replace('/', "%2F")
}

fn ranges(specs: &[&str]) -> Map<String, Value> {
    specs
        .iter()
        .map(|spec| (split(spec).0.to_string(), split(spec).1.into()))
        .collect()
}

fn optional(names: &[&str]) -> Map<String, Value> {
    names
        .iter()
        .map(|name| (name.to_string(), json!({ "optional": true })))
        .collect()
}

struct Registry {
    root: PathBuf,
    url: String,
    packages: Vec<Package>,
    integrity: HashMap<&'static str, String>,
    /// The path of every request.
    asked: Arc<Mutex<Vec<String>>>,
    stop: Arc<AtomicBool>,
    server: Option<thread::JoinHandle<()>>,
}

impl Registry {
    fn start(packages: &[Package]) -> Self {
        let root = tmpdir();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let url = format!("http://{}/", listener.local_addr().unwrap());

        let mut responses = HashMap::new();
        let mut integrities = HashMap::new();
        let mut packuments: BTreeMap<&str, Map<String, Value>> = BTreeMap::new();
        let mut times: BTreeMap<&str, Map<String, Value>> = BTreeMap::new();
        for pkg in packages {
            let (name, version) = split(pkg.spec);
            let src = root.join("src").join(pkg.spec).join("package");
            std::fs::create_dir_all(&src).unwrap();
            let mut manifest = json!({
                "name": name,
                "version": version,
                "dependencies": ranges(pkg.dependencies),
                "peerDependencies": ranges(pkg.peers),
                "peerDependenciesMeta": optional(pkg.meta_peers),
                "optionalDependencies": ranges(pkg.optional),
            });
            if pkg.runs {
                manifest["bin"] = "index.js".into();
            }
            if !pkg.os.is_empty() {
                manifest["os"] = json!(pkg.os);
            }
            if !pkg.cpu.is_empty() {
                manifest["cpu"] = json!(pkg.cpu);
            }
            if !pkg.bin.is_empty() {
                manifest["bin"] = pkg.bin.iter().map(|name| (*name, "index.js")).collect();
            }
            if !pkg.engine.is_empty() {
                manifest["engines"] = json!({ "node": pkg.engine });
            }
            if pkg.builds {
                manifest["scripts"] = json!({
                    "postinstall": "node -e \"require('fs').writeFileSync('built','')\"",
                });
            }
            if !pkg.postinstall.is_empty() {
                manifest["scripts"] = json!({ "postinstall": "node build.js" });
                std::fs::write(src.join("build.js"), pkg.postinstall).unwrap();
            }
            if !pkg.manifest.is_empty() {
                let extra: Map<String, Value> = serde_json::from_str(pkg.manifest).unwrap();
                manifest.as_object_mut().unwrap().extend(extra);
            }
            for spec in pkg.bundled {
                let (path, version) = split(spec);
                let nested = format!("{path}/node_modules/");
                let below: Map<String, Value> = pkg
                    .bundled
                    .iter()
                    .filter_map(|spec| {
                        let (at, version) = split(spec);
                        let name = at.strip_prefix(&nested)?;
                        (!name.contains('/')).then(|| (name.to_string(), version.into()))
                    })
                    .collect();
                let name = path.rsplit('/').next().unwrap();
                let dir = src.join("node_modules").join(path);
                std::fs::create_dir_all(&dir).unwrap();
                let exports = match below.keys().next() {
                    Some(dep) => format!("module.exports = require('{dep}');"),
                    None => format!("module.exports = '{name}';"),
                };
                let bundled = json!({ "name": name, "version": version, "dependencies": below });
                std::fs::write(dir.join("package.json"), bundled.to_string()).unwrap();
                std::fs::write(dir.join("index.js"), exports).unwrap();
            }
            let bundle_dependencies: Vec<&str> = pkg
                .bundled
                .iter()
                .map(|spec| split(spec).0)
                .filter(|path| !path.contains('/'))
                .collect();
            if !bundle_dependencies.is_empty() && manifest.get("bundleDependencies").is_none() {
                manifest["bundleDependencies"] = bundle_dependencies.into();
            }
            let text = manifest.to_string();
            let text = if pkg.marked { marked(&text) } else { text };
            std::fs::write(src.join("package.json"), text).unwrap();
            std::fs::write(src.join("index.js"), pkg.source).unwrap();
            for (path, text) in pkg.files {
                let file = src.join(path);
                std::fs::create_dir_all(file.parent().unwrap()).unwrap();
                std::fs::write(&file, text).unwrap();
                #[cfg(unix)]
                if text.starts_with("#!") {
                    use std::os::unix::fs::PermissionsExt;
                    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o755))
                        .unwrap();
                }
            }
            let tarball = pack(&src);
            std::fs::write(src.with_file_name("package.tgz"), &tarball).unwrap();
            let integrity = format!(
                "sha512-{}",
                base64::engine::general_purpose::STANDARD.encode(Sha512::digest(&tarball))
            );
            let path = pkg.archive();
            manifest["hasInstallScript"] = (pkg.builds || !pkg.postinstall.is_empty()).into();
            manifest["dist"] = json!({ "tarball": format!("{url}{path}"), "integrity": integrity });
            if pkg.deprecated {
                manifest["deprecated"] = "Gone".into();
            }
            for kind in pkg.evidence {
                match *kind {
                    "publisher" => {
                        manifest["_npmUser"]["trustedPublisher"] = json!({ "id": "github" });
                    }
                    "approver" => manifest["_npmUser"]["approver"] = json!({ "name": "someone" }),
                    "provenance" => {
                        let predicate =
                            json!({ "predicateType": "https://slsa.dev/provenance/v1" });
                        manifest["dist"]["attestations"] = json!({ "provenance": predicate });
                    }
                    other => panic!("no evidence called {other}"),
                }
            }
            integrities.insert(pkg.spec, integrity);
            responses.insert(
                format!("/{name}/{version}"),
                serde_json::to_vec(&manifest).unwrap(),
            );
            let versions = packuments.entry(name).or_default();
            versions.insert(version.to_string(), manifest);
            let published = match pkg.published {
                "" => "2020-01-01T00:00:00.000Z",
                published => published,
            };
            let times = times.entry(name).or_default();
            if published != UNDATED {
                times.insert(version.to_string(), published.into());
            }
            responses.insert(format!("/{path}"), tarball);
        }
        let advisories: Map<String, Value> = packages
            .iter()
            .enumerate()
            .filter(|(_, pkg)| !pkg.vulnerable.is_empty())
            .map(|(id, pkg)| {
                let advisory = json!({ "id": id, "url": "https://example.com/1", "title": "Flaw",
                    "severity": "high", "vulnerable_versions": pkg.vulnerable });
                (split(pkg.spec).0.to_string(), json!([advisory]))
            })
            .collect();
        responses.insert(
            ADVISORIES.to_string(),
            serde_json::to_vec(&advisories).unwrap(),
        );
        for (name, versions) in packuments {
            let latest = versions.keys().next_back().unwrap().clone();
            let mut tags = json!({ "latest": latest });
            for pkg in packages.iter().filter(|pkg| !pkg.tag.is_empty()) {
                let (tagged, version) = split(pkg.spec);
                if tagged == name {
                    tags[pkg.tag] = version.into();
                }
            }
            let packument = json!({
                "name": name,
                "dist-tags": tags,
                "versions": versions,
                "time": times[name],
            });
            responses.insert(format!("/{name}"), serde_json::to_vec(&packument).unwrap());
        }

        let stop = Arc::new(AtomicBool::new(false));
        let server_stop = stop.clone();
        let responses = Arc::new(responses);
        let asked = Arc::new(Mutex::new(Vec::new()));
        let server_asked = asked.clone();
        let server = thread::spawn(move || {
            while !server_stop.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let (responses, asked) = (responses.clone(), server_asked.clone());
                        thread::spawn(move || {
                            let _ = serve_one(stream, &responses, &asked);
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
            root,
            url,
            packages: packages.to_vec(),
            integrity: integrities,
            asked,
            stop,
            server: Some(server),
        }
    }

    /// A lockfile of every package whose spec is in `specs`, as its package
    /// manager writes it, for a project with the `direct` dependencies.
    fn lockfile(&self, kind: LockfileKind, direct: &[&str], specs: &[&str]) -> String {
        let locked = self.packages.iter().filter(|p| specs.contains(&p.spec));
        let tarball = |pkg: &Package| format!("{}{}", self.url, pkg.archive());
        let section = |title: &str, specs: &[&str], range: &dyn Fn(&str) -> String| {
            let lines: String = specs
                .iter()
                .map(|spec| format!("    {}{}\n", split(spec).0, range(split(spec).1)))
                .collect();
            match specs {
                [] => String::new(),
                _ => format!("  {title}:\n{lines}"),
            }
        };
        match kind {
            LockfileKind::Yarn => {
                let blocks: String = locked
                    .map(|pkg| {
                        let (spec, version) = (pkg.spec, split(pkg.spec).1);
                        format!(
                            "\n{spec}:\n  version \"{version}\"\n  resolved \"{}\"\n  integrity {}\n{}{}",
                            tarball(pkg),
                            self.integrity[spec],
                            section("dependencies", pkg.dependencies, &|v| format!(" \"{v}\"")),
                            section("optionalDependencies", pkg.optional, &|v| {
                                format!(" \"{v}\"")
                            }),
                        )
                    })
                    .collect();
                format!("# yarn lockfile v1\n\n{blocks}")
            }
            LockfileKind::YarnBerry => {
                let npm = |v: &str| format!(": \"npm:{v}\"");
                let blocks: String = locked
                    .map(|pkg| {
                        let (name, version) = split(pkg.spec);
                        let optional = |section: &str, names: Vec<&str>| {
                            let lines: String = names
                                .iter()
                                .map(|name| format!("    {name}:\n      optional: true\n"))
                                .collect();
                            match names.is_empty() {
                                true => String::new(),
                                false => format!("  {section}:\n{lines}"),
                            }
                        };
                        format!(
                            "\n\"{name}@npm:{version}\":\n  version: {version}\n  resolution: \"{name}@npm:{version}{}\"\n{}{}{}{}{}  languageName: node\n  linkType: hard\n",
                            match pkg.moved {
                                true => format!("::__archiveUrl={}", escaped(&tarball(pkg))),
                                false => String::new(),
                            },
                            section("dependencies", &[pkg.dependencies, pkg.optional].concat(), &npm),
                            section("peerDependencies", pkg.peers, &|v| format!(": \"{v}\"")),
                            optional(
                                "dependenciesMeta",
                                pkg.optional.iter().map(|spec| split(spec).0).collect(),
                            ),
                            optional("peerDependenciesMeta", pkg.meta_peers.to_vec()),
                            match pkg.os {
                                [] => String::new(),
                                _ => format!("  conditions: os={}\n", pkg.os.join(" | os=")),
                            },
                        )
                    })
                    .collect();
                format!(
                    "__metadata:\n  version: 8\n  cacheKey: 10c0\n{blocks}\n\"app@workspace:.\":\n  version: 0.0.0-use.local\n  resolution: \"app@workspace:.\"\n{}  languageName: unknown\n  linkType: soft\n",
                    section("dependencies", direct, &npm),
                )
            }
            LockfileKind::Npm => {
                let mut packages = Map::new();
                packages.insert(
                    String::new(),
                    json!({ "name": "app", "version": "1.0.0", "dependencies": ranges(direct) }),
                );
                for pkg in locked {
                    let (name, version) = split(pkg.spec);
                    packages.insert(
                        format!("node_modules/{name}"),
                        json!({
                            "version": version,
                            "resolved": tarball(pkg),
                            "integrity": self.integrity[pkg.spec],
                            "dependencies": ranges(pkg.dependencies),
                            "peerDependencies": ranges(pkg.peers),
                            "peerDependenciesMeta": optional(pkg.meta_peers),
                        }),
                    );
                }
                json!({ "name": "app", "version": "1.0.0", "lockfileVersion": 3, "packages": packages })
                    .to_string()
            }
            // As pnpm writes it: a peer none of a package's ancestors provide
            // gets no edge.
            LockfileKind::Pnpm => {
                let locked: Vec<&Package> = locked.collect();
                let importer: String = direct
                    .iter()
                    .map(|spec| {
                        let (name, version) = split(spec);
                        format!("      {name}:\n        specifier: {version}\n        version: {version}\n")
                    })
                    .collect();
                let packages: String = locked
                    .iter()
                    .map(|pkg| {
                        let peers: String = pkg
                            .peers
                            .iter()
                            .map(|spec| format!("      {}: '{}'\n", split(spec).0, split(spec).1))
                            .chain(
                                pkg.meta_peers
                                    .iter()
                                    .map(|name| format!("      {name}: '*'\n")),
                            )
                            .collect();
                        let meta: String = pkg
                            .meta_peers
                            .iter()
                            .map(|name| format!("      {name}:\n        optional: true\n"))
                            .collect();
                        format!(
                            "\n  {}:\n    resolution: {{integrity: {}}}\n{}{}",
                            pkg.spec,
                            self.integrity[pkg.spec],
                            match peers.as_str() {
                                "" => String::new(),
                                _ => format!("    peerDependencies:\n{peers}"),
                            },
                            match meta.as_str() {
                                "" => String::new(),
                                _ => format!("    peerDependenciesMeta:\n{meta}"),
                            },
                        )
                    })
                    .collect();
                let snapshots: String = locked
                    .iter()
                    .map(|pkg| match pkg.dependencies {
                        [] => format!("\n  {}: {{}}\n", pkg.spec),
                        deps => {
                            let edges: String = deps
                                .iter()
                                .map(|spec| format!("      {}: {}\n", split(spec).0, split(spec).1))
                                .collect();
                            format!("\n  {}:\n    dependencies:\n{edges}", pkg.spec)
                        }
                    })
                    .collect();
                format!(
                    "lockfileVersion: '9.0'\n\nsettings:\n  autoInstallPeers: true\n  excludeLinksFromLockfile: false\n\nimporters:\n\n  .:\n    dependencies:\n{importer}\npackages:\n{packages}\nsnapshots:\n{snapshots}"
                )
            }
            LockfileKind::Aube | LockfileKind::NpmShrinkwrap | LockfileKind::Bun => {
                unreachable!("no test locks a project with it")
            }
        }
    }

    fn project(&self) -> Project {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let seq = SEQ.fetch_add(1, Ordering::Relaxed);
        let project = Project {
            dir: self.root.join(format!("project-{seq}")),
            home: self.root.join("home"),
        };
        std::fs::create_dir_all(&project.dir).unwrap();
        project.write(
            ".npmrc",
            &format!("registry={}\nfetch-retries=0\n", self.url),
        );
        project
    }

    /// A workspace of `manager`'s that lists `packages/*`, and the project in its
    /// `tools/x`, which it doesn't list. They want different versions of `leaf`.
    fn workspace_around_x(&self, manager: &str) -> (Project, Project) {
        let root = self.project();
        let mut manifest = json!({
            "name": "root",
            "private": true,
            "packageManager": match manager {
                "nub" => concat!("nub@", env!("CARGO_PKG_VERSION")),
                manager => manager,
            },
            "dependencies": { "leaf": "1.0.0" },
        });
        if manager.starts_with("pnpm") {
            root.write("pnpm-workspace.yaml", "packages: [packages/*]\n");
        } else {
            manifest["workspaces"] = json!(["packages/*"]);
        }
        root.write("package.json", &manifest.to_string());
        let [listed, x] = ["packages/a", "tools/x"].map(|dir| Project {
            dir: root.dir.join(dir),
            home: root.home.clone(),
        });
        for project in [&listed, &x] {
            std::fs::create_dir_all(&project.dir).unwrap();
        }
        listed.write("package.json", r#"{"name": "a", "version": "1.0.0"}"#);
        x.write(
            "package.json",
            r#"{"name": "x", "version": "1.0.0", "dependencies": {"leaf": "2.0.0"}}"#,
        );
        (root, x)
    }

    /// A Yarn 1 project with this `package.json`, locking `specs`.
    fn yarn_project(&self, manifest: Value, specs: &[&str]) -> Project {
        let project = self.project();
        project.write("package.json", &manifest.to_string());
        project.write("yarn.lock", &self.lockfile(LockfileKind::Yarn, &[], specs));
        project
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

/// Half-closes and drains, since closing a socket with unread bytes aborts the
/// response; BSD `accept` inherits the listener's non-blocking flag.
fn serve_one(
    mut stream: TcpStream,
    responses: &HashMap<String, Vec<u8>>,
    asked: &Mutex<Vec<String>>,
) -> std::io::Result<()> {
    stream.set_nonblocking(false)?;
    stream.set_read_timeout(Some(Duration::from_secs(10)))?;
    stream.set_write_timeout(Some(Duration::from_secs(10)))?;
    let mut buf = [0_u8; 4096];
    let mut request = Vec::new();
    let mut posted = None;
    while posted.is_none() {
        match stream.read(&mut buf)? {
            0 => break,
            size => request.extend_from_slice(&buf[..size]),
        }
        posted = posted_body(&request);
    }
    let headers = String::from_utf8_lossy(&request);
    // A scoped packument is asked for as `/@scope%2fname`.
    let path = headers
        .split_whitespace()
        .nth(1)
        .unwrap_or("/")
        .replace("%2f", "/")
        .replace("%2F", "/");
    asked.lock().unwrap().push(path.clone());
    let (status, body) = match responses.get(&path) {
        Some(all) if path == ADVISORIES => ("200 OK", advisories_for(all, posted.unwrap_or(&[]))),
        Some(body) => ("200 OK", body.clone()),
        None => ("404 Not Found", b"not found".to_vec()),
    };
    let headers = format!(
        "HTTP/1.1 {status}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
        body.len()
    );
    stream.write_all(headers.as_bytes())?;
    stream.write_all(&body)?;
    stream.flush()?;
    stream.shutdown(Shutdown::Write)?;
    while stream.read(&mut buf)? > 0 {}
    Ok(())
}

/// An error as one line, whatever width it was wrapped to.
fn one_line(error: &str) -> String {
    let words: Vec<_> = error.split_whitespace().filter(|it| *it != "│").collect();
    words.join(" ")
}

/// The archive of a package from the files in `dir`, with the same checksum on each run. Tests
/// look for names in a lockfile, and a random checksum contains a short one now and then.
fn pack(dir: &Path) -> Vec<u8> {
    fn add(archive: &mut tar::Builder<impl Write>, path: &Path, name: &str) {
        if !path.is_dir() {
            return archive.append_path_with_name(path, name).unwrap();
        }
        let entries = std::fs::read_dir(path).unwrap();
        let names: BTreeSet<_> = entries.map(|it| it.unwrap().file_name()).collect();
        for entry in names {
            let name = format!("{name}/{}", entry.to_str().unwrap());
            add(archive, &path.join(&entry), &name);
        }
    }
    let gzip = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    let mut archive = tar::Builder::new(gzip);
    archive.mode(tar::HeaderMode::Deterministic);
    add(&mut archive, dir, "package");
    archive.into_inner().unwrap().finish().unwrap()
}

/// Where a registry has the archive of a version. A scope is no part of the file's name.
fn archive_path(name: &str, version: &str) -> String {
    let file = name.rsplit('/').next().unwrap();
    format!("{name}/-/{file}-{version}.tgz")
}

const ADVISORIES: &str = "/-/npm/v1/security/advisories/bulk";

/// The body of an HTTP `request`, once all of it is there.
fn posted_body(request: &[u8]) -> Option<&[u8]> {
    let end = request.windows(4).position(|w| w == b"\r\n\r\n")?;
    let headers = String::from_utf8_lossy(&request[..end]).to_ascii_lowercase();
    let length = headers
        .lines()
        .find_map(|line| line.strip_prefix("content-length:"))
        .map_or(0, |length| length.trim().parse().unwrap());
    request.get(end + 4..end + 4 + length)
}

/// The advisories in `all` for the packages and versions in `asked`.
fn advisories_for(all: &[u8], asked: &[u8]) -> Vec<u8> {
    let mut all: Map<String, Value> = serde_json::from_slice(all).unwrap();
    let asked: HashMap<String, Vec<String>> = serde_json::from_slice(asked).unwrap();
    all.retain(|name, advisories| {
        let range = advisories[0]["vulnerable_versions"].as_str().unwrap();
        let range = aube_semver::parse_range(range).unwrap();
        let versions = asked.get(name).into_iter().flatten();
        versions
            .map(|version| node_semver::Version::parse(version).unwrap())
            .any(|version| range.satisfies_node(&version))
    });
    serde_json::to_vec(&all).unwrap()
}

fn tmpdir() -> PathBuf {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = scratch::dir().join(format!("linking-{seq}"));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

struct Project {
    dir: PathBuf,
    home: PathBuf,
}

impl Project {
    fn write(&self, file: &str, text: &str) {
        let path = self.dir.join(file);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    /// Has the next install write `lockfile`. npm writes a shrinkwrap only
    /// where there is one, so that starts as one with nothing locked.
    fn name_npm_lockfile(&self, lockfile: &str) {
        if lockfile == "npm-shrinkwrap.json" {
            let empty = json!({ "lockfileVersion": 3, "requires": true, "packages": { "": {} } });
            self.write(lockfile, &empty.to_string());
        }
    }

    fn nub(&self, args: &[&str]) -> String {
        let out = self.run(args);
        assert!(
            out.status.success(),
            "nub {args:?} failed:\n{}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).into_owned()
    }

    /// The stderr of a `nub` command that must fail.
    fn nub_fails(&self, args: &[&str]) -> String {
        let out = self.run(args);
        let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
        assert!(!out.status.success(), "nub {args:?} must fail:\n{stderr}");
        stderr
    }

    fn run(&self, args: &[&str]) -> std::process::Output {
        self.command(args)
            // Turns the global virtual store off, so `node_modules` holds its
            // own copies and outlives the store.
            .env("CI", "true")
            .output()
            .expect("spawn nub")
    }

    /// The stderr of a command that may change the lockfile, as outside CI.
    fn nub_outside_ci(&self, args: &[&str]) -> String {
        let out = self.command(args).env("CI", "false").output();
        let out = out.expect("spawn nub");
        let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
        assert!(out.status.success(), "nub {args:?} failed:\n{stderr}");
        stderr
    }

    /// [`Self::nub`] with the global virtual store on.
    fn nub_shared_store(&self, args: &[&str]) {
        let out = self
            .command(args)
            .env("CI", "false")
            .output()
            .expect("spawn nub");
        assert!(
            out.status.success(),
            "nub {args:?} failed:\n{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut command = scratch::nub();
        command
            .args(args)
            .current_dir(&self.dir)
            .envs(scratch::home_env(&self.home))
            .env("NUB_SELF_SHIM", "0");
        command
    }

    fn load(&self, name: &str) -> String {
        let out = scratch::command("node")
            .args(["-p", &format!("require({name:?})")])
            .current_dir(&self.dir)
            .output()
            .expect("spawn node");
        format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout).trim(),
            String::from_utf8_lossy(&out.stderr)
        )
    }

    /// The names in `.bin`, one for each command's three files on Windows.
    fn commands(&self) -> Vec<String> {
        let names: BTreeSet<String> = std::fs::read_dir(self.dir.join("node_modules/.bin"))
            .into_iter()
            .flatten()
            .flatten()
            .map(|entry| {
                let name = entry.file_name().into_string().unwrap();
                let command = name.strip_suffix(".cmd").or(name.strip_suffix(".ps1"));
                command.unwrap_or(&name).to_string()
            })
            .collect();
        names.into_iter().collect()
    }

    fn entry(&self, name: &str) -> PathBuf {
        self.dir.join("node_modules/.store").join(name)
    }

    /// The version of the package at every path in the hoisted tree.
    fn tree(&self) -> BTreeMap<String, String> {
        fn walk(nm: &Path, at: &str, tree: &mut BTreeMap<String, String>) {
            for entry in std::fs::read_dir(nm).into_iter().flatten().flatten() {
                let name = entry.file_name().into_string().unwrap();
                let Ok(manifest) = std::fs::read(entry.path().join("package.json")) else {
                    continue;
                };
                let manifest: Value = serde_json::from_slice(&manifest).unwrap();
                let at = format!("{at}/{name}");
                walk(&entry.path().join("node_modules"), &at, tree);
                tree.insert(at, manifest["version"].as_str().unwrap().to_string());
            }
        }
        let mut tree = BTreeMap::new();
        walk(&self.dir.join("node_modules"), "", &mut tree);
        tree
    }
}

/// The folder of `name` that a module in `from` loads.
fn found_from(from: &Path, name: &str) -> PathBuf {
    let from = std::fs::canonicalize(from).unwrap();
    let mut places = from
        .ancestors()
        .map(|dir| dir.join("node_modules").join(name));
    let found = places.find(|dir| dir.join("package.json").exists());
    let found = found.unwrap_or_else(|| panic!("no {name} from {}", from.display()));
    std::fs::canonicalize(found).unwrap()
}

/// Every version that `json` gives the package `name`, as `list` nests packages or as
/// `why` lists them.
fn versions_of(name: &str, json: &Value, versions: &mut BTreeSet<String>) {
    let mut found = |it: &Value| versions.extend(it["version"].as_str().map(str::to_string));
    match json {
        Value::Object(fields) => {
            if fields.get("name").is_some_and(|it| it == name) {
                found(json);
            }
            if let Some(package) = fields.get(name) {
                found(package);
            }
            fields
                .values()
                .for_each(|it| versions_of(name, it, versions));
        }
        Value::Array(items) => items.iter().for_each(|it| versions_of(name, it, versions)),
        _ => {}
    }
}

fn version_at(package: &Path) -> String {
    let manifest = std::fs::read(package.join("package.json")).unwrap();
    let manifest: Value = serde_json::from_slice(&manifest).unwrap();
    manifest["version"].as_str().unwrap().to_string()
}

/// `first` has the devDependency `second` as a peer, and `second` has the
/// devDependency `third`, so each one's tarball is what brings the next into a
/// `--prod` selection. The tree then loses its store, as a copied one does.
#[test]
fn a_cold_prod_install_follows_a_chain_of_peers() {
    let registry = Registry::start(&[
        Package {
            spec: "first@1.0.0",
            peers: &["second@1.0.0"],
            source: "module.exports = 'first ' + require('second');",
            ..Default::default()
        },
        Package {
            spec: "second@1.0.0",
            peers: &["third@1.0.0"],
            source: "module.exports = 'second ' + require('third');",
            ..Default::default()
        },
        Package {
            spec: "third@1.0.0",
            source: "module.exports = 'third';",
            ..Default::default()
        },
    ]);
    let project = registry.yarn_project(
        json!({
            "name": "app", "version": "1.0.0", "private": true,
            "dependencies": { "first": "1.0.0" },
            "devDependencies": { "second": "1.0.0", "third": "1.0.0" },
        }),
        &["first@1.0.0", "second@1.0.0", "third@1.0.0"],
    );
    project.nub(&["install", "--prod", "--frozen-lockfile"]);
    assert_eq!(project.load("first"), "first second third");
    std::fs::remove_dir_all(&project.home).unwrap();
    project.nub(&["prune", "--prod"]);
    assert_eq!(project.load("first"), "first second third");
}

/// A Docker stage that copies `node_modules` without the store has no manifest
/// to read peers from, and the directory's name doesn't carry them either. The
/// project declares Yarn beside another tool's lockfile.
#[test]
fn prune_without_a_store_keeps_a_package_in_a_hashed_directory() {
    const LONG: &str = "a-transitive-package-whose-name-is-so-long-that-the-directory-it-is-linked-into-has-to-be-truncated-and-hashed@1.0.0";
    let registry = Registry::start(&[
        Package {
            spec: "parent@1.0.0",
            dependencies: &[LONG],
            source: "module.exports = 'parent ' + require(Object.keys(require('./package.json').dependencies)[0]);",
            ..Default::default()
        },
        Package {
            spec: LONG,
            peers: &["provider@1.0.0"],
            source: "module.exports = 'long ' + require('provider');",
            ..Default::default()
        },
        Package {
            spec: "provider@1.0.0",
            source: "module.exports = 'provider';",
            ..Default::default()
        },
    ]);
    let project = registry.yarn_project(
        json!({
            "name": "app", "version": "1.0.0", "private": true,
            "packageManager": "yarn@1.22.22",
            "dependencies": { "parent": "1.0.0", "provider": "1.0.0" },
        }),
        &[LONG, "parent@1.0.0", "provider@1.0.0"],
    );
    project.write("pnpm-lock.yaml", "lockfileVersion: '9.0'\n");
    project.nub(&["install", "--frozen-lockfile"]);
    assert_eq!(project.load("parent"), "parent long provider");
    assert!(
        !project.entry(&format!("{LONG}_provider@1.0.0")).exists(),
        "the name must be long enough to be hashed"
    );

    std::fs::remove_dir_all(&project.home).unwrap();
    project.nub(&["prune"]);
    assert_eq!(project.load("parent"), "parent long provider");
}

/// An offline install skips an optional dependency that isn't in the store, so
/// what it links has no peer on it. `prune` goes by that, not by the peer the
/// lockfile would give a complete install.
#[test]
fn prune_after_an_offline_install_keeps_what_it_linked() {
    let registry = Registry::start(&[
        Package {
            spec: "consumer@1.0.0",
            peers: &["provider@1.0.0"],
            source: "module.exports = 'consumer';",
            ..Default::default()
        },
        Package {
            spec: "provider@1.0.0",
            source: "module.exports = 'provider';",
            ..Default::default()
        },
    ]);
    let seed = registry.yarn_project(
        json!({
            "name": "seed", "version": "1.0.0", "private": true,
            "dependencies": { "consumer": "1.0.0" },
        }),
        &["consumer@1.0.0"],
    );
    seed.nub(&["install", "--frozen-lockfile"]);

    let project = registry.yarn_project(
        json!({
            "name": "app", "version": "1.0.0", "private": true,
            "dependencies": { "consumer": "1.0.0" },
            "optionalDependencies": { "provider": "1.0.0" },
        }),
        &["consumer@1.0.0", "provider@1.0.0"],
    );
    project.nub(&["install", "--offline", "--frozen-lockfile"]);
    assert!(
        project.entry("consumer@1.0.0").exists(),
        "the provider must be skipped, or the prune below has nothing to get wrong"
    );
    project.nub(&["prune"]);
    assert_eq!(project.load("consumer"), "consumer");

    // The skip isn't remembered as complete: the next install links it.
    project.nub(&["install", "--frozen-lockfile"]);
    assert!(project.entry("consumer@1.0.0_provider@1.0.0").exists());
}

/// A package can name an optional peer in `peerDependenciesMeta` alone, as
/// `@typescript-eslint/eslint-plugin` does `typescript`.
#[test]
fn a_peer_named_only_in_peer_dependencies_meta_is_linked() {
    let registry = Registry::start(&[
        Package {
            spec: "consumer@1.0.0",
            meta_peers: &["provider"],
            ..Default::default()
        },
        Package {
            spec: "provider@1.0.0",
            ..Default::default()
        },
    ]);
    let specs = ["consumer@1.0.0", "provider@1.0.0"];
    for kind in [
        LockfileKind::Yarn,
        LockfileKind::YarnBerry,
        LockfileKind::Npm,
    ] {
        let project = registry.project();
        let manifest = json!({
            "name": "app", "version": "1.0.0", "private": true, "dependencies": ranges(&specs),
        });
        project.write("package.json", &manifest.to_string());
        let lockfile = registry.lockfile(kind, &specs, &specs);
        project.write(kind.filename(), &lockfile);
        if kind == LockfileKind::YarnBerry {
            project.write(".yarnrc.yml", "nodeLinker: node-modules\n");
        }
        project.nub(&["install", "--frozen-lockfile"]);
        let linked = project.entry("consumer@1.0.0_provider@1.0.0");
        assert!(
            linked.join("node_modules/provider/package.json").exists(),
            "{kind:?}: consumer must be linked to provider"
        );
        assert_eq!(
            std::fs::read_to_string(project.dir.join(kind.filename())).unwrap(),
            lockfile,
            "{kind:?}: the lockfile must not change"
        );
    }
}

/// A package in the global virtual store can't see the project's hidden
/// hoist, which is where pnpm leaves it to find an optional peer none of its
/// ancestors provide, as `debug` finds `supports-color`. It is linked to the
/// copy the hoist would have shown it, and the lockfile doesn't change.
#[test]
fn an_optional_peer_no_ancestor_provides_is_linked_in_the_shared_store() {
    let registry = Registry::start(&[
        Package {
            spec: "user@1.0.0",
            dependencies: &["dbg@1.0.0"],
            source: "module.exports = require('dbg');",
            ..Default::default()
        },
        Package {
            spec: "dbg@1.0.0",
            meta_peers: &["color"],
            source: "try { module.exports = require('color'); } catch { module.exports = 'none'; }",
            ..Default::default()
        },
        Package {
            spec: "other@1.0.0",
            dependencies: &["color@1.0.0"],
            ..Default::default()
        },
        Package {
            spec: "color@1.0.0",
            source: "module.exports = 'color';",
            ..Default::default()
        },
    ]);
    let specs = ["user@1.0.0", "dbg@1.0.0", "other@1.0.0", "color@1.0.0"];
    let manifest = json!({
        "name": "app", "version": "1.0.0", "private": true,
        "dependencies": ranges(&["user@1.0.0", "other@1.0.0"]),
    });
    let lockfile = registry.lockfile(LockfileKind::Pnpm, &["user@1.0.0", "other@1.0.0"], &specs);
    let project = |store: bool, settings: &str| {
        let project = registry.project();
        let npmrc = std::fs::read_to_string(project.dir.join(".npmrc")).unwrap();
        project.write(".npmrc", &format!("{npmrc}{settings}"));
        project.write("package.json", &manifest.to_string());
        project.write("pnpm-lock.yaml", &lockfile);
        let install = ["install", "--frozen-lockfile"];
        if store {
            project.nub_shared_store(&install);
        } else {
            project.nub(&install);
        }
        project
    };
    // The hoist decides, in either layout.
    for (settings, expected) in [
        ("", "color"),
        ("hoist=false\n", "none"),
        ("hoist-pattern[]=*\nhoist-pattern[]=!color\n", "none"),
    ] {
        let control = project(false, settings);
        assert_eq!(
            control.load("user"),
            expected,
            "{settings:?} through the hidden hoist"
        );
        let project = project(true, settings);
        assert_eq!(
            project.load("user"),
            expected,
            "{settings:?} in the shared store"
        );
    }

    let project = project(true, "");
    assert_eq!(
        std::fs::read_to_string(project.dir.join("pnpm-lock.yaml")).unwrap(),
        lockfile,
        "the lockfile must not change"
    );
    project.nub_shared_store(&["prune"]);
    assert_eq!(project.load("user"), "color", "after prune");

    // A tree an older version linked: its entry for `dbg` has no `color`,
    // and its state records no links revision. The store's entries are
    // junctions on Windows.
    #[cfg(unix)]
    {
        // Each entry links its dependencies' entries in the store, so an
        // older `user` links an older `dbg`.
        let store = project.dir.join("node_modules/.store");
        let shared = store.join(std::fs::read_link(store.join("dbg@1.0.0")).unwrap());
        let old = |name: &str| shared.parent().unwrap().join(format!("{name}-older"));
        for name in ["user", "dbg"] {
            let files = old(name).join("node_modules").join(name);
            std::fs::create_dir_all(&files).unwrap();
            let entry = store.join(format!("{name}@1.0.0/node_modules/{name}"));
            for file in std::fs::read_dir(entry).unwrap().flatten() {
                std::fs::copy(file.path(), files.join(file.file_name())).unwrap();
            }
        }
        std::os::unix::fs::symlink(
            old("dbg").join("node_modules/dbg"),
            old("user").join("node_modules/dbg"),
        )
        .unwrap();
        for name in ["user", "dbg"] {
            let entry = store.join(format!("{name}@1.0.0"));
            std::fs::remove_file(&entry).unwrap();
            std::os::unix::fs::symlink(old(name), &entry).unwrap();
        }
        assert_eq!(project.load("user"), "none");
        // The state that older tree's install wrote.
        fn forget(json: &mut Value, dir: &std::path::Path) {
            match json {
                Value::Object(fields) => {
                    fields.remove("links_revision");
                    if let Some(Value::Object(links)) = fields.get_mut("gvs_nested_links") {
                        links.retain(|path, _| !path.ends_with("/color"));
                        for (path, target) in links.iter_mut() {
                            let actual = std::fs::read_link(dir.join(path)).unwrap();
                            *target = Value::from(actual.to_str().unwrap());
                        }
                    }
                    fields.values_mut().for_each(|json| forget(json, dir));
                }
                Value::Array(items) => items.iter_mut().for_each(|json| forget(json, dir)),
                _ => {}
            }
        }
        let state = project.dir.join("node_modules/.store/.nub-state");
        for file in ["fresh.json", "state.json"] {
            let Ok(text) = std::fs::read_to_string(state.join(file)) else {
                continue;
            };
            let mut json: Value = serde_json::from_str(&text).unwrap();
            forget(&mut json, &project.dir);
            std::fs::write(state.join(file), json.to_string()).unwrap();
        }
        project.nub_shared_store(&["install", "--frozen-lockfile"]);
        assert_eq!(project.load("user"), "color", "after upgrading");
    }
}

/// `react_ujs@3.3.0` depends on `react_ujs@^2.7.1`, which is another version of itself. It
/// gets that one in every layout, from every lockfile, and in a tree that an older version
/// linked without it.
#[test]
fn a_package_loads_the_other_version_of_itself_that_it_depends_on() {
    let older = |spec, dependencies| Package {
        spec,
        dependencies,
        source: "module.exports = `1.0.0 with ${require(require('./package.json').name)}`;",
        ..Default::default()
    };
    let newer = |spec| Package {
        spec,
        source: "module.exports = '1.1.0';",
        ..Default::default()
    };
    let registry = Registry::start(&[
        older("lib@1.0.0", &["lib@1.1.0"]),
        newer("lib@1.1.0"),
        older("@acme/lib@1.0.0", &["@acme/lib@1.1.0"]),
        newer("@acme/lib@1.1.0"),
        // This one depends on the very version that it is.
        Package {
            spec: "same@1.0.0",
            dependencies: &["same@1.0.0"],
            source: "module.exports = 'same';",
            ..Default::default()
        },
    ]);
    let direct = ["lib@1.0.0", "@acme/lib@1.0.0", "same@1.0.0"];
    let assert_loads = |project: &Project, at: &str| {
        for name in ["lib", "@acme/lib"] {
            assert_eq!(project.load(name), "1.0.0 with 1.1.0", "{name} {at}");
        }
        assert_eq!(project.load("same"), "same", "{at}");
        let inside = project.dir.join("node_modules/same/node_modules");
        assert!(!inside.exists(), "a link from `same` to itself {at}");
    };
    for (manager, lockfile) in [
        ("npm@11.21.3", "package-lock.json"),
        ("bun@1.5.0", "bun.lock"),
        ("yarn@1.22.22", "yarn.lock"),
        ("pnpm@9.15.9", "pnpm-lock.yaml"),
        ("pnpm@12.30.1", "pnpm-lock.yaml"),
        (concat!("nub@", env!("CARGO_PKG_VERSION")), "nub.lock"),
    ] {
        let new_project = || {
            let project = registry.project();
            let manifest = json!({
                "name": "app", "version": "1.0.0", "packageManager": manager,
                "dependencies": ranges(&direct),
            });
            project.write("package.json", &manifest.to_string());
            project
        };
        // Nub writes no yarn.lock.
        let locked = if lockfile == "yarn.lock" {
            let others = ["lib@1.1.0", "@acme/lib@1.1.0"];
            registry.lockfile(LockfileKind::Yarn, &[], &[&direct[..], &others].concat())
        } else {
            let project = new_project();
            project.nub_outside_ci(&["install"]);
            assert_loads(&project, &format!("resolved for {manager}"));
            std::fs::read_to_string(project.dir.join(lockfile)).unwrap()
        };
        for layout in ["shared store", "own store", "hoisted"] {
            let at = format!("from {lockfile} of {manager}, {layout}");
            let project = new_project();
            project.write(lockfile, &locked);
            match layout {
                "shared store" => project.nub_shared_store(&["install", "--frozen-lockfile"]),
                "own store" => drop(project.nub(&["install"])),
                _ => drop(project.nub(&["install", "--node-linker", "hoisted"])),
            }
            assert_loads(&project, &at);
            // An install checks its links into the shared store each time, and all of them
            // after an update of Nub.
            let gone: &[&str] = match layout {
                "shared store" => &["the link", "the link and its record"],
                "own store" => &["the link and its record"],
                _ => &[],
            };
            for gone in gone {
                for name in ["lib", "@acme/lib"] {
                    let own = project.dir.join("node_modules").join(name);
                    std::fs::remove_dir_all(own.join("node_modules")).unwrap();
                }
                if *gone == "the link and its record" {
                    let state = project.entry(".nub-state/fresh.json");
                    let text = std::fs::read(&state).unwrap();
                    let mut json: Value = serde_json::from_slice(&text).unwrap();
                    json["layout"]["links_revision"] = 8.into();
                    if let Value::Object(links) = &mut json["layout"]["gvs_nested_links"] {
                        links.retain(|path, _| !path.contains("lib/node_modules/"));
                    }
                    std::fs::write(&state, json.to_string()).unwrap();
                }
                assert_ne!(project.load("lib"), "1.0.0 with 1.1.0", "{at}");
                match layout {
                    "shared store" => project.nub_shared_store(&["install"]),
                    _ => drop(project.nub(&["install"])),
                }
                assert_loads(&project, &format!("{at}, without {gone}"));
            }
        }
    }
}

/// `public-hoist-pattern` links the packages it matches into the root
/// `node_modules`, a workspace member nothing depends on included, and
/// `prune` keeps them there.
#[test]
fn prune_keeps_what_public_hoist_pattern_hoists() {
    let registry = Registry::start(&[
        Package {
            spec: "parent@1.0.0",
            dependencies: &["child@1.0.0"],
            ..Default::default()
        },
        Package {
            spec: "child@1.0.0",
            source: "module.exports = 'child';",
            ..Default::default()
        },
    ]);
    for store in [false, true] {
        let project = registry.project();
        let npmrc = std::fs::read_to_string(project.dir.join(".npmrc")).unwrap();
        project.write(
            ".npmrc",
            &format!("{npmrc}public-hoist-pattern[]=child\npublic-hoist-pattern[]=@app/ui\n"),
        );
        let manifest = json!({
            "name": "app", "version": "1.0.0", "private": true,
            "dependencies": ranges(&["parent@1.0.0"]),
        });
        project.write("package.json", &manifest.to_string());
        project.write("pnpm-workspace.yaml", "packages:\n  - ui\n");
        std::fs::create_dir_all(project.dir.join("ui")).unwrap();
        project.write(
            "ui/package.json",
            r#"{"name": "@app/ui", "version": "1.0.0", "main": "index.js"}"#,
        );
        project.write("ui/index.js", "module.exports = 'ui';");
        let run = |args: &[&str]| {
            if store {
                project.nub_shared_store(args);
            } else {
                project.nub(args);
            }
        };
        run(&["install", "--no-frozen-lockfile"]);
        for (name, expected) in [("child", "child"), ("@app/ui", "ui")] {
            assert_eq!(project.load(name), expected, "store: {store}");
        }
        run(&["prune"]);
        for (name, expected) in [("child", "child"), ("@app/ui", "ui")] {
            assert_eq!(project.load(name), expected, "store: {store}, after prune");
        }
    }
}

/// pnpm documents one `public-hoist-pattern[]=` line per pattern. Under pnpm 11,
/// whose `.npmrc` otherwise carries only auth and network keys, Nub still reads
/// it as a layout key.
#[test]
fn bracketed_public_hoist_pattern_lines_hoist_under_every_pnpm_major() {
    let registry = Registry::start(&[
        Package {
            spec: "parent@1.0.0",
            dependencies: &["child@1.0.0", "other@1.0.0"],
            ..Default::default()
        },
        Package {
            spec: "child@1.0.0",
            source: "module.exports = 'child';",
            ..Default::default()
        },
        Package {
            spec: "other@1.0.0",
            source: "module.exports = 'other';",
            ..Default::default()
        },
    ]);
    for pnpm in ["10.34.9", "11.3.0"] {
        let project = registry.project();
        let npmrc = std::fs::read_to_string(project.dir.join(".npmrc")).unwrap();
        project.write(
            ".npmrc",
            &format!("{npmrc}public-hoist-pattern[]=child\npublic-hoist-pattern[]=other\n"),
        );
        let manifest = json!({
            "name": "app", "version": "1.0.0", "private": true,
            "packageManager": format!("pnpm@{pnpm}"),
            "dependencies": ranges(&["parent@1.0.0"]),
        });
        project.write("package.json", &manifest.to_string());
        project.nub(&["install", "--no-frozen-lockfile"]);
        for name in ["child", "other"] {
            assert_eq!(project.load(name), name, "pnpm {pnpm}");
        }
        assert_eq!(
            project.nub(&["config", "get", "publicHoistPattern"]).trim(),
            r#"["child","other"]"#,
            "pnpm {pnpm}"
        );
    }
}

/// pnpm 9 to 11 record a legacy array `engines` by index and pnpm 12 leaves
/// it out; pnpm before 11.19.0 records a declared empty `bundledDependencies`
/// and later ones leave it out. Nub writes what the declared pnpm writes,
/// and an unpinned project gets pnpm 12's lockfile.
#[test]
fn legacy_manifest_fields_are_recorded_as_the_declared_pnpm_records_them() {
    let registry = Registry::start(&[Package {
        spec: "legacy@1.0.0",
        manifest: r#"{"engines": ["node >= 0.8.0"], "bundleDependencies": []}"#,
        ..Default::default()
    }]);
    let mut written = Vec::new();
    for pnpm in ["9.15.9", "10.34.10", "11.18.0", "11.19.0", "12.30.1", ""] {
        let project = registry.project();
        let mut manifest = json!({
            "name": "app", "version": "1.0.0", "private": true,
            "dependencies": ranges(&["legacy@1.0.0"]),
        });
        if !pnpm.is_empty() {
            manifest["packageManager"] = format!("pnpm@{pnpm}").into();
        }
        project.write("package.json", &manifest.to_string());
        project.write("pnpm-lock.yaml", "lockfileVersion: '9.0'\n");
        project.nub(&["install", "--lockfile-only"]);
        let lockfile = std::fs::read_to_string(project.dir.join("pnpm-lock.yaml")).unwrap();
        let field = |key: &str| {
            lockfile
                .lines()
                .find_map(|line| line.trim_start().strip_prefix(key))
                .map(str::to_string)
        };
        written.push((pnpm, field("engines: "), field("bundledDependencies: ")));
    }
    let indexed = || Some("{'0': node >= 0.8.0}".to_string());
    let empty = || Some("[]".to_string());
    assert_eq!(
        written,
        [
            ("9.15.9", indexed(), empty()),
            ("10.34.10", indexed(), empty()),
            ("11.18.0", indexed(), empty()),
            ("11.19.0", indexed(), None),
            ("12.30.1", None, None),
            ("", None, None),
        ],
        "(declared pnpm, the `engines` and `bundledDependencies` pnpm-lock.yaml records)"
    );
}

/// pnpm quotes a string that would read back as a number, and its YAML
/// writers read different numbers: the js-yaml fork (before 10.34.10, 11.29.0
/// and 12.23.0) and pnpm 12 read `_` separators, js-yaml 4 in 10.34.10 no
/// number past a double's range, and pnpm 11 and 12 a signed leading-dot
/// float, which every writer quotes here. An unpinned project gets pnpm 12's
/// lockfile.
#[test]
fn a_string_is_quoted_as_the_declared_pnpm_reads_numbers() {
    let registry = Registry::start(&[Package {
        spec: "numbers@1.0.0",
        manifest: r#"{"engines": {"a": "1_000", "b": "+.5", "c": "1e400"}}"#,
        ..Default::default()
    }]);
    let mut written = Vec::new();
    for pnpm in [
        "9.15.9", "10.34.9", "10.34.10", "11.28.13", "11.29.1", "12.22.0", "12.30.1", "",
    ] {
        let project = registry.project();
        let mut manifest = json!({
            "name": "app", "version": "1.0.0", "private": true,
            "dependencies": ranges(&["numbers@1.0.0"]),
        });
        if !pnpm.is_empty() {
            manifest["packageManager"] = format!("pnpm@{pnpm}").into();
        }
        project.write("package.json", &manifest.to_string());
        project.write("pnpm-lock.yaml", "lockfileVersion: '9.0'\n");
        project.nub(&["install", "--lockfile-only"]);
        let lockfile = std::fs::read_to_string(project.dir.join("pnpm-lock.yaml")).unwrap();
        let engines = lockfile
            .lines()
            .find_map(|line| line.trim_start().strip_prefix("engines: "))
            .map(str::to_string);
        written.push((pnpm, engines));
    }
    // `+.5` is quoted by every writer, since Nub's reader takes it for a number.
    let fork = Some("{a: '1_000', b: '+.5', c: '1e400'}".to_string());
    let js_yaml_4 = Some("{a: 1_000, b: '+.5', c: 1e400}".to_string());
    let pnpm_11 = Some("{a: 1_000, b: '+.5', c: '1e400'}".to_string());
    let pnpm_12 = Some("{a: '1_000', b: '+.5', c: '1e400'}".to_string());
    assert_eq!(
        written,
        [
            ("9.15.9", fork.clone()),
            ("10.34.9", fork.clone()),
            ("10.34.10", js_yaml_4),
            ("11.28.13", fork.clone()),
            ("11.29.1", pnpm_11),
            ("12.22.0", fork),
            ("12.30.1", pnpm_12.clone()),
            ("", pnpm_12),
        ],
        "(declared pnpm, the `engines` pnpm-lock.yaml records)"
    );
}

/// pnpm and npm link a bundled dependency's bin only into its bundler's own
/// `node_modules/.bin`, the first `.bin` on the bundler's script `PATH`, and
/// never into the project's. Under every lockfile and linker, fresh and read
/// back, including a bundle declared `true`, which `pnpm-lock.yaml` records
/// without names.
#[test]
fn a_bundled_dependency_bin_is_linked_for_its_bundler_and_not_the_project() {
    const CLI: &str = "#!/usr/bin/env node\nrequire('fs').writeFileSync('bundled-bin-ran', '')\n";
    let registry = Registry::start(&[
        Package {
            spec: "bundles-list@1.0.0",
            manifest: r#"{"bin": {"bundles-list": "index.js"}, "dependencies": {"inner-list": "1.0.0"}, "bundleDependencies": ["inner-list"], "scripts": {"postinstall": "inner-list"}}"#,
            files: &[
                (
                    "node_modules/inner-list/package.json",
                    r#"{"name": "inner-list", "version": "1.0.0", "bin": {"inner-list": "cli.js"}}"#,
                ),
                ("node_modules/inner-list/cli.js", CLI),
            ],
            ..Default::default()
        },
        Package {
            spec: "bundles-all@1.0.0",
            manifest: r#"{"bin": {"bundles-all": "index.js"}, "dependencies": {"inner-all": "1.0.0"}, "bundleDependencies": true, "scripts": {"postinstall": "inner-all"}}"#,
            files: &[
                (
                    "node_modules/inner-all/package.json",
                    r#"{"name": "inner-all", "version": "1.0.0", "bin": {"inner-all": "cli.js"}}"#,
                ),
                ("node_modules/inner-all/cli.js", CLI),
            ],
            ..Default::default()
        },
    ]);
    let mut seen = Vec::new();
    for package_manager in ["", "pnpm@10.34.10", "npm@11.6.2"] {
        for linker in ["isolated", "hoisted"] {
            let project = registry.project();
            let mut manifest = json!({
                "name": "app", "version": "1.0.0", "private": true,
                "dependencies": ranges(&["bundles-list@1.0.0", "bundles-all@1.0.0"]),
                "allowScripts": { "bundles-list": true, "bundles-all": true },
            });
            if !package_manager.is_empty() {
                manifest["packageManager"] = package_manager.into();
            }
            project.write("package.json", &manifest.to_string());
            for install in [&["install"][..], &["install", "--frozen-lockfile"]] {
                std::fs::remove_dir_all(project.dir.join("node_modules")).ok();
                project.nub(&[install, &["--node-linker", linker]].concat());
                let bin = |name: &str| project.dir.join("node_modules/.bin").join(name).exists();
                let ran = |name: &str| {
                    project
                        .dir
                        .join("node_modules")
                        .join(name)
                        .join("bundled-bin-ran")
                        .exists()
                };
                seen.push((
                    format!("{package_manager} {linker} {}", install.join(" ")),
                    [bin("bundles-list"), bin("bundles-all")],
                    [bin("inner-list"), bin("inner-all")],
                    [ran("bundles-list"), ran("bundles-all")],
                ));
            }
        }
    }
    for (run, own, bundled, ran) in &seen {
        assert_eq!(
            (own, bundled, ran),
            (&[true; 2], &[false; 2], &[true; 2]),
            "{run}: (the bundlers' own bins in .bin, the bundled bins in .bin, \
             the bundlers' scripts ran the bundled bins)"
        );
    }
}

/// Nub recorded age-gate exclusions in `.npmrc` as one comma list, pnpm
/// projects included, so that list still splits under a pnpm pin. The test
/// registry dates every version 2020, well inside a 100-year window.
#[test]
fn a_comma_list_of_age_gate_exclusions_still_applies_under_pnpm() {
    let registry = Registry::start(&[
        Package {
            spec: "child@1.0.0",
            ..Default::default()
        },
        Package {
            spec: "other@1.0.0",
            ..Default::default()
        },
    ]);
    let project = registry.project();
    let npmrc = std::fs::read_to_string(project.dir.join(".npmrc")).unwrap();
    project.write(
        ".npmrc",
        &format!("{npmrc}minimumReleaseAge=52560000\nminimumReleaseAgeExclude=other,child\n"),
    );
    let manifest = json!({
        "name": "app", "version": "1.0.0", "private": true,
        "packageManager": "pnpm@10.34.9",
        "dependencies": ranges(&["child@1.0.0", "other@1.0.0"]),
    });
    project.write("package.json", &manifest.to_string());
    project.nub(&["install", "--no-frozen-lockfile"]);
    assert!(project.dir.join("node_modules/child").exists());
}

/// pnpm keeps a plain `.npmrc` list value whole: `child,other` is one pattern,
/// and so is `["child","other"]`. Neither names a package, so nothing is
/// hoisted.
#[test]
fn a_plain_pnpm_npmrc_list_value_is_one_pattern() {
    let registry = Registry::start(&[
        Package {
            spec: "parent@1.0.0",
            dependencies: &["child@1.0.0", "other@1.0.0"],
            ..Default::default()
        },
        Package {
            spec: "child@1.0.0",
            ..Default::default()
        },
        Package {
            spec: "other@1.0.0",
            ..Default::default()
        },
    ]);
    for value in ["child,other", r#"["child","other"]"#] {
        let project = registry.project();
        let npmrc = std::fs::read_to_string(project.dir.join(".npmrc")).unwrap();
        project.write(".npmrc", &format!("{npmrc}public-hoist-pattern={value}\n"));
        let manifest = json!({
            "name": "app", "version": "1.0.0", "private": true,
            "packageManager": "pnpm@10.34.9",
            "dependencies": ranges(&["parent@1.0.0"]),
        });
        project.write("package.json", &manifest.to_string());
        project.nub(&["install", "--no-frozen-lockfile"]);
        for name in ["child", "other"] {
            assert!(
                !project.dir.join("node_modules").join(name).exists(),
                "{name} was hoisted under public-hoist-pattern={value}"
            );
        }
    }
}

/// pnpm reads `--x=false` as false, so it overrides a setting that is true and
/// takes back a switch like `--prod`, rather than meaning the switch.
#[test]
fn a_switch_set_to_false_is_false() {
    let registry = Registry::start(&[
        Package {
            spec: "child@1.0.0",
            ..Default::default()
        },
        Package {
            spec: "tool@1.0.0",
            ..Default::default()
        },
    ]);
    let project = registry.project();
    let npmrc = std::fs::read_to_string(project.dir.join(".npmrc")).unwrap();
    project.write(".npmrc", &format!("{npmrc}save-exact=true\n"));
    let manifest = json!({
        "name": "app", "version": "1.0.0", "private": true,
        "packageManager": "pnpm@10.34.9",
        "devDependencies": ranges(&["tool@1.0.0"]),
    });
    project.write("package.json", &manifest.to_string());
    project.nub(&["add", "child", "--save-exact=false"]);
    let written: Value =
        serde_json::from_slice(&std::fs::read(project.dir.join("package.json")).unwrap()).unwrap();
    assert_eq!(written["dependencies"]["child"], "^1.0.0");
    std::fs::remove_dir_all(project.dir.join("node_modules")).unwrap();
    project.nub(&["install", "--prod=false"]);
    assert!(project.dir.join("node_modules/tool").exists());
}

/// `add` for a dependency the project has: npm and pnpm keep to the range it
/// declares and Bun takes the latest. The version `add` picked is the one that is
/// installed, although the range saved for it admits newer ones.
#[test]
fn add_treats_a_dependency_the_project_has_as_its_package_manager_does() {
    let packages = [
        "child@1.0.0",
        "child@1.1.0",
        "child@1.2.0",
        "child@2.0.0",
        "other@1.0.0",
    ];
    let registry = Registry::start(&packages.map(|spec| Package {
        spec,
        ..Default::default()
    }));
    let read = |file: PathBuf| -> Value {
        serde_json::from_slice(&std::fs::read(&file).unwrap())
            .unwrap_or_else(|error| panic!("{}: {error}", file.display()))
    };
    let installed =
        |dir: &Path| read(dir.join("node_modules/child/package.json"))["version"].clone();
    for (package_manager, again, with_range, with_version) in [
        (
            "npm@11.20.0",
            ["^1.2.0", "1.2.0"],
            ["^1.2.0", "1.2.0"],
            ["^1.1.0", "1.1.0"],
        ),
        (
            "pnpm@11.29.1",
            ["^1.0.0", "1.0.0"],
            ["^1.0.0", "1.0.0"],
            ["1.1.0", "1.1.0"],
        ),
        (
            "nub@0.12.0",
            ["^1.0.0", "1.0.0"],
            ["^1.0.0", "1.0.0"],
            ["1.1.0", "1.1.0"],
        ),
        (
            "bun@1.4.0",
            ["^2.0.0", "2.0.0"],
            ["^1.0.0", "1.0.0"],
            ["1.1.0", "1.1.0"],
        ),
    ] {
        for (args, saved) in [
            (&["add", "child"][..], again),
            (&["add", "child@^1.0.0"], with_range),
            (&["add", "child@1.1.0"], with_version),
        ] {
            let case = format!("{package_manager}, nub {args:?}");
            let project = registry.project();
            let manifest = |range: &str| {
                json!({
                    "name": "app", "version": "1.0.0", "private": true,
                    "packageManager": package_manager,
                    "devDependencies": { "child": range },
                })
            };
            // The lockfile has 1.0.0, which `^1.0.0` still admits.
            project.write("package.json", &manifest("1.0.0").to_string());
            project.nub_outside_ci(&["install"]);
            project.write("package.json", &manifest("^1.0.0").to_string());
            project.nub_outside_ci(&["install"]);
            assert_eq!(installed(&project.dir), "1.0.0", "{case}");

            project.nub(args);
            let written = read(project.dir.join("package.json"));
            assert_eq!(written["devDependencies"]["child"], saved[0], "{case}");
            assert_eq!(written.get("dependencies"), None, "{case}");
            assert_eq!(installed(&project.dir), saved[1], "{case}");

            std::fs::remove_dir_all(project.dir.join("node_modules")).unwrap();
            project.nub(&["install", "--frozen-lockfile"]);
            assert_eq!(installed(&project.dir), saved[1], "{case}, frozen");
        }
    }

    // The version reaches a workspace member's install both ways to name one.
    for from_member in [true, false] {
        let project = registry.project();
        let manifest = json!({
            "name": "app", "version": "1.0.0", "private": true,
            "packageManager": "npm@11.20.0", "workspaces": ["packages/*"],
        });
        project.write("package.json", &manifest.to_string());
        let member = project.dir.join("packages/member");
        std::fs::create_dir_all(&member).unwrap();
        let manifest = json!({ "name": "member", "dependencies": { "child": "^1.0.0" } });
        project.write("packages/member/package.json", &manifest.to_string());
        project.nub(&["install", "--no-frozen-lockfile"]);
        assert_eq!(installed(&member), "1.2.0");

        if from_member {
            let out = project
                .command(&["add", "-O", "child@1.1.0"])
                .env("CI", "true")
                .current_dir(&member)
                .output()
                .expect("spawn nub");
            assert!(out.status.success(), "{out:?}");
        } else {
            project.nub(&["add", "-O", "child@1.1.0", "--filter", "member"]);
        }
        let written = read(member.join("package.json"));
        assert_eq!(written["optionalDependencies"]["child"], "^1.1.0");
        assert_eq!(
            installed(&member),
            "1.1.0",
            "from the member: {from_member}"
        );
    }

    let project = registry.project();
    let mut manifest = json!({
        "name": "app", "version": "1.0.0", "private": true,
        "packageManager": "npm@11.20.0",
    });
    project.write("package.json", &manifest.to_string());
    project.nub(&["add", "child@1.1.0", "--lockfile-only"]);
    project.nub(&["install", "--frozen-lockfile"]);
    assert_eq!(installed(&project.dir), "1.1.0", "--lockfile-only");

    // Named alone, a package takes the range that the rest of its workspace declares.
    // pnpm 10 and 11 save it as if it had been typed, pnpm 12 ignores it until 12.18.
    for (package_manager, shared, saved) in [
        ("pnpm@11.29.1", "1.1.0", "1.1.0"),
        ("pnpm@12.17.0", "1.1.0", "^2.0.0"),
        ("pnpm@12.18.0", "1.1.0", "^1.1.0"),
        ("pnpm@12.30.1", "1.1.0", "^1.1.0"),
        ("pnpm@11.29.1", ">=1", "^2.0.0"),
        ("pnpm@12.30.1", ">=1", ">=1"),
        ("pnpm@10.34.10", "=1.1.0", "^1.1.0"),
        ("pnpm@11.13.1", "=1.1.0", "^1.1.0"),
        ("pnpm@11.14.0", "=1.1.0", "1.1.0"),
        ("pnpm@11.18.0", "=1.1.0", "1.1.0"),
        ("pnpm@11.19.0", "=1.1.0", "=1.1.0"),
        ("pnpm@12.30.1", "=1.1.0", "^1.1.0"),
    ] {
        let project = registry.project();
        let root = json!({ "name": "root", "private": true, "packageManager": package_manager });
        project.write("package.json", &root.to_string());
        project.write("pnpm-workspace.yaml", "packages: ['packages/*']\n");
        for (name, dependencies) in [("has", json!({ "child": shared })), ("adds", json!({}))] {
            project.write(
                &format!("packages/{name}/package.json"),
                &json!({ "name": name, "dependencies": dependencies }).to_string(),
            );
        }
        project.nub(&["add", "child", "--filter", "adds"]);
        let written = read(project.dir.join("packages/adds/package.json"));
        let case = format!("{package_manager}, {shared}");
        assert_eq!(written["dependencies"]["child"], saved, "{case}");
    }

    // An override has the last word. The package it names may not have the
    // version that was picked.
    let project = registry.project();
    manifest["overrides"] = json!({ "child": "npm:other@>=1.0.0" });
    manifest["packageManager"] = json!("nub@0.12.0");
    project.write("package.json", &manifest.to_string());
    project.nub(&["add", "child"]);
    let child = read(project.dir.join("node_modules/child/package.json"));
    assert_eq!(child["name"], "other");
}

/// npm takes a workspace member for a name alone or a range that it meets. A tag or
/// a version is the registry's, also where the range saved for it admits the member.
#[test]
fn npm_adds_a_workspace_member_for_a_name_or_a_range() {
    let packages = ["child@1.0.0", "child@1.1.0", "child@2.0.0"];
    let registry = Registry::start(&packages.map(|spec| Package {
        spec,
        ..Default::default()
    }));
    for (name, member, add, saved, installed) in [
        ("child", "1.0.5", "child", "^1.0.5", "1.0.5"),
        ("child", "1.0.5", "child@^1.0.0", "^1.0.5", "1.0.5"),
        ("child", "1.0.5", "child@1.0.0", "^1.0.0", "1.0.0"),
        ("child", "1.0.5", "child@^2.0.0", "^2.0.0", "2.0.0"),
        ("child", "2.5.0", "child@latest", "^2.0.0", "2.0.0"),
        ("unpublished", "1.0.5", "unpublished", "^1.0.5", "1.0.5"),
        ("child", "", "child", "*", "undefined"),
    ] {
        let case = format!("{name} {member}, add {add}");
        let project = registry.project();
        let manifest = json!({
            "name": "root", "private": true, "packageManager": "npm@11.20.0",
            "workspaces": ["packages/*"],
        });
        project.write("package.json", &manifest.to_string());
        for (dir, manifest) in [
            ("app", json!({ "name": "app", "version": "1.0.0" })),
            (
                "member",
                match member {
                    "" => json!({ "name": name }),
                    _ => json!({ "name": name, "version": member }),
                },
            ),
        ] {
            std::fs::create_dir_all(project.dir.join("packages").join(dir)).unwrap();
            project.write(
                &format!("packages/{dir}/package.json"),
                &manifest.to_string(),
            );
        }
        project.nub(&["add", add, "--filter", "app"]);
        let manifest = std::fs::read(project.dir.join("packages/app/package.json")).unwrap();
        let manifest: Value = serde_json::from_slice(&manifest).unwrap();
        assert_eq!(manifest["dependencies"][name], saved, "{case}");
        for frozen in [false, true] {
            if frozen {
                std::fs::remove_dir_all(project.dir.join("node_modules")).unwrap();
                let _ = std::fs::remove_dir_all(project.dir.join("packages/app/node_modules"));
                project.nub(&["install", "--frozen-lockfile"]);
            }
            let out = scratch::command("node")
                .args(["-p", &format!("require('{name}/package.json').version")])
                .current_dir(project.dir.join("packages/app"))
                .output()
                .expect("spawn node");
            let version = String::from_utf8_lossy(&out.stdout);
            assert_eq!(version.trim(), installed, "{case}, frozen: {frozen}");
        }
    }
}

/// A member meets a registry package's dependency in an npm project. The lockfile
/// still lists the dependency under the package, so an isolated install links the
/// member where the package looks for it.
#[test]
fn an_npm_lockfile_lists_a_package_s_dependency_that_a_member_meets() {
    let registry = Registry::start(&[
        Package {
            spec: "odd@1.0.0",
            dependencies: &["number@^6.0.0"],
            source: "module.exports = require('number');",
            ..Default::default()
        },
        Package {
            spec: "number@6.0.0",
            source: "module.exports = 'published';",
            ..Default::default()
        },
        Package {
            spec: "extra@1.0.0",
            ..Default::default()
        },
    ]);
    let project = registry.project();
    project.write(
        "package.json",
        &json!({
            "name": "root", "version": "1.0.0", "workspaces": ["packages/*"],
            "dependencies": { "odd": "1.0.0" }, "packageManager": "npm@11.6.2",
        })
        .to_string(),
    );
    std::fs::create_dir_all(project.dir.join("packages/number")).unwrap();
    project.write(
        "packages/number/package.json",
        &json!({ "name": "number", "version": "6.0.0" }).to_string(),
    );
    project.write("packages/number/index.js", "module.exports = 'member';");
    project.nub(&["install", "--no-frozen-lockfile"]);
    let locked = || -> Value {
        let text = std::fs::read_to_string(project.dir.join("package-lock.json")).unwrap();
        serde_json::from_str(&text).unwrap()
    };
    let check = || {
        let packages = &locked()["packages"];
        assert_eq!(
            packages["node_modules/odd"]["dependencies"],
            json!({ "number": "^6.0.0" })
        );
        assert_eq!(
            packages["node_modules/odd/node_modules/number"],
            Value::Null
        );
    };
    check();
    project.nub(&["add", "-W", "extra@1.0.0"]);
    check();

    std::fs::remove_dir_all(project.dir.join("node_modules")).unwrap();
    project.nub_shared_store(&["install", "--frozen-lockfile", "--node-linker=isolated"]);
    assert_eq!(project.load("odd"), "member");
}

/// npm, pnpm and Bun save the URL as typed, under the name in the archive.
#[test]
fn add_takes_a_tarball_s_url() {
    let registry = Registry::start(&["child@1.0.0", "child@1.1.0"].map(|spec| Package {
        spec,
        ..Default::default()
    }));
    let url = format!("{}child/-/child-1.0.0.tgz", registry.url);
    for package_manager in ["npm@11.20.0", "pnpm@11.29.1", "nub@0.12.0", "bun@1.4.0"] {
        let project = registry.project();
        let manifest = json!({
            "name": "app", "version": "1.0.0", "private": true,
            "packageManager": package_manager,
            "devDependencies": { "child": "1.1.0" },
        });
        project.write("package.json", &manifest.to_string());
        project.nub(&["install", "--no-frozen-lockfile"]);
        project.nub(&["add", &url, &format!("@acme/alias@{url}")]);

        let read = |file: &str| -> Value {
            let file = std::fs::read(project.dir.join(file)).unwrap();
            serde_json::from_slice(&file).unwrap()
        };
        let written = read("package.json");
        assert_eq!(written["devDependencies"], json!({ "child": url }));
        assert_eq!(written["dependencies"], json!({ "@acme/alias": url }));
        std::fs::remove_dir_all(project.dir.join("node_modules")).unwrap();
        project.nub(&["install", "--frozen-lockfile"]);
        for name in ["child", "@acme/alias"] {
            let installed = read(&format!("node_modules/{name}/package.json"));
            assert_eq!(installed["version"], "1.0.0", "{package_manager}, {name}");
        }
    }
}

/// Yarn 2+ records no tarball integrity, and pnpm refuses an entry without one.
#[test]
fn a_converted_berry_lockfile_records_every_integrity() {
    let registry = Registry::start(&[
        Package {
            spec: "parent@1.0.0",
            dependencies: &["child@1.0.0"],
            ..Default::default()
        },
        Package {
            spec: "child@1.0.0",
            ..Default::default()
        },
    ]);
    let specs = ["parent@1.0.0", "child@1.0.0"];
    let project = registry.project();
    let manifest = json!({
        "name": "app", "version": "1.0.0", "private": true,
        "dependencies": ranges(&specs[..1]),
    });
    project.write("package.json", &manifest.to_string());
    project.write(
        "yarn.lock",
        &registry.lockfile(LockfileKind::YarnBerry, &specs[..1], &specs),
    );
    project.write(".yarnrc.yml", "nodeLinker: node-modules\n");
    project.nub(&["import"]);
    let lock = std::fs::read_to_string(project.dir.join("pnpm-lock.yaml")).unwrap();
    for spec in specs {
        let entry = format!("resolution: {{integrity: {}}}", registry.integrity[spec]);
        assert!(lock.contains(&entry), "no {entry} in\n{lock}");
    }
}

/// pnpm goes by the `snapshots` of its lockfile: it installs a package for another
/// platform if nothing there says that only optional dependencies need it.
#[test]
fn a_converted_lockfile_has_the_snapshots_of_a_resolved_one() {
    let package = |spec| Package {
        spec,
        ..Default::default()
    };
    let manager = |spec| Package {
        runs: true,
        ..package(spec)
    };
    let registry = Registry::start(&[
        Package {
            dependencies: &["host@1.0.0", "themed@1.0.0"],
            optional: &["foreign@1.0.0"],
            ..package("tool@1.0.0")
        },
        Package {
            os: &["aix"],
            dependencies: &["under@1.0.0"],
            ..package("foreign@1.0.0")
        },
        package("under@1.0.0"),
        package("host@1.0.0"),
        Package {
            peers: &["host@1.0.0"],
            meta_peers: &["theme"],
            ..package("themed@1.0.0")
        },
        manager("npm@11.21.3"),
        manager("pnpm@11.5.0"),
        manager("bun@1.5.0"),
    ]);
    let specs = [
        "tool@1.0.0",
        "foreign@1.0.0",
        "under@1.0.0",
        "host@1.0.0",
        "themed@1.0.0",
    ];
    let project = |manager: &str| {
        let project = registry.project();
        let mut manifest = json!({
            "name": "app", "version": "1.0.0", "private": true,
            "dependencies": ranges(&specs[..1]),
        });
        let kind = match manager {
            "yarn@1.22.22" => LockfileKind::Yarn,
            "yarn@4.12.0" => LockfileKind::YarnBerry,
            manager => {
                project.write("package.json", &manifest.to_string());
                project.nub(&["pm", "use", manager]);
                project.nub(&["install", "--lockfile-only"]);
                return project;
            }
        };
        manifest["packageManager"] = manager.into();
        project.write("package.json", &manifest.to_string());
        project.write(".yarnrc.yml", "nodeLinker: node-modules\n");
        project.write("yarn.lock", &registry.lockfile(kind, &specs[..1], &specs));
        project
    };
    let snapshots = |project: &Project, file: &str| {
        let lockfile = project.read(file);
        let (_, snapshots) = lockfile.split_once("\nsnapshots:\n").unwrap();
        snapshots.to_string()
    };
    let resolved = snapshots(&project("pnpm@11.5.0"), "pnpm-lock.yaml");
    assert_eq!(resolved.matches("optional: true").count(), 2, "{resolved}");
    for text in ["themed@1.0.0(host@1.0.0)", "transitivePeerDependencies"] {
        assert!(resolved.contains(text), "{text}:\n{resolved}");
    }
    for from in ["npm@11.21.3", "yarn@1.22.22", "yarn@4.12.0", "bun@1.5.0"] {
        for (switch, file) in [
            (&["pm", "use", "pnpm@11.5.0"][..], "pnpm-lock.yaml"),
            (&["pm", "use", "nub"], "nub.lock"),
            (&["import"], "pnpm-lock.yaml"),
        ] {
            let project = project(from);
            project.nub(switch);
            assert_eq!(snapshots(&project, file), resolved, "{from}: {switch:?}");
        }
    }
}

/// Yarn 2 and later lock where an archive is if it isn't at the registry's usual address.
/// It is the registry that an install asks for it then, also where the lockfile was made
/// with another one. A lockfile that this one is converted to gets the address.
#[test]
fn a_yarn_lockfile_tells_which_archive_is_not_at_the_usual_address() {
    let manager = |spec| Package {
        spec,
        runs: true,
        ..Default::default()
    };
    let registry = Registry::start(&[
        Package {
            spec: "usual@1.0.0",
            dependencies: &["moved@1.0.0"],
            ..Default::default()
        },
        Package {
            spec: "moved@1.0.0",
            moved: true,
            ..Default::default()
        },
        manager("npm@11.21.3"),
        manager("pnpm@11.5.0"),
        manager("bun@1.5.0"),
    ]);
    let specs = ["usual@1.0.0", "moved@1.0.0"];
    let lock = registry.lockfile(LockfileKind::YarnBerry, &specs[..1], &specs);
    let own = escaped(&registry.url);
    let project = |home: &str, lock: &str| {
        let project = registry.project_at_home(home);
        let manifest = json!({
            "name": "app", "version": "1.0.0", "private": true, "packageManager": "yarn@4.12.0",
            "dependencies": ranges(&specs[..1]),
        });
        project.write("package.json", &manifest.to_string());
        project.write(".yarnrc.yml", "nodeLinker: node-modules\n");
        project.write("yarn.lock", lock);
        project
    };
    for (home, from) in [
        ("own", &*own),
        ("mirror", "https%3A%2F%2Fmirror.example%2F"),
    ] {
        registry.asked();
        let project = project(home, &lock.replace(&own, from));
        project.nub(&["install", "--frozen-lockfile"]);
        for spec in specs {
            assert!(project.entry(spec).exists(), "{from}: {spec}");
        }
        let asked = registry.asked();
        assert_eq!(
            asked,
            [
                "/download/moved/1.0.0",
                "/moved",
                "/usual/-/usual-1.0.0.tgz"
            ],
            "{from}"
        );
    }

    let address = format!("{}download/moved/1.0.0", registry.url);
    for (to, file) in [
        ("npm@11.21.3", "package-lock.json"),
        ("pnpm@11.5.0", "pnpm-lock.yaml"),
        ("bun@1.5.0", "bun.lock"),
        ("nub", "nub.lock"),
    ] {
        let project = project(file, &lock);
        project.nub(&["pm", "use", to]);
        let converted = project.read(file);
        assert!(converted.contains(&address), "{to}:\n{converted}");
        project.nub(&["install", "--frozen-lockfile"]);
        let asked = registry.asked();
        let archive = "/download/moved/1.0.0".to_string();
        assert!(asked.contains(&archive), "{to}: {asked:?}");
    }
}

/// Which version of a package sits at the top of a hoisted tree can move with
/// the lockfile. An unchanged package is left as it is, build output included,
/// but only where it was before.
#[test]
fn a_hoisted_tree_relinked_after_a_version_moves_matches_a_fresh_one() {
    let one = |spec| Package {
        spec,
        dependencies: &["dep@1.0.0"],
        ..Default::default()
    };
    let two = |spec| Package {
        spec,
        dependencies: &["dep@2.0.0"],
        ..Default::default()
    };
    let leaf = |spec| Package {
        spec,
        ..Default::default()
    };
    let packages = [
        one("a@1.0.0"),
        one("b@1.0.0"),
        two("c@1.0.0"),
        two("d@1.0.0"),
        two("e@1.0.0"),
        Package {
            builds: true,
            ..leaf("dep@1.0.0")
        },
        leaf("dep@2.0.0"),
        leaf("still@1.0.0"),
    ];
    let registry = Registry::start(&packages);
    let lock = |project: &Project, direct: &[&str]| {
        let manifest = json!({
            "name": "app", "version": "1.0.0", "private": true,
            "dependencies": ranges(direct), "allowScripts": { "dep": true },
        });
        project.write("package.json", &manifest.to_string());
        let locked: Vec<&str> = packages
            .iter()
            .map(|p| p.spec)
            .filter(|spec| direct.contains(spec) || spec.starts_with("dep@"))
            .collect();
        let lockfile = registry.lockfile(LockfileKind::Yarn, &[], &locked);
        project.write("yarn.lock", &lockfile);
        project.nub(&["install", "--frozen-lockfile", "--node-linker", "hoisted"]);
    };
    // `dep@1.0.0` has the top with `c`'s copy nested, then the other way round.
    let before = ["a@1.0.0", "b@1.0.0", "c@1.0.0", "still@1.0.0"];
    let after = ["b@1.0.0", "c@1.0.0", "d@1.0.0", "e@1.0.0", "still@1.0.0"];

    let project = registry.project();
    lock(&project, &before);
    assert_eq!(project.tree()["/dep"], "1.0.0");
    assert_eq!(project.tree()["/c/dep"], "2.0.0");
    let built = |at: &str| project.dir.join("node_modules").join(at).join("built");
    assert!(built("dep").exists(), "the build must be allowed to run");
    std::fs::write(built("still"), "").unwrap();

    lock(&project, &after);
    let fresh = registry.project();
    lock(&fresh, &after);
    assert_eq!(fresh.tree()["/dep"], "2.0.0");
    assert_eq!(project.tree(), fresh.tree());
    assert!(
        built("still").exists(),
        "an unmoved package must be left alone"
    );
    assert!(
        built("b/node_modules/dep").exists(),
        "a moved package must be built where it is now"
    );
}

/// In a hoisted tree a development-only version can hold the top slot while
/// the production one is nested, or be nested itself.
#[test]
fn a_hoisted_prod_prune_removes_every_development_version() {
    let uses = |spec, dep| Package {
        spec,
        dependencies: dep,
        source: "module.exports = require('dep/package.json').version;",
        ..Default::default()
    };
    let packages = [
        uses("prod@1.0.0", &["dep@1.0.0"]),
        uses("dev-a@1.0.0", &["dep@2.0.0"]),
        uses("dev-b@1.0.0", &["dep@2.0.0"]),
        Package {
            spec: "dep@1.0.0",
            ..Default::default()
        },
        Package {
            spec: "dep@2.0.0",
            ..Default::default()
        },
    ];
    let registry = Registry::start(&packages);
    let specs: Vec<&str> = packages.iter().map(|p| p.spec).collect();
    let project = registry.yarn_project(
        json!({
            "name": "app", "version": "1.0.0", "private": true,
            "dependencies": { "prod": "1.0.0" },
            "devDependencies": { "dev-a": "1.0.0", "dev-b": "1.0.0" },
        }),
        &specs,
    );
    // A production install records no state of its own.
    project.nub(&[
        "install",
        "--prod",
        "--frozen-lockfile",
        "--node-linker",
        "hoisted",
    ]);
    project.nub(&["prune", "--prod"]);
    assert_eq!(project.load("prod"), "1.0.0");
    project.nub(&["install", "--frozen-lockfile", "--node-linker", "hoisted"]);
    assert_eq!(
        project.tree()["/dep"],
        "2.0.0",
        "the dev version must win the top"
    );
    assert_eq!(project.tree()["/prod/dep"], "1.0.0");
    project.nub(&["prune", "--prod"]);
    let tree = project.tree();
    assert!(
        tree.iter()
            .all(|(at, version)| !at.ends_with("/dep") || version == "1.0.0"),
        "dep@2.0.0 must be gone: {tree:?}"
    );
    assert!(tree.keys().all(|at| !at.starts_with("/dev-")), "{tree:?}");
    assert_eq!(project.load("prod"), "1.0.0");
}

/// A member imports a sibling member by its version, and a dependency of the
/// member needs a registry package of that name. npm's tree serves the member
/// from the root's link to the sibling and nests the registry copy under the
/// dependency, since a copy nearer the member would shadow the link. The
/// hoisted linker installs that tree from npm's lockfile, from a fresh
/// resolve, and from the lockfile that resolve writes.
#[test]
fn a_hoisted_npm_workspace_serves_each_import_the_copy_npm_s_tree_gives_it() {
    const ODD: &str = "module.exports = require('number') + ' at ' + \
        require.resolve('number').split(require('path').sep).join('/');";
    let number = |spec: &'static str| Package {
        spec,
        source: "module.exports = require('./package.json').version;",
        ..Default::default()
    };
    let odd = |spec: &'static str, dependencies: &'static [&'static str]| Package {
        spec,
        dependencies,
        source: ODD,
        ..Default::default()
    };
    let registry = Registry::start(&[
        number("number@4.0.0"),
        number("number@6.0.0"),
        odd("odd@2.0.0", &["number@4.0.0"]),
        odd("odd@3.0.1", &["number@6.0.0"]),
    ]);
    let workspace = || {
        let project = registry.project();
        let npmrc = std::fs::read_to_string(project.dir.join(".npmrc")).unwrap();
        project.write(".npmrc", &format!("{npmrc}node-linker=hoisted\n"));
        project.write(
            "package.json",
            &json!({
                "name": "root", "version": "1.0.0", "workspaces": ["packages/*"],
                "dependencies": { "odd": "3.0.1" }, "packageManager": "npm@11.6.2",
            })
            .to_string(),
        );
        for (member, manifest) in [
            ("number", json!({ "name": "number", "version": "99.0.0" })),
            (
                "a",
                json!({
                    "name": "a", "version": "1.0.0",
                    "dependencies": { "number": "99.0.0", "odd": "2.0.0" },
                }),
            ),
        ] {
            std::fs::create_dir_all(project.dir.join("packages").join(member)).unwrap();
            project.write(
                &format!("packages/{member}/package.json"),
                &manifest.to_string(),
            );
        }
        project.write("packages/number/index.js", "module.exports = 'member';");
        project
    };
    let registry_entry = |spec: &str, dependencies: &[&str]| {
        let (name, version) = split(spec);
        json!({
            "version": version,
            "resolved": format!("{}{name}/-/{name}-{version}.tgz", registry.url),
            "integrity": registry.integrity[spec],
            "dependencies": ranges(dependencies),
        })
    };
    // As npm 11 writes it for this workspace.
    let npm_lock = json!({
        "name": "root", "version": "1.0.0", "lockfileVersion": 3, "requires": true,
        "packages": {
            "": {
                "name": "root", "version": "1.0.0", "workspaces": ["packages/*"],
                "dependencies": { "odd": "3.0.1" },
            },
            "node_modules/a": { "resolved": "packages/a", "link": true },
            "node_modules/number": { "resolved": "packages/number", "link": true },
            "node_modules/odd": registry_entry("odd@3.0.1", &["number@6.0.0"]),
            "node_modules/odd/node_modules/number": registry_entry("number@6.0.0", &[]),
            "packages/a": {
                "version": "1.0.0",
                "dependencies": { "number": "99.0.0", "odd": "2.0.0" },
            },
            "packages/a/node_modules/odd": registry_entry("odd@2.0.0", &["number@4.0.0"]),
            "packages/a/node_modules/odd/node_modules/number": registry_entry("number@4.0.0", &[]),
            "packages/number": { "version": "99.0.0" },
        },
    });
    // Every entry npm's lockfile records, with its version.
    let paths = |lock: &Value| -> BTreeMap<String, String> {
        lock["packages"]
            .as_object()
            .unwrap()
            .iter()
            .map(|(at, entry)| {
                let held = entry["version"].as_str().or(entry["resolved"].as_str());
                (at.clone(), held.unwrap_or_default().to_string())
            })
            .collect()
    };
    let imports = |project: &Project, case: &str| {
        let root = project.load("odd");
        assert!(
            root.starts_with("6.0.0 at ")
                && root.ends_with("/node_modules/odd/node_modules/number/index.js")
                && !root.contains("/packages/"),
            "{case}: odd@3.0.1's import from the root: {root}"
        );
        let a = Project {
            dir: project.dir.join("packages/a"),
            home: project.home.clone(),
        };
        let nested = a.load("odd");
        assert!(
            nested.starts_with("4.0.0 at ")
                && nested.ends_with("/packages/a/node_modules/odd/node_modules/number/index.js"),
            "{case}: odd@2.0.0's import from a: {nested}"
        );
        assert_eq!(
            a.load("number"),
            "member",
            "{case}: a's import of the member"
        );
        assert_eq!(project.load("number"), "member", "{case}: the root's link");
        assert!(
            project.dir.join("node_modules/a/package.json").exists(),
            "{case}: the root links every member"
        );
    };

    let from_npm = workspace();
    from_npm.write("package-lock.json", &npm_lock.to_string());
    from_npm.nub(&["install", "--frozen-lockfile"]);
    imports(&from_npm, "npm's lockfile");

    for lockfile in NPM_LOCKFILES {
        let fresh = workspace();
        fresh.name_npm_lockfile(lockfile);
        fresh.nub(&["install", "--no-frozen-lockfile"]);
        imports(&fresh, &format!("a fresh resolve writing {lockfile}"));
        let written: Value =
            serde_json::from_str(&std::fs::read_to_string(fresh.dir.join(lockfile)).unwrap())
                .unwrap();
        assert_eq!(paths(&written), paths(&npm_lock), "the {lockfile} written");
        for modules in ["node_modules", "packages/a/node_modules"] {
            std::fs::remove_dir_all(fresh.dir.join(modules)).unwrap();
        }
        fresh.nub(&["install", "--frozen-lockfile"]);
        imports(&fresh, &format!("the {lockfile} written"));
    }
}

/// npm's lockfile records the range a member declares, whatever version an
/// override gives it. An older Nub wrote the override's version there, which
/// `npm ci` accepts: a frozen install takes it as well, and a plain one writes
/// what the member declares.
#[test]
fn a_member_s_overridden_dependency_is_recorded_as_the_member_declares_it() {
    let package = |spec: &'static str| Package {
        spec,
        source: "module.exports = require('./package.json').version;",
        ..Default::default()
    };
    let registry = Registry::start(&[package("number@6.0.0"), package("number@7.0.0")]);
    let project = registry.project();
    project.write(
        "package.json",
        &json!({
            "name": "root", "version": "1.0.0", "workspaces": ["packages/*"],
            "overrides": { "number": "7.0.0" }, "packageManager": "npm@11.6.2",
        })
        .to_string(),
    );
    std::fs::create_dir_all(project.dir.join("packages/a")).unwrap();
    project.write(
        "packages/a/package.json",
        &json!({ "name": "a", "version": "1.0.0", "dependencies": { "number": "^6.0.0" } })
            .to_string(),
    );
    project.write("packages/a/index.js", "module.exports = require('number');");
    let locked = || std::fs::read_to_string(project.dir.join("package-lock.json")).unwrap();
    project.nub(&["install", "--no-frozen-lockfile"]);
    let declared = locked();
    let range = r#""number": "^6.0.0""#;
    assert_eq!(declared.matches(range).count(), 1, "{declared}");

    let older = declared.replace(range, r#""number": "7.0.0""#);
    project.write("package-lock.json", &older);
    project.nub(&["install", "--frozen-lockfile"]);
    assert_eq!(locked(), older);
    assert_eq!(project.load("./packages/a"), "7.0.0");
    project.nub(&["install", "--no-frozen-lockfile"]);
    assert_eq!(locked(), declared);
}

/// npm's tree holds one version in several directories when a shallower slot
/// holds another, and serves two peer variants of one version from one
/// directory. The hoisted linker builds every directory it places once, on
/// install and on rebuild, as npm does.
#[test]
fn a_hoisted_npm_tree_builds_each_directory_it_places_once() {
    const COUNT: &str = "require('fs').appendFileSync('runs', 'run\\n');";
    let leaf = |spec: &'static str| Package {
        spec,
        ..Default::default()
    };
    let builds = |spec: &'static str| Package {
        spec,
        postinstall: COUNT,
        ..Default::default()
    };
    let needs = |spec: &'static str, dependencies: &'static [&'static str]| Package {
        spec,
        dependencies,
        ..Default::default()
    };
    let registry = Registry::start(&[
        Package {
            manifest: r#"{ "peerDependencies": { "peer": "^1.0.0" } }"#,
            ..builds("pv@1.0.0")
        },
        leaf("peer@1.0.0"),
        leaf("peer@1.1.0"),
        // A peer variant of `pv` of its own, served from the top `pv`.
        needs("q@1.0.0", &["pv@1.0.0", "peer@1.1.0"]),
        builds("bd@1.0.0"),
        builds("bd@2.0.0"),
        needs("r@1.0.0", &["bd@1.0.0"]),
        needs("s@1.0.0", &["bd@1.0.0"]),
    ]);
    let project = registry.project();
    let npmrc = std::fs::read_to_string(project.dir.join(".npmrc")).unwrap();
    project.write(".npmrc", &format!("{npmrc}node-linker=hoisted\n"));
    project.write(
        "package.json",
        &json!({
            "name": "root", "version": "1.0.0", "packageManager": "npm@11.6.2",
            "dependencies": {
                "pv": "1.0.0", "peer": "1.0.0", "q": "1.0.0",
                "bd": "2.0.0", "r": "1.0.0", "s": "1.0.0",
            },
            "allowScripts": { "pv": true, "bd": true },
        })
        .to_string(),
    );
    let sites = ["pv", "bd", "r/node_modules/bd", "s/node_modules/bd"];
    let runs = || {
        sites.map(|at| {
            let runs = project.dir.join("node_modules").join(at).join("runs");
            std::fs::read_to_string(runs).map_or(0, |runs| runs.lines().count())
        })
    };

    project.nub(&["install"]);
    let tree = project.tree();
    assert!(!tree.contains_key("/q/pv"), "one pv serves both: {tree:?}");
    assert_eq!(runs(), [1; 4], "builds after install, at {sites:?}");
    project.nub(&["rebuild"]);
    assert_eq!(runs(), [2; 4], "builds after rebuild, at {sites:?}");
}

/// npm installs one version at two places when a shallower slot holds another,
/// and each copy resolves a dependency from where it sits; npm's lockfile
/// records a dependency's range, not which copy it resolves to. Here the
/// production copy of `x@1.0.0` resolves `y` to the top `y@1.0.0`, which only
/// a dev dependency declares, and the dev copy to its neighbour `y@1.1.0`.
/// `npm ci --omit=dev` keeps the top `y`, and so does `--prod`.
#[test]
fn a_hoisted_prod_install_keeps_what_a_production_copy_resolves_to() {
    const X: &str = "try { module.exports = require('y/package.json').version; } \
        catch { module.exports = 'missing'; }";
    let leaf = |spec: &'static str| Package {
        spec,
        ..Default::default()
    };
    let needs = |spec: &'static str, dependencies: &'static [&'static str]| Package {
        spec,
        dependencies,
        source: "module.exports = require('x');",
        ..Default::default()
    };
    let registry = Registry::start(&[
        Package {
            spec: "x@1.0.0",
            manifest: r#"{ "dependencies": { "y": "^1.0.0" } }"#,
            source: X,
            ..Default::default()
        },
        leaf("x@2.0.0"),
        leaf("y@1.0.0"),
        leaf("y@1.1.0"),
        needs("p@1.0.0", &["x@1.0.0"]),
        needs("c@1.0.0", &["y@1.0.0"]),
        needs("d@1.0.0", &["x@1.0.0", "y@1.1.0"]),
    ]);
    let entry = |spec: &str, dependencies: Value, dev: bool| {
        let (name, version) = split(spec);
        let mut entry = json!({
            "version": version,
            "resolved": format!("{}{name}/-/{name}-{version}.tgz", registry.url),
            "integrity": registry.integrity[spec],
            "dependencies": dependencies,
        });
        if dev {
            entry["dev"] = true.into();
        }
        entry
    };
    let x = || json!({ "y": "^1.0.0" });
    // As npm 11 writes it.
    let npm_lock = json!({
        "name": "app", "version": "1.0.0", "lockfileVersion": 3, "requires": true,
        "packages": {
            "": {
                "name": "app", "version": "1.0.0",
                "dependencies": { "p": "1.0.0", "x": "2.0.0" },
                "devDependencies": { "c": "1.0.0", "d": "1.0.0" },
            },
            "node_modules/c": entry("c@1.0.0", json!({ "y": "1.0.0" }), true),
            "node_modules/d": entry("d@1.0.0", json!({ "x": "1.0.0", "y": "1.1.0" }), true),
            "node_modules/d/node_modules/x": entry("x@1.0.0", x(), true),
            "node_modules/d/node_modules/y": entry("y@1.1.0", json!({}), true),
            "node_modules/p": entry("p@1.0.0", json!({ "x": "1.0.0" }), false),
            "node_modules/p/node_modules/x": entry("x@1.0.0", x(), false),
            "node_modules/x": entry("x@2.0.0", json!({}), false),
            "node_modules/y": entry("y@1.0.0", json!({}), false),
        },
    });
    let install = |args: &[&str]| {
        let project = registry.project();
        let npmrc = std::fs::read_to_string(project.dir.join(".npmrc")).unwrap();
        project.write(".npmrc", &format!("{npmrc}node-linker=hoisted\n"));
        project.write("package.json", &npm_lock["packages"][""].to_string());
        project.write("package-lock.json", &npm_lock.to_string());
        project.nub(&[&["install", "--frozen-lockfile"][..], args].concat());
        project
    };

    let prod = install(&["--prod"]);
    assert_eq!(prod.load("p"), "1.0.0", "--prod: p's x resolves y");
    assert!(!prod.dir.join("node_modules/d").exists(), "--prod: no d");
    let all = install(&[]);
    assert_eq!(all.load("p"), "1.0.0", "p's x resolves y");
    assert_eq!(all.load("d"), "1.1.0", "d's x resolves y");
}

/// The hoisted linker lays out npm's tree, which can hold a package that the graph
/// lacks. Here `s@3.0.0` is locked beside `r`, for `r`'s peer and for an optional
/// dependency. Without that dependency the graph has the project's own `s@1.0.0`
/// alone. The tree keeps `s@3.0.0`, as npm does.
#[test]
fn a_fresh_hoisted_install_keeps_what_only_npm_s_tree_reaches() {
    let leaf = |spec: &'static str| Package {
        spec,
        ..Default::default()
    };
    let registry = Registry::start(&[
        Package {
            spec: "p@1.0.0",
            dependencies: &["q@3.0.0"],
            source: "module.exports = require('q');",
            ..Default::default()
        },
        Package {
            spec: "q@1.0.0",
            dependencies: &["s@3.0.0"],
            ..Default::default()
        },
        Package {
            spec: "q@3.0.0",
            dependencies: &["r@2.0.0"],
            source: "module.exports = require('r');",
            ..Default::default()
        },
        leaf("r@1.0.0"),
        Package {
            spec: "r@2.0.0",
            optional: &["q@1.0.0"],
            peers: &["s@^3.0.0"],
            source: "module.exports = require('s/package.json').version;",
            ..Default::default()
        },
        leaf("s@1.0.0"),
        leaf("s@3.0.0"),
    ]);
    let project = registry.project();
    project.write(
        "package.json",
        r#"{ "name": "root", "version": "1.0.0", "packageManager": "npm@11.6.2", "workspaces": ["packages/app"] }"#,
    );
    project.write(
        "packages/app/package.json",
        r#"{ "name": "app", "version": "1.0.0", "dependencies": { "p": "1.0.0" }, "optionalDependencies": { "r": "1.0.0" }, "devDependencies": { "s": "1.0.0" } }"#,
    );
    project.nub(&[
        "install",
        "--no-optional",
        "--node-linker=hoisted",
        "--no-frozen-lockfile",
    ]);
    assert_eq!(project.load("p"), "3.0.0", "the `s` that `r` resolves");
    let tree = project.tree();
    assert!(!tree.contains_key("/q/q"), "an optional package: {tree:?}");
}

/// npm installs `s@7.0.0` under `a` and under `b`, and each copy resolves its
/// `r` from where it sits: `a`'s copy to `a`'s own `r@6.3.0`, `b`'s to the
/// `r@6.2.2` npm nests beside it. The graph keeps the edges of the copy it
/// reads first, so no edge reaches `r@6.2.2`; the install still keeps it, or
/// `b`'s copy falls through to the root's `r@5.0.1`.
#[test]
fn a_hoisted_install_keeps_a_version_only_a_later_copy_resolves_to() {
    const S: &str = "module.exports = require('r/package.json').version;";
    let leaf = |spec: &'static str| Package {
        spec,
        ..Default::default()
    };
    let needs = |spec: &'static str, dependencies: &'static [&'static str]| Package {
        spec,
        dependencies,
        source: "module.exports = require('s');",
        ..Default::default()
    };
    let registry = Registry::start(&[
        leaf("r@5.0.1"),
        leaf("r@6.2.2"),
        leaf("r@6.3.0"),
        Package {
            spec: "s@6.0.0",
            dependencies: &["r@5.0.1"],
            source: S,
            ..Default::default()
        },
        Package {
            spec: "s@7.0.0",
            manifest: r#"{ "dependencies": { "r": "^6.2.2" } }"#,
            source: S,
            ..Default::default()
        },
        needs("a@1.0.0", &["s@7.0.0", "r@6.3.0"]),
        needs("b@1.0.0", &["s@7.0.0"]),
    ]);
    let entry = |spec: &str, dependencies: Value| {
        let (name, version) = split(spec);
        json!({
            "version": version,
            "resolved": format!("{}{name}/-/{name}-{version}.tgz", registry.url),
            "integrity": registry.integrity[spec],
            "dependencies": dependencies,
        })
    };
    let s7 = || json!({ "r": "^6.2.2" });
    // As npm 11 writes it.
    let npm_lock = json!({
        "name": "app", "version": "1.0.0", "lockfileVersion": 3, "requires": true,
        "packages": {
            "": {
                "name": "app", "version": "1.0.0",
                "dependencies": { "a": "1.0.0", "b": "1.0.0", "s": "6.0.0" },
            },
            "node_modules/a": entry("a@1.0.0", json!({ "r": "6.3.0", "s": "7.0.0" })),
            "node_modules/a/node_modules/r": entry("r@6.3.0", json!({})),
            "node_modules/a/node_modules/s": entry("s@7.0.0", s7()),
            "node_modules/b": entry("b@1.0.0", json!({ "s": "7.0.0" })),
            "node_modules/b/node_modules/r": entry("r@6.2.2", json!({})),
            "node_modules/b/node_modules/s": entry("s@7.0.0", s7()),
            "node_modules/r": entry("r@5.0.1", json!({})),
            "node_modules/s": entry("s@6.0.0", json!({ "r": "5.0.1" })),
        },
    });
    let project = registry.project();
    let npmrc = std::fs::read_to_string(project.dir.join(".npmrc")).unwrap();
    project.write(".npmrc", &format!("{npmrc}node-linker=hoisted\n"));
    project.write("package.json", &npm_lock["packages"][""].to_string());
    project.write("package-lock.json", &npm_lock.to_string());
    project.nub(&["install", "--frozen-lockfile"]);

    assert_eq!(project.load("b"), "6.2.2", "b's copy of s resolves r");
    assert_eq!(project.load("a"), "6.3.0", "a's copy of s resolves r");
    assert_eq!(project.load("s"), "5.0.1", "the root's s resolves r");
}

/// Under per-project lockfiles a member's lockfile names only itself, and
/// `hoistingLimits: workspaces` keeps the member's packages in its own
/// `node_modules`.
#[test]
fn a_member_package_under_per_project_lockfiles_is_found_where_it_was_placed() {
    let registry = Registry::start(&[Package {
        spec: "built@1.0.0",
        builds: true,
        ..Default::default()
    }]);
    let project = registry.project();
    let npmrc = std::fs::read_to_string(project.dir.join(".npmrc")).unwrap();
    project.write(
        ".npmrc",
        &format!("{npmrc}node-linker=hoisted\nhoisting-limits=workspaces\nsharedWorkspaceLockfile=false\n"),
    );
    project.write(
        "package.json",
        &json!({
            "name": "root", "version": "1.0.0", "private": true,
            "workspaces": ["packages/*"], "allowScripts": { "built": true },
        })
        .to_string(),
    );
    std::fs::create_dir_all(project.dir.join("packages/app")).unwrap();
    project.write(
        "packages/app/package.json",
        &json!({ "name": "app", "version": "1.0.0", "dependencies": { "built": "1.0.0" } })
            .to_string(),
    );
    project.nub(&["install"]);
    let built = project.dir.join("packages/app/node_modules/built");
    assert!(
        built.join("built").exists(),
        "the build must run on install"
    );

    let member = Project {
        dir: project.dir.join("packages/app"),
        home: project.home.clone(),
    };
    std::fs::remove_file(built.join("built")).unwrap();
    member.nub(&["rebuild"]);
    assert!(
        built.join("built").exists(),
        "rebuild must build it where it is"
    );
    let licenses = member.nub(&["licenses", "list", "--long"]);
    assert!(
        licenses.contains("packages/app/node_modules/built"),
        "licenses must report where it is:\n{licenses}"
    );
    // The root's lockfile doesn't name the member's dependencies.
    project.nub(&["prune"]);
    assert!(
        built.join("package.json").exists(),
        "prune at the root must keep it"
    );
}

/// Under per-project lockfiles the root's lockfile doesn't name a member's
/// dependencies, while the root's store holds them.
#[test]
fn a_root_prune_under_per_project_lockfiles_keeps_the_members_packages() {
    let registry = Registry::start(&[
        Package {
            spec: "consumer@1.0.0",
            peers: &["provider@^1.0.0"],
            source: "module.exports = 'consumer ' + require('provider');",
            ..Default::default()
        },
        Package {
            spec: "provider@1.0.0",
            source: "module.exports = 'provider';",
            ..Default::default()
        },
    ]);
    let project = registry.project();
    let npmrc = std::fs::read_to_string(project.dir.join(".npmrc")).unwrap();
    project.write(".npmrc", &format!("{npmrc}sharedWorkspaceLockfile=false\n"));
    project.write(
        "package.json",
        &json!({ "name": "root", "version": "1.0.0", "private": true, "workspaces": ["packages/*"] })
            .to_string(),
    );
    std::fs::create_dir_all(project.dir.join("packages/app")).unwrap();
    project.write(
        "packages/app/package.json",
        &json!({
            "name": "app", "version": "1.0.0",
            "dependencies": { "consumer": "1.0.0", "provider": "1.0.0" },
        })
        .to_string(),
    );
    project.nub(&["install"]);
    let member = Project {
        dir: project.dir.join("packages/app"),
        home: project.home.clone(),
    };
    assert_eq!(member.load("consumer"), "consumer provider");

    project.nub(&["prune"]);
    assert_eq!(member.load("consumer"), "consumer provider");

    let lockfile = std::fs::read_dir(&member.dir)
        .unwrap()
        .flatten()
        .map(|entry| entry.path())
        .find(|path| {
            path.extension()
                .is_some_and(|ext| ext == "yaml" || ext == "json" || ext == "lock")
                && path.file_name().is_some_and(|name| name != "package.json")
        })
        .expect("the member's lockfile");
    std::fs::remove_file(&lockfile).unwrap();
    let stderr = project.nub_fails(&["prune"]);
    assert!(
        stderr.contains("packages/app"),
        "prune must name the member:\n{stderr}"
    );
    assert_eq!(member.load("consumer"), "consumer provider");
}

/// A root that has only a `pnpm-workspace.yaml` is in no project's lockfile, but its
/// `node_modules` holds what the projects hoist there.
#[test]
fn a_root_prune_sweeps_a_root_without_a_manifest() {
    let registry = Registry::start(&["dev@1.0.0", "prod@1.0.0"].map(|spec| Package {
        spec,
        ..Default::default()
    }));
    let project = registry.project();
    let npmrc = std::fs::read_to_string(project.dir.join(".npmrc")).unwrap();
    project.write(".npmrc", &format!("{npmrc}public-hoist-pattern[]=*\n"));
    project.write(
        "pnpm-workspace.yaml",
        "packages: [packages/*]\nsharedWorkspaceLockfile: false\n",
    );
    std::fs::create_dir_all(project.dir.join("packages/app")).unwrap();
    let manifest = json!({ "name": "app", "version": "1.0.0",
        "dependencies": { "prod": "1.0.0" }, "devDependencies": { "dev": "1.0.0" } });
    project.write("packages/app/package.json", &manifest.to_string());
    let hoisted = || {
        ["dev", "prod"].map(|name| {
            let link = project.dir.join("node_modules").join(name);
            link.symlink_metadata().is_ok()
        })
    };
    project.nub(&["install"]);
    let locked = |dir: &str| project.dir.join(dir).join("pnpm-lock.yaml").exists();
    assert_eq!([locked("."), locked("packages/app")], [false, true]);
    assert_eq!(hoisted(), [true, true]);
    project.nub(&["-r", "prune", "--prod"]);
    assert_eq!(hoisted(), [false, true]);
}

/// A lockfile can name an importer anywhere, and `prune` only sweeps the
/// `node_modules` of the project and its workspace members.
#[test]
fn prune_leaves_a_lockfile_importer_outside_the_workspace_alone() {
    let registry = Registry::start(&[]);
    let project = registry.project();
    project.write(
        "package.json",
        &json!({ "name": "root", "version": "1.0.0" }).to_string(),
    );
    project.write(
        "pnpm-lock.yaml",
        "lockfileVersion: '9.0'\n\nimporters:\n\n  .: {}\n\n  ../outside: {}\n",
    );
    std::fs::create_dir_all(project.dir.join("node_modules")).unwrap();
    let stray = project.dir.join("../outside/node_modules/stray");
    std::fs::create_dir_all(&stray).unwrap();
    std::fs::write(
        stray.join("package.json"),
        r#"{"name":"stray","version":"1.0.0"}"#,
    )
    .unwrap();
    project.nub(&["prune"]);
    assert!(
        stray.join("package.json").exists(),
        "prune must not sweep ../outside"
    );
}

/// A `--filter` install under per-project lockfiles writes no lockfile for a
/// member it leaves out, and links nothing for it. A `--prod` one writes no
/// install state either.
#[test]
fn a_root_prune_after_a_filtered_install_passes_a_member_it_left_out() {
    let registry = Registry::start(&[Package {
        spec: "dep@1.0.0",
        source: "module.exports = 'dep';",
        ..Default::default()
    }]);
    for filter in [
        &["--filter", "root", "--filter", "app"][..],
        &["--prod", "--filter", "root", "--filter", "app"],
    ] {
        let project = registry.project();
        let npmrc = std::fs::read_to_string(project.dir.join(".npmrc")).unwrap();
        project.write(".npmrc", &format!("{npmrc}sharedWorkspaceLockfile=false\n"));
        project.write(
        "package.json",
        &json!({ "name": "root", "version": "1.0.0", "private": true, "workspaces": ["packages/*"] })
            .to_string(),
    );
        for member in ["app", "other"] {
            std::fs::create_dir_all(project.dir.join("packages").join(member)).unwrap();
            project.write(
                &format!("packages/{member}/package.json"),
                &json!({ "name": member, "version": "1.0.0", "dependencies": { "dep": "1.0.0" } })
                    .to_string(),
            );
        }
        project.nub(&[&["install"][..], filter].concat());
        assert!(!project.dir.join("packages/other/node_modules").exists());
        let app = Project {
            dir: project.dir.join("packages/app"),
            home: project.home.clone(),
        };
        assert_eq!(app.load("dep"), "dep");

        project.nub(&["prune"]);
        assert_eq!(app.load("dep"), "dep", "{filter:?}");
        project.nub(&["rebuild"]);

        // An older version recorded a filtered selection in the install state.
        std::fs::remove_file(
            project
                .dir
                .join("node_modules/.store/.nub-state/linked-importers.json"),
        )
        .unwrap();
        if !filter.contains(&"--prod") {
            project.nub(&["prune"]);
            project.nub(&["rebuild"]);
            assert_eq!(app.load("dep"), "dep");
        }
    }
}

/// The isolated layout keeps a removed package in the virtual store for days,
/// so a command left in `.bin` still ran it.
#[test]
fn a_command_leaves_the_project_with_its_package() {
    let registry = Registry::start(&[
        Package {
            spec: "tool@1.0.0",
            bin: &["tool", "dropped", "shared"],
            source: "#!/usr/bin/env node\nconsole.log('tool 1');",
            ..Default::default()
        },
        Package {
            spec: "tool@2.0.0",
            bin: &["tool", "shared"],
            source: "#!/usr/bin/env node\nconsole.log('tool 2');",
            ..Default::default()
        },
        Package {
            spec: "other@1.0.0",
            bin: &["other", "shared"],
            source: "#!/usr/bin/env node\nconsole.log('other');",
            ..Default::default()
        },
        Package {
            spec: "dev@1.0.0",
            bin: &["dev"],
            source: "#!/usr/bin/env node\nconsole.log('dev');",
            ..Default::default()
        },
    ]);
    for linker in ["isolated", "hoisted"] {
        let project = registry.project();
        let npmrc = std::fs::read_to_string(project.dir.join(".npmrc")).unwrap();
        project.write(".npmrc", &format!("{npmrc}node-linker={linker}\n"));
        let root = |tool: &str| {
            json!({
                "name": "root", "version": "1.0.0", "private": true,
                "workspaces": ["packages/*"],
                "dependencies": { "tool": tool, "other": "1.0.0" },
                "devDependencies": { "dev": "1.0.0" },
            })
            .to_string()
        };
        project.write("package.json", &root("1.0.0"));
        std::fs::create_dir_all(project.dir.join("packages/member")).unwrap();
        // A hoisted tree would put the member's own dependency in the root.
        let member_deps = match linker {
            "isolated" => json!({ "tool": "1.0.0" }),
            _ => json!({}),
        };
        project.write(
            "packages/member/package.json",
            &json!({ "name": "member", "version": "1.0.0", "dependencies": member_deps })
                .to_string(),
        );
        let member = Project {
            dir: project.dir.join("packages/member"),
            home: project.home.clone(),
        };
        project.nub_shared_store(&["install"]);
        let installed = ["dev", "dropped", "other", "shared", "tool"];
        assert_eq!(project.commands(), installed, "{linker}");
        assert_eq!(
            project.nub(&["exec", "shared"]).trim(),
            "tool 1",
            "{linker}"
        );

        project.write("package.json", &root("2.0.0"));
        project.nub_shared_store(&["install", "--filter", "root"]);
        assert_eq!(
            project.commands(),
            ["dev", "other", "shared", "tool"],
            "{linker}"
        );
        if linker == "isolated" {
            // Not selected, and still on the old version.
            assert_eq!(member.commands(), ["dropped", "shared", "tool"]);
        }

        project.nub_shared_store(&["remove", "-w", "tool"]);
        assert_eq!(project.commands(), ["dev", "other", "shared"], "{linker}");
        assert_eq!(project.nub(&["exec", "shared"]).trim(), "other", "{linker}");

        project.nub_shared_store(&["prune", "--prod"]);
        assert_eq!(project.commands(), ["other", "shared"], "{linker}");
    }
}

/// A hoisted tree puts every member's packages in the root `node_modules`, so
/// an install that links part of the workspace hoists every member the last
/// install linked, as pnpm does, and a member it leaves out keeps its packages.
/// An isolated install links only what it was asked for.
#[test]
fn a_filtered_hoisted_install_keeps_the_packages_of_a_member_it_left_out() {
    let registry = Registry::start(&[
        Package {
            spec: "odd@1.0.0",
            source: "module.exports = 'odd';",
            ..Default::default()
        },
        Package {
            spec: "even@1.0.0",
            source: "module.exports = 'even';",
            ..Default::default()
        },
        Package {
            spec: "even@2.0.0",
            source: "module.exports = 'even2';",
            ..Default::default()
        },
        Package {
            spec: "extra@1.0.0",
            source: "module.exports = 'extra';",
            ..Default::default()
        },
        Package {
            spec: "lone@1.0.0",
            source: "module.exports = 'lone';",
            ..Default::default()
        },
    ]);
    for (linker, shared) in [
        ("hoisted", true),
        ("hoisted", false),
        ("isolated", true),
        ("isolated", false),
    ] {
        let case = format!("{linker}, sharedWorkspaceLockfile={shared}");
        let project = registry.project();
        let npmrc = std::fs::read_to_string(project.dir.join(".npmrc")).unwrap();
        let settings = format!("{npmrc}node-linker={linker}\nsharedWorkspaceLockfile={shared}\n");
        project.write(".npmrc", &settings);
        project.write(
            "package.json",
            &json!({ "name": "root", "version": "1.0.0", "private": true, "workspaces": ["packages/*"] })
                .to_string(),
        );
        for (member, dep) in [("a", "odd"), ("b", "even")] {
            std::fs::create_dir_all(project.dir.join("packages").join(member)).unwrap();
            project.write(
                &format!("packages/{member}/package.json"),
                &json!({ "name": member, "version": "1.0.0", "dependencies": { dep: "1.0.0" } })
                    .to_string(),
            );
        }
        project.nub(&["install"]);
        let b = Project {
            dir: project.dir.join("packages/b"),
            home: project.home.clone(),
        };
        assert_eq!(b.load("even"), "even", "{case}");
        // An isolated install leaves a member it didn't select alone.
        let b_modules = b.dir.join("node_modules");
        if linker == "isolated" {
            std::fs::remove_dir_all(&b_modules).unwrap();
        }

        project.write(
            "packages/a/package.json",
            &json!({ "name": "a", "version": "1.0.0", "dependencies": { "odd": "1.0.0", "extra": "1.0.0" } })
                .to_string(),
        );
        // b moves to a new version, and c joins after the last install.
        project.write(
            "packages/b/package.json",
            &json!({ "name": "b", "version": "1.0.0", "dependencies": { "even": "2.0.0" } })
                .to_string(),
        );
        std::fs::create_dir_all(project.dir.join("packages/c")).unwrap();
        project.write(
            "packages/c/package.json",
            &json!({ "name": "c", "version": "1.0.0", "dependencies": { "lone": "1.0.0" } })
                .to_string(),
        );
        let lone_linked = || {
            project.dir.join("node_modules/lone").exists()
                || project.dir.join("packages/c/node_modules/lone").exists()
        };
        project.nub(&[
            "install",
            "--no-frozen-lockfile",
            "--filter",
            "a",
            "--filter",
            "root",
        ]);
        let a = Project {
            dir: project.dir.join("packages/a"),
            home: project.home.clone(),
        };
        assert_eq!(a.load("extra"), "extra", "{case}");
        assert!(!lone_linked(), "{case}: c was never linked");
        if linker == "hoisted" {
            assert_eq!(b.load("even"), "even2", "{case}: b must keep its package");
            // b's lockfile records the version linked for it.
            project.nub(&["prune"]);
            assert_eq!(
                b.load("even"),
                "even2",
                "{case}: prune must keep b's package"
            );
        }

        // An install of the root alone links the members the same way.
        project.write(".npmrc", &format!("{settings}recursive-install=false\n"));
        project.write(
            "package.json",
            &json!({ "name": "root", "version": "1.0.0", "private": true, "workspaces": ["packages/*"], "dependencies": { "extra": "1.0.0" } })
                .to_string(),
        );
        project.nub(&["install", "--no-frozen-lockfile"]);
        assert_eq!(project.load("extra"), "extra", "{case}");
        assert!(!lone_linked(), "{case}: c was never linked");
        if linker == "hoisted" {
            assert_eq!(b.load("even"), "even2", "{case}: b must keep its package");
        } else {
            assert!(!b_modules.exists(), "{case}: b must be left alone");
            continue;
        }

        // A tree an older version linked, which recorded no coverage.
        project.write(".npmrc", &settings);
        project.nub(&["install", "--no-frozen-lockfile"]);
        let state = project.dir.join("node_modules/.store/.nub-state");
        std::fs::remove_file(state.join("linked-importers.json")).unwrap();
        for file in ["fresh.json", "state.json"] {
            let Ok(text) = std::fs::read_to_string(state.join(file)) else {
                continue;
            };
            let mut json: Value = serde_json::from_str(&text).unwrap();
            let fields = json.as_object_mut().unwrap();
            fields.retain(|key, _| !key.starts_with("workspace_selection"));
            std::fs::write(state.join(file), json.to_string()).unwrap();
        }
        project.write(
            "packages/a/package.json",
            &json!({ "name": "a", "version": "1.0.0", "dependencies": { "odd": "1.0.0" } })
                .to_string(),
        );
        project.nub(&[
            "install",
            "--no-frozen-lockfile",
            "--filter",
            "a",
            "--filter",
            "root",
        ]);
        assert_eq!(
            b.load("even"),
            "even2",
            "{case}: b must keep its package after an upgrade"
        );
    }
}

/// `typescript@7.1.1-rc` lists its platform bindings in both `dependencies` and
/// `optionalDependencies`, and one binding had no `7.1.1-rc` on the registry.
/// npm and pnpm treat a name in both maps as one optional edge and skip the
/// missing binding. Each package manager's lockfile records the binding that
/// resolved as optional, never the missing one, and installs again from itself
/// unchanged. The release-age window is on, as it was when this was reported.
#[test]
fn a_binding_in_both_dependency_maps_with_no_matching_version_is_skipped() {
    let registry = Registry::start(&[
        Package {
            spec: "tsc-like@1.0.0",
            dependencies: &["bind-here@1.0.0", "bind-missing@1.0.0"],
            optional: &["bind-here@1.0.0", "bind-missing@1.0.0"],
            source: "module.exports = require('bind-here');",
            ..Default::default()
        },
        Package {
            spec: "bind-here@1.0.0",
            source: "module.exports = 'bound';",
            ..Default::default()
        },
        Package {
            spec: "bind-missing@0.9.0",
            ..Default::default()
        },
        Package {
            spec: "bind-missing@1.1.0-beta",
            ..Default::default()
        },
    ]);
    for (manager, lockfile) in [
        (None, "nub.lock"),
        (Some("pnpm@10.0.0"), "pnpm-lock.yaml"),
        (Some("npm@10.0.0"), "package-lock.json"),
        (Some("bun@1.2.0"), "bun.lock"),
    ] {
        let project = registry.project();
        project.write(
            ".npmrc",
            &format!(
                "registry={}\nfetch-retries=0\nminimumReleaseAge=1440\n",
                registry.url
            ),
        );
        let mut manifest = json!({
            "name": "app", "version": "1.0.0", "private": true,
            "dependencies": { "tsc-like": "1.0.0" },
        });
        if let Some(manager) = manager {
            manifest["packageManager"] = manager.into();
        }
        project.write("package.json", &manifest.to_string());

        project.nub(&["install"]);
        assert_eq!(project.load("tsc-like"), "bound", "{lockfile}");
        let locked = std::fs::read_to_string(project.dir.join(lockfile)).unwrap();
        assert!(!locked.contains("bind-missing"), "{lockfile}:\n{locked}");
        assert!(
            locked.contains("optionalDependencies"),
            "{lockfile}:\n{locked}"
        );
        if lockfile == "package-lock.json" {
            let tsc = &serde_json::from_str::<Value>(&locked).unwrap()["packages"]["node_modules/tsc-like"];
            assert_eq!(tsc["optionalDependencies"], json!({ "bind-here": "1.0.0" }));
            assert!(tsc.get("dependencies").is_none(), "{locked}");
        }

        std::fs::remove_dir_all(project.dir.join("node_modules")).unwrap();
        project.nub(&["install", "--frozen-lockfile"]);
        assert_eq!(project.load("tsc-like"), "bound", "{lockfile}");
        project.nub(&["install", "--no-frozen-lockfile"]);
        assert_eq!(
            std::fs::read_to_string(project.dir.join(lockfile)).unwrap(),
            locked,
            "{lockfile} must not change on a second resolve"
        );
    }
}

/// The native bindings of `tool`, one for each platform, as esbuild has them. One of
/// them is this host's wherever the tests run.
const BINDINGS: [&str; 6] = [
    "@tool/darwin-arm64@1.0.0",
    "@tool/darwin-x64@1.0.0",
    "@tool/linux-arm64@1.0.0",
    "@tool/linux-x64@1.0.0",
    "@tool/win32-arm64@1.0.0",
    "@tool/win32-x64@1.0.0",
];

fn tool_and_bindings() -> Vec<Package> {
    let binding = |spec, os: &'static [&'static str], cpu: &'static [&'static str]| Package {
        spec,
        os,
        cpu,
        ..Default::default()
    };
    vec![
        Package {
            spec: "tool@1.0.0",
            optional: &BINDINGS,
            ..Default::default()
        },
        binding(BINDINGS[0], &["darwin"], &["arm64"]),
        binding(BINDINGS[1], &["darwin"], &["x64"]),
        binding(BINDINGS[2], &["linux"], &["arm64"]),
        binding(BINDINGS[3], &["linux"], &["x64"]),
        binding(BINDINGS[4], &["win32"], &["arm64"]),
        binding(BINDINGS[5], &["win32"], &["x64"]),
    ]
}

/// The one of [`BINDINGS`] that this host takes.
fn host_binding() -> String {
    let os = match std::env::consts::OS {
        "macos" => "darwin",
        "windows" => "win32",
        os => os,
    };
    let cpu = match std::env::consts::ARCH {
        "aarch64" => "arm64",
        "x86_64" => "x64",
        cpu => cpu,
    };
    format!("@tool/{os}-{cpu}@1.0.0")
}

/// Which of [`BINDINGS`] the project has installed, next to `tool` itself.
fn installed_bindings(project: &Project) -> Vec<&'static str> {
    assert!(project.entry("tool@1.0.0").exists(), "tool isn't installed");
    BINDINGS
        .into_iter()
        .filter(|spec| project.entry(&spec.replace('/', "+")).exists())
        .collect()
}

/// Which of [`BINDINGS`] an install downloaded.
fn downloaded_bindings(registry: &Registry) -> Vec<&'static str> {
    let asked = registry.asked.lock().unwrap();
    let archive = |spec: &str| format!("/{}", archive_path(split(spec).0, split(spec).1));
    BINDINGS
        .into_iter()
        .filter(|spec| asked.contains(&archive(spec)))
        .collect()
}

/// A Yarn 4 lockfile lists a package's platform bindings under `dependencies:`, marks them
/// in `dependenciesMeta:`, and has each one's platform as `conditions:`. An install links
/// transitive dependencies by version, and only the host's binding.
#[test]
fn a_yarn_berry_lockfile_links_transitive_deps_and_only_the_host_binding() {
    let mut packages = tool_and_bindings();
    packages.extend([
        Package {
            spec: "parent@1.0.0",
            dependencies: &["leaf@^1.0.0"],
            source: "module.exports = 'parent of ' + require('leaf');",
            ..Default::default()
        },
        Package {
            spec: "leaf@1.1.0",
            source: "module.exports = 'leaf';",
            ..Default::default()
        },
    ]);
    let registry = Registry::start(&packages);
    let project = registry.project();
    project.write(
        "package.json",
        r#"{"name":"app","private":true,"packageManager":"yarn@4.9.2","dependencies":{"parent":"1.0.0","tool":"1.0.0"}}"#,
    );
    project.write(".yarnrc.yml", "nodeLinker: node-modules\n");
    let mut lock = String::from("__metadata:\n  version: 8\n  cacheKey: 10c0\n\n");
    for pkg in &packages[1..=BINDINGS.len()] {
        let (name, version) = split(pkg.spec);
        lock.push_str(&format!(
            "\"{name}@npm:{version}\":\n  version: {version}\n  resolution: \"{name}@npm:{version}\"\n  conditions: os={} & cpu={}\n  languageName: node\n  linkType: hard\n\n",
            pkg.os[0], pkg.cpu[0]
        ));
    }
    lock.push_str(
        r#""app@workspace:.":
  version: 0.0.0-use.local
  resolution: "app@workspace:."
  dependencies:
    parent: "npm:1.0.0"
    tool: "npm:1.0.0"
  languageName: unknown
  linkType: soft

"leaf@npm:^1.0.0":
  version: 1.1.0
  resolution: "leaf@npm:1.1.0"
  languageName: node
  linkType: hard

"parent@npm:1.0.0":
  version: 1.0.0
  resolution: "parent@npm:1.0.0"
  dependencies:
    leaf: "npm:^1.0.0"
  languageName: node
  linkType: hard

"tool@npm:1.0.0":
  version: 1.0.0
  resolution: "tool@npm:1.0.0"
  dependencies:
"#,
    );
    for spec in BINDINGS {
        lock.push_str(&format!("    \"{}\": \"npm:1.0.0\"\n", split(spec).0));
    }
    lock.push_str("  dependenciesMeta:\n");
    for spec in BINDINGS {
        lock.push_str(&format!(
            "    \"{}\":\n      optional: true\n",
            split(spec).0
        ));
    }
    lock.push_str("  languageName: node\n  linkType: hard\n");
    project.write("yarn.lock", &lock);

    project.nub_outside_ci(&["install"]);
    assert_eq!(installed_bindings(&project), [host_binding()]);
    assert_eq!(downloaded_bindings(&registry), [host_binding()]);
    assert_eq!(project.load("parent"), "parent of leaf");
    let locked = std::fs::read_to_string(project.dir.join("yarn.lock")).unwrap();
    assert_eq!(locked, lock, "a matching install must not change yarn.lock");
}

/// A Yarn 1 lockfile of `tool` and its bindings. `pin` ends a tarball's address and its
/// block with whatever tells the tarball by.
fn yarn_lockfile_of_bindings(pin: impl Fn(&str) -> (String, String)) -> String {
    let mut lock = String::from("# yarn lockfile v1\n\n");
    for spec in BINDINGS.into_iter().chain(["tool@1.0.0"]) {
        let (name, version) = split(spec);
        let (address, line) = pin(spec);
        let key = match spec.starts_with('@') {
            true => format!("\"{spec}\""),
            false => spec.to_string(),
        };
        // The address Yarn writes for a package from its default registry.
        lock.push_str(&format!(
            "\n{key}:\n  version \"{version}\"\n  resolved \"https://registry.yarnpkg.com/{}{address}\"\n{line}",
            archive_path(name, version)
        ));
    }
    lock.push_str("  optionalDependencies:\n");
    for spec in BINDINGS {
        let (name, version) = split(spec);
        lock.push_str(&format!("    \"{name}\" \"{version}\"\n"));
    }
    lock
}

const TOOL_APP: &str =
    r#"{"name":"app","version":"1.0.0","private":true,"dependencies":{"tool":"1.0.0"}}"#;

/// A Yarn 1 lockfile has every platform's binding under `optionalDependencies:` and says
/// nothing of platforms, so the install has to read those edges, then take only the
/// host's binding, and none with `--no-optional` (nubjs/nub#1153).
#[test]
fn a_yarn_classic_lockfile_installs_only_the_host_binding() {
    let registry = Registry::start(&tool_and_bindings());
    let lock = yarn_lockfile_of_bindings(|spec| {
        let integrity = &registry.integrity[spec];
        (String::new(), format!("  integrity {integrity}\n"))
    });
    // `--no-optional` first, because the two installs share a store.
    for (args, expected) in [
        (&["install", "--no-optional"][..], vec![]),
        (&["install"], vec![host_binding()]),
    ] {
        let project = registry.project();
        project.write("package.json", TOOL_APP);
        project.write("yarn.lock", &lock);
        project.nub_outside_ci(args);
        assert_eq!(installed_bindings(&project), expected, "{args:?}");
        assert_eq!(downloaded_bindings(&registry), expected, "{args:?}");
        let locked = std::fs::read_to_string(project.dir.join("yarn.lock")).unwrap();
        assert_eq!(locked, lock, "{args:?} must not change yarn.lock");
    }
}

/// An older Yarn 1 lockfile tells a tarball only by the `#<sha1>` on its address. It
/// installs the same binding, and an offline install finds that one in the store, going
/// by the stored package over cached registry metadata that disagrees.
#[test]
fn an_offline_install_finds_the_host_binding_of_an_old_yarn_lockfile() {
    let registry = Registry::start(&tool_and_bindings());
    let lock = yarn_lockfile_of_bindings(|spec| {
        let tarball = registry.root.join("src").join(spec).join("package.tgz");
        let sha1 = hex::encode(Sha1::digest(std::fs::read(tarball).unwrap()));
        (format!("#{sha1}"), String::new())
    });
    let project = registry.project();
    project.write("package.json", TOOL_APP);
    project.write("yarn.lock", &lock);

    project.nub_outside_ci(&["install"]);
    assert_eq!(installed_bindings(&project), [host_binding()]);

    let host = host_binding();
    assert!(
        retarget_cached_os(&project.home.join(".cache"), split(&host).0) > 0,
        "the cache must have the metadata of {host}"
    );
    std::fs::remove_dir_all(project.dir.join("node_modules")).unwrap();
    let offline = project.nub_outside_ci(&["install", "--offline", "--frozen-lockfile"]);
    assert!(!offline.contains("SKIPPED_OPTIONAL_OFFLINE"), "{offline}");
    assert_eq!(installed_bindings(&project), [host_binding()]);
    let locked = std::fs::read_to_string(project.dir.join("yarn.lock")).unwrap();
    assert_eq!(locked, lock, "an install must not change yarn.lock");
}

/// Rewrites every cached packument version of `name` under `dir` to claim
/// `os: ["aix"]`, and returns how many versions that changed.
fn retarget_cached_os(dir: &Path, name: &str) -> usize {
    fn walk(value: &mut Value, name: &str) -> usize {
        match value {
            Value::Object(map) => {
                let mut n = 0;
                if map.get("name").and_then(Value::as_str) == Some(name) && map.contains_key("os") {
                    map.insert("os".into(), json!(["aix"]));
                    n += 1;
                }
                n + map.values_mut().map(|v| walk(v, name)).sum::<usize>()
            }
            Value::Array(items) => items.iter_mut().map(|v| walk(v, name)).sum(),
            _ => 0,
        }
    }
    let mut changed = 0;
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let path = entry.path();
        if path.is_dir() {
            changed += retarget_cached_os(&path, name);
            continue;
        }
        let Ok(text) = std::fs::read_to_string(&path) else {
            continue;
        };
        let Ok(mut doc) = serde_json::from_str::<Value>(&text) else {
            continue;
        };
        let n = walk(&mut doc, name);
        if n > 0 {
            // A manifest linked out of the store shares the store's inode.
            std::fs::remove_file(&path).unwrap();
            std::fs::write(&path, doc.to_string()).unwrap();
            changed += n;
        }
    }
    changed
}

/// Every `bunfig.toml` outranks every `.npmrc` since Bun 1.4. Before, it was the other
/// way around.
#[test]
fn a_bun_project_asks_the_registry_its_bun_asks() {
    let leaf = |spec| Package {
        spec,
        source: "module.exports = require('./package.json').version;",
        ..Default::default()
    };
    let npmrcs = Registry::start(&[leaf("leaf@1.0.0")]);
    let bunfigs = Registry::start(&[leaf("leaf@2.0.0")]);
    let bunfig = format!("[install]\nregistry = \"{}\"\n", bunfigs.url);
    for (bun, asked, loaded) in [
        ("bun@1.3.14", &npmrcs, "1.0.0"),
        ("bun@1.5.0", &bunfigs, "2.0.0"),
    ] {
        for npmrc_is_the_users in [true, false] {
            let project = npmrcs.project();
            let manifest = json!({ "packageManager": bun, "dependencies": { "leaf": "*" } });
            project.write("package.json", &manifest.to_string());
            let users_bunfig = project.home.join(".config/.bunfig.toml");
            std::fs::create_dir_all(users_bunfig.parent().unwrap()).unwrap();
            if npmrc_is_the_users {
                let npmrc = project.dir.join(".npmrc");
                std::fs::rename(npmrc, project.home.join(".npmrc")).unwrap();
                project.write("bunfig.toml", &bunfig);
            } else {
                std::fs::remove_file(project.home.join(".npmrc")).unwrap();
                std::fs::write(&users_bunfig, &bunfig).unwrap();
            }
            project.nub(&["install"]);
            assert_eq!(project.load("leaf"), loaded, "{bun} {npmrc_is_the_users}");
            let shown = project.nub(&["config", "get", "registry"]);
            assert_eq!(shown.trim(), asked.url, "{bun} {npmrc_is_the_users}");
            // Bun has no release age in `.npmrc`, so one there keeps its rank: the
            // project's above its `bunfig.toml`, the user's below.
            project.write("bunfig.toml", "[install]\nminimumReleaseAge = 60\n");
            let npmrc = project.dir.join(".npmrc");
            for (place, minutes) in [(npmrc.clone(), "9"), (project.home.join(".npmrc"), "1")] {
                let _ = std::fs::remove_file(&npmrc);
                std::fs::write(place, "minimumReleaseAge=9\n").unwrap();
                let shown = project.nub(&["config", "get", "minimumReleaseAge"]);
                assert_eq!(shown.trim(), minutes, "{bun}");
            }
            let _ = std::fs::remove_file(users_bunfig);
        }
    }

    // A bare token is for the registry its own file names, whichever one is asked.
    let bare = "_authToken=secret\n";
    let named = format!("registry={}\n{bare}", npmrcs.url);
    for (bun, npmrc, pinned_to) in [
        ("bun@1.5.0", named.as_str(), npmrcs.url.as_str()),
        ("bun@1.3.14", bare, "https://registry.npmjs.org/"),
    ] {
        let project = npmrcs.project();
        let manifest = json!({ "packageManager": bun, "dependencies": { "leaf": "*" } });
        project.write("package.json", &manifest.to_string());
        std::fs::remove_file(project.dir.join(".npmrc")).unwrap();
        std::fs::write(project.home.join(".npmrc"), npmrc).unwrap();
        std::fs::write(project.home.join(".config/.bunfig.toml"), &bunfig).unwrap();
        let out = project.run(&["install"]);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains(&format!("_authToken from User was pinned to {pinned_to}")),
            "{bun}: {stderr}"
        );
        assert_eq!(project.load("leaf"), "2.0.0", "{bun}");
    }
}

/// pnpm's global `config.yaml` outranks every `.npmrc` from pnpm 11 on, for a scope
/// too, and the `pnpm-workspace.yaml` outranks it. pnpm 10 has no such file. A variable
/// in it is expanded. pnpm refuses an unset one, and no other registry is asked for it.
#[test]
fn a_pnpm_project_asks_the_registry_its_config_yaml_names() {
    let leaf = |spec| Package {
        spec,
        source: "module.exports = require('./package.json').version;",
        ..Default::default()
    };
    let npmrcs = Registry::start(&[leaf("leaf@1.0.0"), leaf("@acme/leaf@1.0.0")]);
    let globals = Registry::start(&[leaf("leaf@2.0.0"), leaf("@acme/leaf@2.0.0")]);
    let project = npmrcs.project();
    let config = project.home.join(".config/pnpm/config.yaml");
    std::fs::create_dir_all(config.parent().unwrap()).unwrap();
    let default = format!("registry: {}\n", globals.url);
    let scope = format!("registries: {{ '@acme': '{}' }}\n", globals.url);
    let variable = "registry: '${REGISTRY}'\n".to_string();
    let empty = format!("registry: '{}${{EMPTY}}'\n", globals.url);
    let unset = format!("registry: '{}${{UNSET}}'\n", globals.url);
    let workspace = format!("registry: {}\n", npmrcs.url);
    for (pnpm, yaml, workspace, loaded) in [
        ("pnpm@11.29.1", &default, "", Some(["2.0.0", "2.0.0"])),
        ("pnpm@12.30.1", &default, "", Some(["2.0.0", "2.0.0"])),
        ("pnpm@12.30.1", &scope, "", Some(["1.0.0", "2.0.0"])),
        ("pnpm@12.30.1", &variable, "", Some(["2.0.0", "2.0.0"])),
        ("pnpm@11.29.1", &empty, "", Some(["2.0.0", "2.0.0"])),
        ("pnpm@11.29.1", &unset, "", None),
        (
            "pnpm@12.30.1",
            &default,
            &workspace,
            Some(["1.0.0", "1.0.0"]),
        ),
        ("pnpm@10.34.10", &default, "", Some(["1.0.0", "1.0.0"])),
    ] {
        let project = npmrcs.project();
        let manifest = json!({
            "packageManager": pnpm,
            "dependencies": { "leaf": "*", "@acme/leaf": "*" },
        });
        project.write("package.json", &manifest.to_string());
        if !workspace.is_empty() {
            project.write("pnpm-workspace.yaml", workspace);
        }
        std::fs::write(&config, yaml).unwrap();
        npmrcs.asked();
        let nub = |args: &[&str]| {
            let mut command = project.command(args);
            command.env("EMPTY", "").env("REGISTRY", &globals.url);
            command.output().expect("spawn nub")
        };
        let out = nub(&["install"]);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(
            out.status.success(),
            loaded.is_some(),
            "{pnpm}, {yaml}{stderr}"
        );
        let Some(loaded) = loaded else {
            assert_eq!(npmrcs.asked(), [""; 0], "{pnpm}, {yaml}");
            continue;
        };
        let read = ["leaf", "@acme/leaf"].map(|name| project.load(name));
        assert_eq!(read, loaded, "{pnpm}, {yaml}{workspace}");
        let shown = nub(&["config", "get", "registry"]).stdout;
        let shown = String::from_utf8_lossy(&shown);
        let asked = [&npmrcs.url, &globals.url][usize::from(loaded[0] == "2.0.0")];
        assert_eq!(shown.trim(), asked, "{pnpm}, {yaml}{workspace}");
    }
}

/// A fresh `package-lock.json` copies what npm copies from a registry
/// package's manifest, each as declared: a list of licenses, `workspaces`,
/// `acceptDependencies`, a peer's `{"optional": false}`, a legacy
/// `engines` array, and `peerDependencies` without a peer named only in
/// `peerDependenciesMeta`.
#[test]
fn a_fresh_package_lock_copies_what_npm_copies_from_a_registry_manifest() {
    const DECLARED: &str = r#"{
        "license": [{"type": "BSD", "url": "https://example.com/BSD"}, "MIT"],
        "workspaces": ["packages/*"],
        "acceptDependencies": {"peerpkg": "^2.0.0"},
        "peerDependenciesMeta": {
            "peerpkg": {"optional": false},
            "supports-color": {"optional": true}
        },
        "engines": ["node >= 0.8.0"],
        "funding": [{"url": "https://example.com/a"}, "https://example.com/b"],
        "deprecated": "use another"
    }"#;
    let registry = Registry::start(&[
        Package {
            spec: "full@1.0.0",
            peers: &["peerpkg@1.0.0"],
            source: "module.exports = 'full';",
            manifest: DECLARED,
            ..Default::default()
        },
        Package {
            spec: "peerpkg@1.0.0",
            source: "module.exports = 'peerpkg';",
            ..Default::default()
        },
    ]);
    let declared: Map<String, Value> = serde_json::from_str(DECLARED).unwrap();
    for args in [&["install"][..], &["install", "--lockfile-only"]] {
        let project = registry.project();
        project.write(
            "package.json",
            &json!({
                "name": "app", "version": "1.0.0",
                "dependencies": { "full": "1.0.0" },
                "packageManager": "npm@11.6.2",
            })
            .to_string(),
        );
        project.nub(args);
        let locked = std::fs::read_to_string(project.dir.join("package-lock.json")).unwrap();
        let entry =
            serde_json::from_str::<Value>(&locked).unwrap()["packages"]["node_modules/full"]
                .clone();
        for (key, value) in &declared {
            assert_eq!(&entry[key], value, "nub {args:?} wrote `{key}`:\n{locked}");
        }
        assert_eq!(
            entry["peerDependencies"],
            json!({ "peerpkg": "1.0.0" }),
            "nub {args:?} wrote:\n{locked}"
        );
    }
}

/// npm copies the same fields from a package's manifest into its entry
/// whatever the package's source: the registry, a URL, a `file:` tarball or a
/// git repository. An alias adds the package's own `name`, and a bare-path
/// `bin` keeps that name rather than the alias.
#[test]
fn a_fresh_package_lock_copies_the_same_manifest_fields_from_every_source() {
    let registry = Registry::start(&[
        Package {
            spec: "full@1.0.0",
            peers: &["peerpkg@1.0.0"],
            meta_peers: &["supports-color"],
            builds: true,
            source: "module.exports = 'full';",
            files: &[("cli.js", "#!/usr/bin/env node\n")],
            manifest: r#"{
                "license": "MIT",
                "engines": {"node": ">=18"},
                "funding": "https://example.com/fund",
                "bin": "./cli.js",
                "os": ["darwin", "linux", "win32"],
                "cpu": ["arm64", "x64"],
                "workspaces": ["packages/*"],
                "acceptDependencies": {"peerpkg": "^2.0.0"},
                "deprecated": "use another"
            }"#,
            ..Default::default()
        },
        Package {
            spec: "peerpkg@1.0.0",
            source: "module.exports = 'peerpkg';",
            ..Default::default()
        },
    ]);
    let package = registry.root.join("src").join("full@1.0.0");
    let git = git_repo_of(&registry, "full@1.0.0");
    let url = format!("{}full/-/full-1.0.0.tgz", registry.url);
    let entry = |name: &str, spec: &str| {
        let project = registry.project();
        std::fs::copy(package.join("package.tgz"), project.dir.join("full.tgz")).unwrap();
        project.write(
            "package.json",
            &json!({
                "name": "app", "version": "1.0.0",
                "dependencies": { name: spec },
                "packageManager": "npm@11.6.2",
            })
            .to_string(),
        );
        project.nub(&["install", "--lockfile-only"]);
        let locked = std::fs::read_to_string(project.dir.join("package-lock.json")).unwrap();
        let mut entry = serde_json::from_str::<Value>(&locked).unwrap()["packages"]
            [format!("node_modules/{name}")]
        .take();
        let entry = entry.as_object_mut().unwrap();
        for key in ["resolved", "integrity"] {
            entry.remove(key);
        }
        (entry.clone(), locked)
    };

    let (registry_entry, locked) = entry("full", "1.0.0");
    for key in [
        "license",
        "engines",
        "funding",
        "bin",
        "os",
        "cpu",
        "workspaces",
        "acceptDependencies",
        "deprecated",
        "hasInstallScript",
        "peerDependencies",
        "peerDependenciesMeta",
    ] {
        assert!(
            registry_entry.contains_key(key),
            "the registry entry has no `{key}`:\n{locked}"
        );
    }
    for (source, name, spec) in [
        ("a URL", "full", url.as_str()),
        ("a file: tarball", "full", "file:full.tgz"),
        ("a git repository", "full", git.as_str()),
        ("an aliased URL", "my-full", url.as_str()),
        ("an aliased file: tarball", "my-full", "file:full.tgz"),
        ("an aliased git repository", "my-full", git.as_str()),
    ] {
        let (mut got, locked) = entry(name, spec);
        if name != "full" {
            assert_eq!(
                got.remove("name"),
                Some(json!("full")),
                "{source} under another name:\n{locked}"
            );
        }
        assert_eq!(
            got, registry_entry,
            "{source} has the fields of the same package from the registry:\n{locked}"
        );
    }
}

/// A `git+file:` URL of a repository holding the fixture registry's `spec`.
fn git_repo_of(registry: &Registry, spec: &str) -> String {
    let repo = registry
        .root
        .join(format!("{}-repo", spec.replace('@', "-")));
    std::fs::create_dir_all(&repo).unwrap();
    for file in std::fs::read_dir(registry.root.join("src").join(spec).join("package")).unwrap() {
        let file = file.unwrap();
        std::fs::copy(file.path(), repo.join(file.file_name())).unwrap();
    }
    for args in [
        &["init", "-q", "--template="][..],
        &["add", "-A"],
        &[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@example.com",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "-qm",
            "init",
        ],
    ] {
        let status = scratch::command("git")
            .args(args)
            .current_dir(&repo)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", registry.root.join("gitconfig"))
            .status()
            .unwrap();
        assert!(status.success(), "git {args:?}");
    }
    format!(
        "git+file:///{}",
        repo.to_string_lossy()
            .replace('\\', "/")
            .trim_start_matches('/')
    )
}

/// pnpm keys an aliased local package by the package's own name and spells the
/// dependency `<name>@<source>`, as it does an `npm:` alias. Keyed by the alias,
/// pnpm refuses the install (the store holds `full`, not `my-full`). Whichever
/// spelling is read, the alias is linked.
#[test]
fn an_aliased_local_package_keeps_its_own_name_in_pnpm_lock() {
    let registry = Registry::start(&[Package {
        spec: "full@1.0.0",
        source: "module.exports = 'full';",
        ..Default::default()
    }]);
    let package = registry.root.join("src").join("full@1.0.0");
    let git = git_repo_of(&registry, "full@1.0.0");
    let url = format!("{}full/-/full-1.0.0.tgz", registry.url);
    for (source, spec) in [
        ("a URL", url.as_str()),
        ("a file: tarball", "file:full.tgz"),
        ("a git repository", git.as_str()),
        ("a directory", "file:./full"),
    ] {
        let project = registry.project();
        std::fs::copy(package.join("package.tgz"), project.dir.join("full.tgz")).unwrap();
        std::fs::create_dir_all(project.dir.join("full")).unwrap();
        for file in std::fs::read_dir(package.join("package")).unwrap() {
            let file = file.unwrap();
            std::fs::copy(file.path(), project.dir.join("full").join(file.file_name())).unwrap();
        }
        project.write(
            "package.json",
            &json!({
                "name": "app", "version": "1.0.0",
                "dependencies": { "my-full": spec },
                "packageManager": "pnpm@10.34.10",
            })
            .to_string(),
        );
        project.nub(&["install", "--lockfile-only"]);
        let locked = std::fs::read_to_string(project.dir.join("pnpm-lock.yaml")).unwrap();
        assert!(
            locked.contains("        version: full@"),
            "{source}: the importer spells the alias with the package's name:\n{locked}"
        );
        assert!(
            !locked.contains("my-full@"),
            "{source}: an entry is keyed by the alias:\n{locked}"
        );
        project.nub(&["install", "--frozen-lockfile"]);
        let installed =
            std::fs::read_to_string(project.dir.join("node_modules/my-full/package.json"))
                .unwrap_or_else(|e| panic!("{source}: my-full is not installed ({e}):\n{locked}"));
        assert_eq!(
            serde_json::from_str::<Value>(&installed).unwrap()["name"],
            "full",
            "{source}"
        );
    }
}

/// The compatibility database repairs a package for the isolated layout, which
/// npm and bun never see: `debug@2.6.9` gets an optional `supports-color` peer,
/// `redux-thunk@2.3.0` a `redux` peer and `backbone` a link to `jquery`. Their lockfiles record each package as its manifest declares it,
/// `supports-color`, which only a devDependency reaches for npm, stays `dev`,
/// and an install from the lockfile makes the repairs again, as does a resolve
/// that reuses its entries, so each package finds its import in the shared store.
#[test]
fn a_fresh_lockfile_leaves_out_the_compatibility_repairs() {
    let package = |spec, source| Package {
        spec,
        source,
        ..Default::default()
    };
    let registry = Registry::start(&[
        package(
            "debug@2.6.9",
            "try { module.exports = require('supports-color'); } catch { module.exports = 'none'; }",
        ),
        package("supports-color@1.0.0", "module.exports = 'supports-color';"),
        package(
            "backbone@1.6.0",
            "try { module.exports = require('jquery'); } catch { module.exports = 'none'; }",
        ),
        package("jquery@3.7.1", "module.exports = 'jquery';"),
        package(
            "redux-thunk@2.3.0",
            "try { module.exports = require('redux'); } catch { module.exports = 'none'; }",
        ),
        package("redux@4.2.1", "module.exports = 'redux';"),
        package("extra@1.0.0", "module.exports = 'extra';"),
    ]);
    for (manager, lockfile) in [
        ("npm@11.6.2", "package-lock.json"),
        ("bun@1.2.0", "bun.lock"),
    ] {
        for args in [&["install"][..], &["install", "--lockfile-only"]] {
            let project = registry.project();
            let mut manifest = json!({
                "name": "app", "version": "1.0.0",
                "dependencies": {
                    "debug": "2.6.9", "backbone": "1.6.0", "jquery": "3.7.1",
                    "redux-thunk": "2.3.0", "redux": "4.2.1",
                },
                "devDependencies": { "supports-color": "1.0.0" },
                "packageManager": manager,
            });
            project.write("package.json", &manifest.to_string());
            project.nub(args);
            let locked = std::fs::read_to_string(project.dir.join(lockfile)).unwrap();
            if lockfile == "bun.lock" {
                for name in ["debug", "backbone", "redux-thunk"] {
                    let entry = locked
                        .lines()
                        .find(|line| line.contains(&format!("\"{name}@")))
                        .unwrap();
                    assert!(
                        entry.contains(", {}, "),
                        "nub {args:?} gave {name} more than its manifest:\n{locked}"
                    );
                }
            } else {
                let packages = &serde_json::from_str::<Value>(&locked).unwrap()["packages"];
                for name in ["debug", "backbone", "redux-thunk"] {
                    let entry = packages[format!("node_modules/{name}")]
                        .as_object()
                        .unwrap();
                    for section in [
                        "dependencies",
                        "optionalDependencies",
                        "peerDependencies",
                        "peerDependenciesMeta",
                    ] {
                        assert!(
                            !entry.contains_key(section),
                            "nub {args:?} gave {name} `{section}`:\n{locked}"
                        );
                    }
                }
                assert_eq!(
                    packages["node_modules/supports-color"]["dev"], true,
                    "nub {args:?} wrote:\n{locked}"
                );
            }
            if args.contains(&"--lockfile-only") {
                project.nub_shared_store(&["install", "--frozen-lockfile"]);
                let imports = [
                    ("debug", "supports-color"),
                    ("backbone", "jquery"),
                    ("redux-thunk", "redux"),
                ];
                for (name, import) in imports {
                    assert_eq!(project.load(name), import, "{name}, {lockfile}:\n{locked}");
                }
                manifest["dependencies"]["extra"] = json!("1.0.0");
                project.write("package.json", &manifest.to_string());
                project.nub_shared_store(&["install"]);
                for (name, import) in imports {
                    assert_eq!(
                        project.load(name),
                        import,
                        "{name} after a resolve reusing {lockfile}:\n{locked}"
                    );
                }
            }
        }
    }
}

/// npm's and bun's lockfiles list the peers a package's manifest declares, so
/// adding an unrelated dependency leaves them as they are: an optional peer
/// nothing provides, one named only in `peerDependenciesMeta`, and either where
/// the compatibility database names the same peer (`debug`'s `supports-color`).
#[test]
fn adding_a_dependency_keeps_the_peers_a_lockfile_lists() {
    let package = |spec, manifest| Package {
        spec,
        manifest,
        source: "module.exports = 1;",
        ..Default::default()
    };
    let registry = Registry::start(&[
        package(
            "ws@8.18.0",
            r#"{
                "peerDependencies": {"bufferutil": "^4.0.1"},
                "peerDependenciesMeta": {"bufferutil": {"optional": true}, "utf-8-validate": {"optional": true}}
            }"#,
        ),
        package(
            "debug@4.3.4",
            r#"{"peerDependenciesMeta": {"supports-color": {"optional": true}}}"#,
        ),
        package(
            "debug@2.6.8",
            r#"{
                "peerDependencies": {"supports-color": "*"},
                "peerDependenciesMeta": {"supports-color": {"optional": true}}
            }"#,
        ),
        package("extra@1.0.0", "{}"),
    ]);
    for (manager, lockfile) in [
        ("npm@11.6.2", "package-lock.json"),
        ("bun@1.5.0", "bun.lock"),
    ] {
        for debug in ["4.3.4", "2.6.8"] {
            let project = registry.project();
            let mut manifest = json!({
                "name": "app", "version": "1.0.0",
                "dependencies": { "debug": debug, "ws": "8.18.0" },
                "packageManager": manager,
            });
            project.write("package.json", &manifest.to_string());
            project.nub(&["install", "--lockfile-only"]);
            let before = std::fs::read_to_string(project.dir.join(lockfile)).unwrap();
            for peer in ["bufferutil", "utf-8-validate", "supports-color"] {
                assert!(
                    before.contains(&format!("\"{peer}\"")),
                    "{lockfile} does not list {peer}:\n{before}"
                );
            }

            // bun writes a lockfile at version 2, and leaves it at the one it has.
            let before = before.replace("\"lockfileVersion\": 1", "\"lockfileVersion\": 2");
            project.write(lockfile, &before);
            manifest["dependencies"]["extra"] = json!("1.0.0");
            project.write("package.json", &manifest.to_string());
            project.nub(&["install", "--lockfile-only"]);
            let after = std::fs::read_to_string(project.dir.join(lockfile)).unwrap();
            assert!(after.contains("extra-1.0.0") || after.contains("extra@1.0.0"));
            // Every line but the closing punctuation a neighbor moves.
            let lines = |text: &str| -> Vec<String> {
                text.lines()
                    .map(|line| line.trim_end_matches(',').to_string())
                    .collect()
            };
            let kept = lines(&after);
            let lost: Vec<String> = lines(&before)
                .into_iter()
                .filter(|line| !kept.contains(line))
                .collect();
            assert!(
                lost.is_empty(),
                "adding a dependency changed {lost:#?} for debug {debug} in {lockfile}:\n{after}"
            );
            for name in ["debug", "ws"] {
                assert_eq!(
                    package_lines(&before, name),
                    package_lines(&after, name),
                    "{name} {debug} in {lockfile}"
                );
            }
        }
    }
}

/// What an npm or bun lockfile records for the package `name` at the root.
fn package_lines(lock: &str, name: &str) -> String {
    match serde_json::from_str::<Value>(lock) {
        Ok(lock) => lock["packages"][format!("node_modules/{name}")].to_string(),
        Err(_) => lock
            .lines()
            .find(|line| line.trim_start().starts_with(&format!("\"{name}\": [")))
            .unwrap_or_else(|| panic!("no {name}:\n{lock}"))
            .trim_end_matches(',')
            .to_string(),
    }
}

/// A compatibility repair can name a required peer that nothing the manifests
/// declare installs: `reactcss@1.2.3` gets `react`, `@parcel/transformer-js`
/// below `wrapper` gets `@parcel/core`, and `react-draggable@4.4.3` gets
/// `react` and `react-dom`, which brings its own dependency and peer. A
/// resolve auto-installs each, as it does for a member's consumer. The lockfile
/// of npm and bun has the target as an auto-installed peer, so an install from
/// the lockfile and a resolve that reuses it link the same tree, and one that
/// lacks the target gains it. The package with the repair lists the peer there,
/// or npm would take the entry out, and Bun 1.3 refuse the lockfile. If the
/// project has the peer itself, the package is recorded as its manifest
/// declares it.
#[test]
fn a_lockfile_records_a_peer_only_a_repair_requires() {
    let package = |spec, dependencies, peers, source| Package {
        spec,
        dependencies,
        peers,
        source,
        ..Default::default()
    };
    let registry = Registry::start(&[
        package(
            "reactcss@1.2.3",
            &[],
            &[],
            "module.exports = 'reactcss+' + require('react');",
        ),
        package("react@16.14.0", &[], &[], "module.exports = 'react';"),
        package(
            "react-draggable@4.4.3",
            &[],
            &[],
            "module.exports = 'draggable+' + require('react-dom');",
        ),
        package(
            "react-dom@16.14.0",
            &["scheduler@0.19.1"],
            &["react@^16.14.0"],
            "module.exports = require('react') + '+' + require('scheduler');",
        ),
        package(
            "scheduler@0.19.1",
            &[],
            &[],
            "module.exports = 'scheduler';",
        ),
        package(
            "wrapper@1.0.0",
            &["@parcel/transformer-js@2.4.0"],
            &[],
            "module.exports = require('@parcel/transformer-js');",
        ),
        package(
            "@parcel/transformer-js@2.4.0",
            &[],
            &[],
            "module.exports = 'transformer+' + require('@parcel/core');",
        ),
        package(
            "@parcel/core@2.4.0",
            &["nullthrows@1.1.1"],
            &[],
            "module.exports = 'core+' + require('nullthrows');",
        ),
        package(
            "nullthrows@1.1.1",
            &[],
            &[],
            "module.exports = 'nullthrows';",
        ),
        package("extra@1.0.0", &[], &[], "module.exports = 'extra';"),
    ]);
    // (consumer, the member depending on it, what it loads, the package with the repair,
    // that one's peers, what those bring)
    type Shape = (
        &'static str,
        &'static str,
        &'static str,
        &'static str,
        &'static [&'static str],
        &'static [&'static str],
    );
    let shapes: [Shape; 4] = [
        (
            "reactcss",
            "",
            "reactcss+react",
            "reactcss",
            &["react"],
            &[],
        ),
        (
            "wrapper",
            "",
            "transformer+core+nullthrows",
            "@parcel/transformer-js",
            &["@parcel/core"],
            &["nullthrows"],
        ),
        (
            "react-draggable",
            "",
            "draggable+react+scheduler",
            "react-draggable",
            &["react", "react-dom"],
            &["scheduler"],
        ),
        (
            "reactcss",
            "packages/member",
            "reactcss+react",
            "reactcss",
            &["react"],
            &[],
        ),
    ];
    for (manager, lockfile) in [
        ("bun@1.2.0", "bun.lock"),
        ("npm@11.6.2", "package-lock.json"),
    ] {
        for (consumer, member, loads, repaired, peers, brought) in shapes {
            let targets = [peers, brought].concat();
            let project = registry.project();
            let shape = format!(
                "{consumer} in {} with {lockfile}",
                if member.is_empty() {
                    "the root"
                } else {
                    member
                }
            );
            let importer = if member.is_empty() {
                project.dir.clone()
            } else {
                std::fs::create_dir_all(project.dir.join(member)).unwrap();
                project.write(
                    "package.json",
                    &json!({
                        "name": "root", "version": "1.0.0", "private": true,
                        "workspaces": ["packages/*"], "packageManager": manager,
                    })
                    .to_string(),
                );
                project.dir.join(member)
            };
            let version = split(registry_spec(consumer)).1;
            let mut manifest = json!({
                "name": if member.is_empty() { "app" } else { "member" }, "version": "1.0.0",
                "dependencies": { consumer: version },
            });
            if member.is_empty() {
                manifest["packageManager"] = json!(manager);
            }
            std::fs::write(importer.join("package.json"), manifest.to_string()).unwrap();
            let at = Project {
                dir: importer.clone(),
                home: project.home.clone(),
            };

            project.nub(&["install", "--lockfile-only"]);
            let locked = std::fs::read_to_string(project.dir.join(lockfile)).unwrap();
            assert_records_repair_targets(lockfile, &locked, &targets, &shape);
            assert_eq!(listed_peers(&locked, repaired), peers, "{shape}:\n{locked}");
            project.nub_shared_store(&["install", "--frozen-lockfile"]);
            assert_eq!(at.load(consumer), loads, "{shape}, frozen:\n{locked}");

            // A lockfile without the targets, as an earlier version wrote it.
            if lockfile == "package-lock.json" {
                let mut lock: Value = serde_json::from_str(&locked).unwrap();
                let packages = lock["packages"].as_object_mut().unwrap();
                packages.retain(|key, _| {
                    !targets
                        .iter()
                        .any(|target| key.ends_with(&format!("node_modules/{target}")))
                });
                let repaired = &mut packages[&format!("node_modules/{repaired}")];
                repaired.as_object_mut().unwrap().remove("peerDependencies");
                project.write(lockfile, &serde_json::to_string_pretty(&lock).unwrap());
            }
            manifest["dependencies"]["extra"] = json!("1.0.0");
            std::fs::write(importer.join("package.json"), manifest.to_string()).unwrap();
            project.nub_shared_store(&["install"]);
            let relocked = std::fs::read_to_string(project.dir.join(lockfile)).unwrap();
            assert_eq!(at.load(consumer), loads, "{shape}, reusing:\n{relocked}");
            assert_records_repair_targets(lockfile, &relocked, &targets, &shape);
            let listed = listed_peers(&relocked, repaired);
            assert_eq!(listed, peers, "{shape}, reusing:\n{relocked}");

            for peer in peers {
                manifest["dependencies"][peer] = json!("*");
            }
            std::fs::write(importer.join("package.json"), manifest.to_string()).unwrap();
            std::fs::remove_file(project.dir.join(lockfile)).unwrap();
            project.nub(&["install", "--lockfile-only"]);
            let with_peers = std::fs::read_to_string(project.dir.join(lockfile)).unwrap();
            let listed = listed_peers(&with_peers, repaired);
            assert!(listed.is_empty(), "{shape}, with its peers:\n{with_peers}");
        }
    }
}

/// The peers that an npm or bun lockfile lists for the package `name` at the root.
fn listed_peers(lock: &str, name: &str) -> Vec<String> {
    let entry = package_lines(lock, name);
    let entry = entry
        .split_once(": [")
        .map_or(entry.clone(), |(_, row)| format!("[{row}"));
    let entry: Value = serde_json::from_str(&entry).unwrap();
    let fields = entry.as_array().map_or(&entry, |row| &row[2]);
    let peers = fields["peerDependencies"].as_object();
    let peers = peers.into_iter().flat_map(|peers| peers.keys());
    peers.cloned().collect()
}

/// The spec a test registry package is published under, by name.
fn registry_spec(name: &str) -> &'static str {
    match name {
        "reactcss" => "reactcss@1.2.3",
        "wrapper" => "wrapper@1.0.0",
        "react-draggable" => "react-draggable@4.4.3",
        _ => unreachable!("{name}"),
    }
}

/// Each of `targets` (a repair's peer, or a package one brings) has its entry; npm's flags
/// the peers `peer: true`, as it flags a peer it auto-installs.
fn assert_records_repair_targets(lockfile: &str, locked: &str, targets: &[&str], shape: &str) {
    if lockfile == "bun.lock" {
        let entry = |name: &str| {
            locked
                .lines()
                .find(|line| line.trim_start().starts_with(&format!("\"{name}\": [")))
                .unwrap_or_else(|| panic!("{shape}: bun.lock has no {name}:\n{locked}"))
        };
        for target in targets {
            entry(target);
        }
        return;
    }
    let packages = &serde_json::from_str::<Value>(locked).unwrap()["packages"];
    let found = |name: &str| {
        packages
            .as_object()
            .unwrap()
            .iter()
            .find(|(key, _)| key.ends_with(&format!("node_modules/{name}")))
            .map(|(_, entry)| entry)
            .unwrap_or_else(|| panic!("{shape}: package-lock.json has no {name}:\n{locked}"))
    };
    for target in targets {
        let entry = found(target);
        assert!(
            entry.get("extraneous").is_none(),
            "{shape}: {target} is recorded extraneous:\n{locked}"
        );
        assert_eq!(
            entry["peer"], true,
            "{shape}: {target} is installed for a peer:\n{locked}"
        );
    }
}

/// bun's lockfile copies a package's `bin` as declared: a bare path stays a
/// string, named commands keep their order and paths, and `directories.bin`
/// becomes `binDir`. npm's sorts the commands and drops a leading `./`, and
/// pnpm's records only `hasBin`. The shims an install links are the same from
/// every lockfile.
#[test]
fn a_lockfile_records_bin_as_its_package_manager_does() {
    let package = |spec, manifest| Package {
        spec,
        manifest,
        source: "module.exports = 1;",
        ..Default::default()
    };
    let registry = Registry::start(&[
        package("strbin@1.0.0", r#"{"bin": "./index.js"}"#),
        package(
            "ordered@1.0.0",
            r#"{"bin": {"zz": "index.js", "aa": "./index.js"}}"#,
        ),
        Package {
            files: &[("tools/one", "#!/usr/bin/env node\n")],
            ..package("dirbin@1.0.0", r#"{"directories": {"bin": "./tools"}}"#)
        },
    ]);
    for manager in ["bun@1.2.0", "npm@11.6.2", "pnpm@10.0.0"] {
        let project = registry.project();
        project.write(
            "package.json",
            &json!({
                "name": "app", "version": "1.0.0",
                "dependencies": { "strbin": "1.0.0", "ordered": "1.0.0", "dirbin": "1.0.0" },
                "packageManager": manager,
            })
            .to_string(),
        );
        project.nub(&["install", "--lockfile-only"]);
        let lockfile = match manager.split('@').next().unwrap() {
            "bun" => "bun.lock",
            "npm" => "package-lock.json",
            _ => "pnpm-lock.yaml",
        };
        let locked = std::fs::read_to_string(project.dir.join(lockfile)).unwrap();
        let line = |name: &str| {
            locked
                .lines()
                .find(|line| line.trim_start().starts_with(&format!("\"{name}\": [")))
                .unwrap_or_else(|| panic!("no {name} in {lockfile}:\n{locked}"))
                .to_string()
        };
        match lockfile {
            "bun.lock" => {
                assert!(
                    line("strbin").contains(r#""bin": "./index.js" }"#),
                    "a bare path stays a string:\n{locked}"
                );
                assert!(
                    line("ordered").contains(r#""bin": { "zz": "index.js", "aa": "./index.js" }"#),
                    "named commands keep their order and paths:\n{locked}"
                );
                assert!(
                    line("dirbin").contains(r#"{ "binDir": "./tools" }"#),
                    "directories.bin is recorded as binDir:\n{locked}"
                );
            }
            "package-lock.json" => {
                let packages = &serde_json::from_str::<Value>(&locked).unwrap()["packages"];
                for (name, bin) in [
                    ("strbin", r#"{"strbin":"index.js"}"#),
                    ("ordered", r#"{"aa":"index.js","zz":"index.js"}"#),
                ] {
                    let written = packages[format!("node_modules/{name}")]["bin"].to_string();
                    assert_eq!(
                        written, bin,
                        "npm sorts {name}'s bin and strips `./`:\n{locked}"
                    );
                }
            }
            _ => {
                assert!(
                    locked.matches("hasBin: true").count() >= 2,
                    "pnpm marks each package with a bin:\n{locked}"
                );
                assert!(
                    !locked.contains("index.js"),
                    "pnpm records no bin paths:\n{locked}"
                );
            }
        }
        project.nub_shared_store(&["install", "--frozen-lockfile"]);
        for shim in ["strbin", "zz", "aa", "one"] {
            assert!(
                project.dir.join("node_modules/.bin").join(shim).exists(),
                "no {shim} shim from {lockfile}"
            );
        }
    }
}

/// `bundleDependencies: true` bundles every dependency. npm's lockfile names
/// them in the order the manifest declares them and lists their ranges, as it
/// does for a registry package, and pnpm's keeps `true`. An install from the
/// lockfile takes the bundled copies.
#[test]
fn a_lockfile_records_a_bundle_of_every_dependency_as_declared() {
    let registry = Registry::start(&[Package {
        spec: "every@1.0.0",
        dependencies: &["zeta@1.0.0", "alpha@1.0.0"],
        bundled: &["zeta@1.0.0", "alpha@1.0.0"],
        manifest: r#"{"bundleDependencies": true}"#,
        source: "module.exports = require('zeta') + '+' + require('alpha');",
        ..Default::default()
    }]);
    let tarball = std::fs::read(registry.root.join("src/every@1.0.0/package.tgz")).unwrap();
    for (manager, lockfile) in [
        ("npm@11.6.2", "package-lock.json"),
        ("pnpm@10.0.0", "pnpm-lock.yaml"),
    ] {
        let project = registry.project();
        std::fs::write(project.dir.join("every-1.0.0.tgz"), &tarball).unwrap();
        project.write(
            "package.json",
            &json!({
                "name": "app", "version": "1.0.0",
                "dependencies": { "every": "file:every-1.0.0.tgz" },
                "packageManager": manager,
            })
            .to_string(),
        );
        project.nub(&["install", "--lockfile-only"]);
        let locked = std::fs::read_to_string(project.dir.join(lockfile)).unwrap();
        if lockfile == "package-lock.json" {
            let entry =
                &serde_json::from_str::<Value>(&locked).unwrap()["packages"]["node_modules/every"];
            assert_eq!(
                entry["bundleDependencies"],
                json!(["zeta", "alpha"]),
                "{locked}"
            );
            assert_eq!(
                entry["dependencies"],
                json!({ "alpha": "1.0.0", "zeta": "1.0.0" }),
                "{locked}"
            );
        } else {
            assert!(locked.contains("bundledDependencies: true"), "{locked}");
        }
        project.nub(&["install", "--frozen-lockfile"]);
        assert_eq!(project.load("every"), "zeta+alpha", "{lockfile}");
    }
}

/// npm lists what a dependency's tarball bundles as entries of their own, at
/// the paths the tarball ships them below the bundler, which only the tarball
/// can tell. A fresh install and a `--lockfile-only` resolve, which fetches
/// nothing else, both write them, and the bundle is what gets installed.
#[test]
fn a_fresh_package_lock_lists_what_a_dependency_bundles() {
    let registry = Registry::start(&[Package {
        spec: "bundler@1.0.0",
        dependencies: &["inner@1.0.0"],
        bundled: &["inner@1.0.0", "inner/node_modules/deep@2.0.0"],
        source: "module.exports = require('inner');",
        ..Default::default()
    }]);
    let expected = json!({
        "node_modules/bundler/node_modules/inner": {
            "version": "1.0.0",
            "inBundle": true,
            "dependencies": { "deep": "2.0.0" },
        },
        "node_modules/bundler/node_modules/inner/node_modules/deep": {
            "version": "2.0.0",
            "inBundle": true,
        },
    });
    let runs = NPM_LOCKFILES.map(|lockfile| [(lockfile, false), (lockfile, true)]);
    for (lockfile, only) in runs.into_iter().flatten() {
        let project = registry.project();
        project.write(
            "package.json",
            &json!({
                "name": "app", "version": "1.0.0",
                "dependencies": { "bundler": "1.0.0" },
                "packageManager": "npm@11.6.2",
            })
            .to_string(),
        );
        project.name_npm_lockfile(lockfile);
        let mut args = vec!["install", "--no-frozen-lockfile"];
        args.extend(only.then_some("--lockfile-only"));
        project.nub(&args);
        let locked = std::fs::read_to_string(project.dir.join(lockfile)).unwrap();
        let packages = serde_json::from_str::<Value>(&locked).unwrap()["packages"].clone();
        let bundle: Map<String, Value> = packages
            .as_object()
            .unwrap()
            .iter()
            .filter(|(path, _)| path.starts_with("node_modules/bundler/"))
            .map(|(path, entry)| (path.clone(), entry.clone()))
            .collect();
        assert_eq!(
            Value::Object(bundle),
            expected,
            "nub {args:?} wrote to {lockfile}:\n{locked}"
        );
        assert_eq!(
            packages["node_modules/bundler"]["bundleDependencies"],
            json!(["inner"]),
            "{locked}"
        );
        if !only {
            assert_eq!(project.load("bundler"), "deep");
        }
    }
}

/// npm copies a bundler's `bundleDependencies` and the sections that declare
/// them, and flags `optional` what only its optional ones reach, in a fresh
/// lock and in one re-resolved from it.
#[test]
fn a_fresh_package_lock_records_a_bundle_as_its_bundler_declares_it() {
    let registry = Registry::start(&[
        Package {
            spec: "bundler@1.0.0",
            dependencies: &["ally@1.0.0"],
            optional: &["inner@1.0.0"],
            bundled: &["inner@1.0.0", "inner/node_modules/deep@2.0.0", "ally@1.0.0"],
            source: "module.exports = require('inner');",
            ..Default::default()
        },
        Package {
            spec: "extra@1.0.0",
            ..Default::default()
        },
    ]);
    let manifest = |dependencies: &[&str]| {
        json!({
            "name": "app", "version": "1.0.0",
            "dependencies": ranges(dependencies),
            "packageManager": "npm@11.6.2",
        })
        .to_string()
    };
    let check = |project: &Project, how: &str| {
        let locked = std::fs::read_to_string(project.dir.join("package-lock.json")).unwrap();
        let packages = &serde_json::from_str::<Value>(&locked).unwrap()["packages"];
        let bundler = &packages["node_modules/bundler"];
        assert_eq!(
            (
                &bundler["bundleDependencies"],
                &bundler["dependencies"],
                &bundler["optionalDependencies"]
            ),
            (
                &json!(["inner", "ally"]),
                &json!({ "ally": "1.0.0" }),
                &json!({ "inner": "1.0.0" })
            ),
            "{how} wrote:\n{locked}"
        );
        for (path, optional) in [
            ("inner", Some(true)),
            ("inner/node_modules/deep", Some(true)),
            ("ally", None),
        ] {
            assert_eq!(
                packages[format!("node_modules/bundler/node_modules/{path}")]["optional"].as_bool(),
                optional,
                "{how} wrote `optional` on {path}:\n{locked}"
            );
        }
    };
    for args in [&["install"][..], &["install", "--lockfile-only"]] {
        let project = registry.project();
        project.write("package.json", &manifest(&["bundler@1.0.0"]));
        project.nub(args);
        check(&project, &format!("nub {args:?}"));
        if args == ["install"] {
            assert_eq!(project.load("bundler"), "deep");
            project.write("package.json", &manifest(&["bundler@1.0.0", "extra@1.0.0"]));
            project.nub(&["install", "--lockfile-only"]);
            check(&project, "a re-resolve from that lock");

            // npm lists none of it for a package that it hasn't unpacked, such as one for
            // another platform.
            let mut lock: Value = serde_json::from_str(&project.read("package-lock.json")).unwrap();
            let packages = lock["packages"].as_object_mut().unwrap();
            packages.retain(|path, _| !path.starts_with("node_modules/bundler/"));
            project.write("package-lock.json", &lock.to_string());
            project.write("package.json", &manifest(&["bundler@1.0.0"]));
            project.nub(&["install", "--lockfile-only"]);
            check(&project, "a re-resolve from a lock without the bundle");
        }
    }
}

/// No override reaches the copy that a package ships in its tarball. An install after one
/// was added keeps that copy, and the lockfile it writes installs frozen.
#[test]
fn an_override_added_beside_a_bundle_installs_frozen() {
    const DIRECT: &[&str] = &["host@1.0.0", "other@1.0.0"];
    let requires = |spec| Package {
        spec,
        dependencies: &["leaf@1.0.0"],
        source: "module.exports = require('leaf');",
        ..Default::default()
    };
    let leaf = |spec| Package {
        spec,
        source: "module.exports = 'from the registry';",
        ..Default::default()
    };
    let registry = Registry::start(&[
        Package {
            bundled: &["leaf@1.0.0"],
            ..requires("host@1.0.0")
        },
        requires("other@1.0.0"),
        leaf("leaf@1.0.0"),
        leaf("leaf@2.0.0"),
    ]);
    let url = |spec: &str| {
        let (name, version) = split(spec);
        format!("{}{}", registry.url, archive_path(name, version))
    };
    let entry = |spec: &str, meta: Value| json!([spec, url(spec), meta, registry.integrity[spec]]);
    let edge = json!({ "dependencies": { "leaf": "1.0.0" } });
    // As Bun writes it. Nub has no entry for a bundle in a new `bun.lock`.
    let bun = json!({
        "lockfileVersion": 1,
        "workspaces": { "": { "name": "app", "dependencies": ranges(DIRECT) } },
        "packages": {
            "host": entry("host@1.0.0", edge.clone()),
            "leaf": entry("leaf@1.0.0", json!({})),
            "other": entry("other@1.0.0", edge),
            "host/leaf": entry("leaf@1.0.0", json!({ "bundled": true })),
        },
    });
    for (manager, field) in [
        ("npm@11.6.2", "overrides"),
        ("bun@1.3.14", "overrides"),
        ("pnpm@10.0.0", "resolutions"),
    ] {
        for value in [url("leaf@2.0.0"), "2.0.0".to_string()] {
            let project = registry.project();
            let mut manifest = json!({
                "name": "app", "version": "1.0.0", "packageManager": manager,
                "dependencies": ranges(DIRECT),
            });
            project.write("package.json", &manifest.to_string());
            if manager.starts_with("bun") {
                project.write("bun.lock", &bun.to_string());
            }
            project.nub(&["install"]);
            manifest[field] = json!({ "leaf": value });
            project.write("package.json", &manifest.to_string());
            project.nub_outside_ci(&["install"]);
            std::fs::remove_dir_all(project.dir.join("node_modules")).unwrap();
            project.nub(&["install", "--frozen-lockfile"]);
            assert_eq!(project.load("host"), "leaf", "{manager}, {field}: {value}");
        }
    }
}

/// Bun lists what a package depends on itself beside what its tarball ships, and only the
/// latter stays as it is when the project changes.
#[test]
fn what_a_bundler_depends_on_itself_is_locked_anew_in_a_bun_lockfile() {
    let exports = |spec, dependencies, source| Package {
        spec,
        dependencies,
        source,
        ..Default::default()
    };
    let registry = Registry::start(&[
        Package {
            bundled: &["kit@1.0.0"],
            ..exports(
                "host@1.0.0",
                &["kit@1.0.0", "leaf@1.0.0"],
                "module.exports = require('leaf');",
            )
        },
        // Finds the `leaf` that is installed for `host`.
        Package {
            peers: &["leaf@^1.0.0"],
            meta_peers: &["leaf"],
            ..exports("kit@1.0.0", &[], "")
        },
        exports("other@1.0.0", &[], ""),
        exports(
            "leaf@1.0.0",
            &["twig@1.0.0"],
            "module.exports = require('twig');",
        ),
        exports("leaf@2.0.0", &[], "module.exports = 'leaf 2';"),
        exports("leaf@3.0.0", &[], "module.exports = 'leaf 3';"),
        exports("twig@1.0.0", &[], "module.exports = 'twig';"),
    ]);
    let entry = |spec: &str, meta: Value| {
        let (name, version) = split(spec);
        let url = format!("{}{}", registry.url, archive_path(name, version));
        json!([spec, url, meta, registry.integrity[spec]])
    };
    let kit = json!({
        "peerDependencies": { "leaf": "^1.0.0" }, "optionalPeers": ["leaf"], "bundled": true,
    });
    let direct = json!({ "host": "1.0.0", "leaf": "2.0.0" });
    let lock = json!({
        "lockfileVersion": 1,
        "workspaces": { "": { "name": "app", "dependencies": direct } },
        "packages": {
            "host": entry("host@1.0.0", json!({
                "dependencies": { "kit": "1.0.0", "leaf": "1.0.0" },
            })),
            "leaf": entry("leaf@2.0.0", json!({})),
            "twig": entry("twig@1.0.0", json!({})),
            "host/kit": entry("kit@1.0.0", kit),
            "host/leaf": entry("leaf@1.0.0", json!({ "dependencies": { "twig": "1.0.0" } })),
        },
    });
    for (field, name, version, loads) in [
        ("dependencies", "other", "1.0.0", "twig"),
        ("overrides", "leaf", "3.0.0", "leaf 3"),
    ] {
        let project = registry.project();
        let mut manifest = json!({
            "name": "app", "version": "1.0.0", "packageManager": "bun@1.3.14",
            "dependencies": direct,
        });
        project.write("bun.lock", &lock.to_string());
        manifest[field][name] = json!(version);
        project.write("package.json", &manifest.to_string());
        for args in [&["install"][..], &["install", "--frozen-lockfile"]] {
            project.nub_outside_ci(args);
            assert_eq!(project.load("host"), loads, "{field}, {args:?}");
            std::fs::remove_dir_all(project.dir.join("node_modules")).unwrap();
        }
        let lock = project.read("bun.lock");
        assert!(lock.contains(r#""host/kit": ["kit@1.0.0""#), "{lock}");
    }
}

/// In the shared store a package reaches only what is linked beside it, and no fresh resolve
/// links what it lists as bundled. If its tarball lacks that, it loads the copy that something
/// else brings, as with each of the package managers.
#[test]
fn a_package_in_the_shared_store_loads_what_it_lists_as_bundled_and_lacks() {
    let package = |spec, manifest, source| Package {
        spec,
        manifest,
        source,
        ..Default::default()
    };
    let source = "module.exports = require('leaf');";
    let registry = Registry::start(&[
        Package {
            dependencies: &["leaf@1.0.0"],
            ..package(
                "lacks@1.0.0",
                r#"{ "bundleDependencies": ["leaf"] }"#,
                source,
            )
        },
        Package {
            dependencies: &["leaf@1.0.0"],
            ..package(
                "lacks-all@1.0.0",
                r#"{ "bundleDependencies": true }"#,
                source,
            )
        },
        Package {
            dependencies: &["leaf@1.0.0"],
            ..package("brings@1.0.0", "", "")
        },
        package("leaf@1.0.0", "", "module.exports = 'leaf 1';"),
    ]);
    for (file, manager) in FORMATS {
        let project = registry.project();
        project.depend(manager, &["lacks", "lacks-all", "brings"]);
        for args in [&["install"][..], &["install", "--frozen-lockfile"]] {
            project.nub_shared_store(args);
            for name in ["lacks", "lacks-all"] {
                assert_eq!(project.load(name), "leaf 1", "{name}, {file}, {args:?}");
            }
            std::fs::remove_dir_all(project.dir.join("node_modules")).unwrap();
        }
    }
}

/// A tarball can lack what its package lists as bundled. npm installs nothing for that, and
/// the package loads the copy that something else brings. So the copy stays when what brings
/// it is left out, also after the lockfile is written anew or for Bun.
#[test]
fn a_package_loads_what_it_lists_as_bundled_and_lacks_from_the_lockfile() {
    let package = |spec, dependencies, source| Package {
        spec,
        dependencies,
        source,
        ..Default::default()
    };
    let registry = Registry::start(&[
        Package {
            manifest: r#"{ "bundleDependencies": ["leaf"] }"#,
            ..package(
                "lacks@1.0.0",
                &["leaf@^1.0.0"],
                "module.exports = require('leaf');",
            )
        },
        package("brings@1.0.0", &["leaf@1.0.0"], ""),
        package("leaf@1.0.0", &[], "module.exports = 'leaf 1';"),
        package("other@1.0.0", &[], ""),
        package("third@1.0.0", &[], ""),
        Package {
            runs: true,
            ..package("bun@1.3.14", &[], "")
        },
    ]);
    for (project_of_it, section, leaves_it_out) in [
        ("app", "devDependencies", &["--prod"][..]),
        ("app", "optionalDependencies", &["--no-optional"]),
        ("lib", "dependencies", &["--filter", "app"]),
    ] {
        let project = registry.project();
        let mut manifests = json!({
            "app": { "name": "app", "version": "1.0.0", "dependencies": { "lacks": "1.0.0" } },
            "lib": { "name": "lib", "version": "1.0.0" },
        });
        manifests[project_of_it][section]["brings"] = json!("1.0.0");
        for (name, manifest) in manifests.as_object().unwrap() {
            project.write(
                &format!("packages/{name}/package.json"),
                &manifest.to_string(),
            );
        }
        project.write(
            "packages/app/index.js",
            "module.exports = require('lacks');",
        );
        project.write(
            "package.json",
            r#"{ "name": "root", "private": true, "workspaces": ["packages/*"],
                "packageManager": "npm@11.21.3" }"#,
        );
        let check = |step: &str| {
            for linker in ["isolated", "hoisted"] {
                let install = ["install", "--frozen-lockfile", "--node-linker", linker];
                project.nub(&[&install, leaves_it_out].concat());
                let loaded = project.load("./packages/app");
                assert_eq!(
                    loaded, "leaf 1",
                    "{section} of {project_of_it}, {step}, {linker}"
                );
                for dir in ["", "packages/app/", "packages/lib/"] {
                    let modules = project.dir.join(format!("{dir}node_modules"));
                    let _ = std::fs::remove_dir_all(modules);
                }
            }
        };
        let flags = |step: &str| {
            let lock: Value = serde_json::from_str(&project.read("package-lock.json")).unwrap();
            let flags = |name: &str| {
                let entry = &lock["packages"][format!("node_modules/{name}")];
                assert_eq!(entry["version"], "1.0.0", "{lock}");
                ["dev", "optional", "devOptional"].map(|flag| entry[flag] == true)
            };
            let of_it = ["devDependencies", "optionalDependencies", ""].map(|it| it == section);
            assert_eq!(flags("brings"), of_it, "{section}, {step}: {lock}");
            assert_eq!(flags("leaf"), [false; 3], "{section}, {step}: {lock}");
        };

        project.nub(&["install", "--lockfile-only"]);
        flags("locked");
        check("locked");
        project.nub(&["add", "other", "--filter", "app"]);
        assert_eq!(project.load("./packages/app"), "leaf 1", "{section}, added");
        flags("rewritten");
        check("rewritten");

        project.nub(&["pm", "use", "bun@1.3.14"]);
        let lock = project.read("bun.lock");
        assert!(
            lock.contains(r#"{ "dependencies": { "leaf": "^1.0.0" } }"#),
            "{lock}"
        );
        check("converted for Bun");
        // Bun has an entry for what a package lists, whether its tarball ships that or not.
        let leaf = lock
            .lines()
            .find(|line| line.starts_with(r#"    "leaf": "#))
            .unwrap();
        let marked = leaf.replace(r#""leaf": "#, r#""lacks/leaf": "#);
        let marked = marked.replace("{}", r#"{ "bundled": true }"#);
        project.write(
            "bun.lock",
            &lock.replace(leaf, &format!("{leaf}\n\n{marked}")),
        );
        check("locked by Bun");
        project.nub(&["add", "third", "--filter", "app"]);
        assert_eq!(project.load("./packages/app"), "leaf 1", "{section}, added");
        assert!(
            project.read("bun.lock").contains(&marked),
            "{}",
            project.read("bun.lock")
        );
        check("locked by Bun, rewritten");
    }

    // Nothing is locked for it where nothing brings it.
    let project = registry.project();
    project.write(
        "package.json",
        r#"{ "name": "app", "version": "1.0.0", "packageManager": "npm@11.21.3",
            "dependencies": { "lacks": "1.0.0" } }"#,
    );
    project.nub(&["install"]);
    project.nub(&["add", "other"]);
    let lock: Value = serde_json::from_str(&project.read("package-lock.json")).unwrap();
    let paths: Vec<&String> = lock["packages"].as_object().unwrap().keys().collect();
    assert_eq!(paths, ["", "node_modules/lacks", "node_modules/other"]);
}

/// A package for another platform isn't unpacked, so its bundle is unknown. npm then counts
/// the copy that something else brings as the package's own. One whose lockfile it writes
/// without an install is unpacked, and has its copy.
#[test]
fn a_bundler_for_another_platform_needs_the_copy_of_another() {
    let registry = Registry::start(&[
        Package {
            spec: "native@1.0.0",
            dependencies: &["leaf@^1.0.0"],
            bundled: &["leaf@1.0.0"],
            os: &["aix"],
            ..Default::default()
        },
        Package {
            spec: "brings@1.0.0",
            dependencies: &["leaf@1.0.0"],
            ..Default::default()
        },
        Package {
            spec: "leaf@1.0.0",
            ..Default::default()
        },
        Package {
            spec: "other@1.0.0",
            ..Default::default()
        },
    ]);
    for (args, flag, other) in [
        (&["install"][..], "devOptional", "dev"),
        (&["install", "--lockfile-only"], "dev", "devOptional"),
    ] {
        let project = registry.project();
        project.write(
            "package.json",
            r#"{ "name": "app", "version": "1.0.0", "packageManager": "npm@11.21.3",
                "optionalDependencies": { "native": "1.0.0" },
                "devDependencies": { "brings": "1.0.0" } }"#,
        );
        project.nub(args);
        for step in ["written", "rewritten"] {
            let written = project.read("package-lock.json");
            let lock: Value = serde_json::from_str(&written).unwrap();
            let leaf = &lock["packages"]["node_modules/leaf"];
            let flags = (leaf[flag].as_bool(), leaf[other].as_bool());
            assert_eq!(flags, (Some(true), None), "{args:?}, {step}: {written}");
            project.nub(&["add", "other"]);
        }
    }
}

/// npm marks what a tarball ships. One can lack what its package lists as bundled, which
/// then has the project's copy. npm also marks what a package depends on itself, without
/// listing it, if what it ships needs that too. An override applies to both.
#[test]
fn a_conversion_records_an_override_only_where_a_listed_dependency_is_shipped() {
    let package = |spec, dependencies| Package {
        spec,
        dependencies,
        ..Default::default()
    };
    let registry = Registry::start(&[
        Package {
            bundled: &["leaf@1.0.0"],
            ..package("ships@1.0.0", &["leaf@1.0.0"])
        },
        Package {
            manifest: r#"{ "bundleDependencies": ["leaf"] }"#,
            ..package("lacks@1.0.0", &["leaf@1.0.0"])
        },
        Package {
            manifest: r#"{ "bundleDependencies": ["kit"] }"#,
            files: &[
                (
                    "node_modules/kit/package.json",
                    r#"{ "name": "kit", "version": "1.0.0", "peerDependencies": { "leaf": "1.0.0" } }"#,
                ),
                ("node_modules/kit/index.js", ""),
            ],
            ..package("shares@1.0.0", &["kit@1.0.0", "leaf@1.0.0"])
        },
        Package {
            peers: &["leaf@1.0.0"],
            ..package("kit@1.0.0", &[])
        },
        package("leaf@1.0.0", &[]),
        package("leaf@2.0.0", &[]),
    ]);
    for (name, leaf, is_shipped) in [
        ("ships", "1.0.0", true),
        ("lacks", "1.0.0", false),
        ("shares", "2.0.0", false),
    ] {
        let project = registry.project();
        let mut manifest = json!({
            "name": "app", "version": "1.0.0", "packageManager": "npm@11.21.3",
            "dependencies": { name: "1.0.0", "leaf": leaf },
        });
        project.write("package.json", &manifest.to_string());
        project.nub(&["install"]);
        let mut lock: Value = serde_json::from_str(&project.read("package-lock.json")).unwrap();
        let copy = format!("/packages/node_modules~1{name}~1node_modules~1leaf");
        assert_eq!(lock.pointer(&copy).is_some(), name != "lacks", "{lock}");
        if name == "shares" {
            // Nub leaves out the mark that npm sets here.
            lock.pointer_mut(&copy).unwrap()["inBundle"] = json!(true);
            project.write("package-lock.json", &lock.to_string());
        }

        let selector = format!("{name}>leaf");
        manifest["overrides"] = json!({ &selector: "2.0.0" });
        project.write("package.json", &manifest.to_string());
        project.nub(&["pm", "use", "nub"]);
        let lock = project.read("nub.lock");
        assert_eq!(lock.contains(&selector), is_shipped, "{lock}");
        let frozen = ["install", "--frozen-lockfile"];
        if !is_shipped {
            project.nub_fails(&frozen);
            project.nub_outside_ci(&["install"]);
        }
        project.nub(&frozen);
    }
}

/// Bun also reads a workspace's catalogs at the top level of its `package.json`.
/// No other package manager does.
#[test]
fn a_bun_workspace_may_keep_its_catalogs_at_the_top_level() {
    let leaf = |spec| Package {
        spec,
        source: "module.exports = require('./package.json').version;",
        ..Default::default()
    };
    let registry = Registry::start(&[leaf("leaf@1.0.0"), leaf("leaf@2.0.0")]);
    let project = |manager: &str| {
        let project = registry.project();
        let manifest = json!({
            "name": "app", "version": "1.0.0", "private": true,
            "packageManager": manager,
            "workspaces": ["packages/*"],
            "catalog": { "leaf": "^1.0.0" },
            "dependencies": { "leaf": "catalog:" },
        });
        project.write("package.json", &manifest.to_string());
        project
    };

    let bun = project("bun@1.5.0");
    bun.nub(&["install"]);
    assert_eq!(bun.load("leaf"), "1.0.0");
    std::fs::remove_dir_all(bun.dir.join("node_modules")).unwrap();
    bun.nub(&["install", "--frozen-lockfile"]);
    assert_eq!(bun.load("leaf"), "1.0.0");

    let stderr = project("pnpm@10.34.4").nub_fails(&["install"]);
    assert!(stderr.contains("ERR_NUB_UNKNOWN_CATALOG"), "{stderr}");
}

/// Any `trustedDependencies` in `bun.lock` passes a frozen install, so a changed list
/// is no drift. Every other install records it, as `bun install` does.
#[test]
fn an_install_records_what_a_bun_project_trusts_now() {
    let registry = Registry::start(&["leaf@1.0.0", "other@1.0.0"].map(|spec| Package {
        spec,
        ..Default::default()
    }));
    let project = registry.project();
    let prefer = "install --prefer-frozen-lockfile";
    let lockfile_only = format!("{prefer} --lockfile-only");
    for (trusted, command, recorded) in [
        (
            json!(["leaf"]),
            "install --no-frozen-lockfile",
            Some("leaf"),
        ),
        (json!(["other"]), "install --frozen-lockfile", Some("leaf")),
        (json!(["other"]), prefer, Some("other")),
        (json!(null), &lockfile_only, None),
        (json!([]), prefer, Some("")),
        (json!(["leaf", "gone"]), prefer, Some("leaf")),
        (json!(null), prefer, None),
    ] {
        let manifest = json!({
            "name": "app", "version": "1.0.0", "private": true,
            "packageManager": "bun@1.5.0",
            "dependencies": ranges(&["leaf@1.0.0", "other@1.0.0"]),
            "trustedDependencies": trusted,
        });
        project.write("package.json", &manifest.to_string());
        project.nub(&command.split(' ').collect::<Vec<_>>());
        let lockfile = std::fs::read_to_string(project.dir.join("bun.lock")).unwrap();
        let list = lockfile.split_once("\"trustedDependencies\": [");
        let names = list.map(|(_, rest)| rest.split(']').next().unwrap());
        let name = names.map(|names| names.trim().trim_matches(&['"', ','][..]));
        assert_eq!(name, recorded, "{trusted}, {command}:\n{lockfile}");
    }
}

/// pnpm 12 lets a project keep settings in other files, and nest some of them
/// one level down. An install reads both, sees them change, and `add` writes to
/// the file and the place the catalog is in.
#[test]
fn a_pnpm_12_project_keeps_its_settings_where_pnpm_12_lets_it() {
    let tool = |spec, source| Package {
        spec,
        dependencies: &["leaf@1.0.0"],
        source,
        ..Default::default()
    };
    let leaf = |spec, source| Package {
        spec,
        source,
        ..Default::default()
    };
    let registry = Registry::start(&[
        tool(
            "tool@1.0.0",
            "module.exports = `tool 1 ${require('leaf')}`;",
        ),
        tool(
            "tool@2.0.0",
            "module.exports = `tool 2 ${require('leaf')}`;",
        ),
        leaf("leaf@1.0.0", "module.exports = 'leaf 1';"),
        leaf("leaf@2.0.0", "module.exports = 'leaf 2';"),
        leaf("extra@1.0.0", ""),
    ]);
    let project = registry.project();
    let manifest = json!({
        "name": "app", "version": "1.0.0", "private": true, "packageManager": "pnpm@12.30.1",
        "dependencies": { "tool": "catalog:" },
    });
    project.write("package.json", &manifest.to_string());
    project.write(
        "pnpm-workspace.yaml",
        "include:\n  ./conf/versions.yaml: [catalog, catalog.unused, overrides]\n",
    );
    std::fs::create_dir(project.dir.join("conf")).unwrap();
    let versions = |tool: &str| {
        format!(
            "overrides:\n  rules:\n    leaf: 2.0.0\ncatalog:\n  unused: ignore\n  entries:\n    tool: {tool}\n"
        )
    };
    project.write("conf/versions.yaml", &versions("1.0.0"));
    project.nub(&["install"]);
    assert_eq!(project.load("tool"), "tool 1 leaf 2");

    project.write("conf/versions.yaml", &versions("2.0.0"));
    let stderr = project.nub_fails(&["install", "--frozen-lockfile"]);
    assert!(stderr.contains("ERR_NUB_OUTDATED_LOCKFILE"), "{stderr}");
    project.nub(&["install", "--no-frozen-lockfile"]);
    assert_eq!(project.load("tool"), "tool 2 leaf 2");

    project.nub(&["add", "--save-catalog", "extra@1.0.0"]);
    let written = std::fs::read_to_string(project.dir.join("conf/versions.yaml")).unwrap();
    assert!(
        written.starts_with(&versions("2.0.0")) && written.contains("\n    extra: "),
        "{written}"
    );
}

/// `permissions` outranks `allowBuilds` in pnpm 12, which began to read it, its
/// `rules` and `include` in different releases. A project gets no build that its
/// own pnpm would not run.
#[test]
fn permissions_decide_a_build_where_the_pinned_pnpm_reads_them() {
    let registry = Registry::start(&[Package {
        spec: "addon@1.0.0",
        builds: true,
        ..Default::default()
    }]);
    let permit = "permissions:\n  addon:\n    build: true\n";
    let deny = "allowBuilds:\n  addon: true\npermissions:\n  addon:\n    build: false\n";
    let rules = "permissions:\n  rules:\n    addon:\n      build: true\n";
    let include = "include:\n  ./builds.yaml: [allowBuilds]\n";
    for (pin, settings, read, builds) in [
        ("pnpm@12.30.1", permit, true, true),
        ("pnpm@12.30.1", deny, true, false),
        ("pnpm@11.29.1", permit, false, false),
        ("pnpm@11.29.1", deny, false, true),
        ("pnpm@12.10.0", permit, false, false),
        ("pnpm@12.14.0", include, false, false),
        ("pnpm@12.15.0", include, true, true),
        ("pnpm@12.23.0", rules, true, false),
        ("pnpm@12.24.0", rules, true, true),
    ] {
        let project = registry.project();
        project.write(
            "package.json",
            &json!({
                "name": "app", "version": "1.0.0", "private": true, "packageManager": pin,
                "dependencies": { "addon": "1.0.0" },
            })
            .to_string(),
        );
        project.write("builds.yaml", "allowBuilds:\n  addon: true\n");
        project.write(
            "pnpm-workspace.yaml",
            &format!("strictDepBuilds: false\n{settings}"),
        );
        let out = project.run(&["install"]);
        let said = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "{pin}\n{settings}\n{said}");
        assert_eq!(
            project.dir.join("node_modules/addon/built").exists(),
            builds,
            "{pin}\n{settings}"
        );
        assert_eq!(
            !said.contains("is not read; it needs pnpm 12.1"),
            read,
            "{pin}\n{settings}\n{said}"
        );
    }
}

const APP_WITH_ADDON: &str = r#"{
    "name": "app", "version": "1.0.0", "private": true,
    "dependencies": { "addon": "1.0.0" }, "allowScripts": { "addon": true }
}"#;

/// The shared store is a cache. An entry it lost comes back as the package was
/// published, so its build is owed again though nothing in the project changed.
#[test]
fn a_package_put_back_in_the_shared_store_is_built_again() {
    let registry = Registry::start(&[Package {
        spec: "addon@1.0.0",
        builds: true,
        ..Default::default()
    }]);
    for npmrc in ["", "side-effects-cache=false\n"] {
        let project = registry.project();
        let registry_line = std::fs::read_to_string(project.dir.join(".npmrc")).unwrap();
        project.write(".npmrc", &format!("{registry_line}{npmrc}"));
        project.write("package.json", APP_WITH_ADDON);
        let built = project.dir.join("node_modules/addon/built");
        project.nub_shared_store(&["install"]);
        assert!(built.exists(), "control: the build is allowed to run");

        std::fs::remove_dir_all(project.home.join(".cache")).unwrap();
        project.nub_shared_store(&["install"]);

        assert!(built.exists(), "{npmrc:?}: the package was left unbuilt");
    }
}

/// The projects build in one directory, the package's in the shared store.
#[test]
fn installs_that_need_the_same_build_run_it_once() {
    let registry = Registry::start(&[Package {
        spec: "addon@1.0.0",
        postinstall: "const fs = require('fs');\n\
                      fs.appendFileSync(process.env.BUILDS, 'start ');\n\
                      setTimeout(() => {\n\
                        fs.writeFileSync('built', '');\n\
                        fs.appendFileSync(process.env.BUILDS, 'end ');\n\
                      }, 1500);\n",
        ..Default::default()
    }]);
    let log = registry.root.join("builds.log");
    let projects = [registry.project(), registry.project()];
    let installs = projects.each_ref().map(|project| {
        project.write("package.json", APP_WITH_ADDON);
        project
            .command(&["install"])
            .env("CI", "false")
            .env("BUILDS", &log)
            .spawn()
            .unwrap()
    });
    for (project, mut install) in projects.iter().zip(installs) {
        assert!(install.wait().unwrap().success());
        assert!(project.dir.join("node_modules/addon/built").exists());
    }
    assert_eq!(std::fs::read_to_string(&log).unwrap(), "start end ");
}

/// Install scripts that download a file skip the download when the file exists,
/// so one that a failed build left half written would stay, for every project.
#[test]
fn a_build_after_a_failed_one_starts_from_the_package_as_published() {
    let registry = Registry::start(&[Package {
        spec: "addon@1.0.0",
        postinstall: "const fs = require('fs');\n\
                      if (fs.existsSync('tool')) process.exit(0);\n\
                      fs.writeFileSync('tool', 'half');\n\
                      if (process.env.CUT_SHORT) process.exit(1);\n\
                      fs.writeFileSync('tool', 'whole');\n",
        ..Default::default()
    }]);
    let projects = [registry.project(), registry.project()];
    for project in &projects {
        project.write("package.json", APP_WITH_ADDON);
    }
    let failed = projects[0]
        .command(&["install"])
        .env("CI", "false")
        .env("CUT_SHORT", "1")
        .output()
        .unwrap();
    assert!(!failed.status.success(), "control: the build fails");

    for project in &projects {
        project.nub_shared_store(&["install"]);
        let tool = project.dir.join("node_modules/addon/tool");
        assert_eq!(std::fs::read_to_string(tool).unwrap(), "whole");
    }
}

/// A hoisted tree keeps one directory for a package across its versions, so what
/// a failed build left beside it may be of another version.
#[test]
fn a_failed_build_does_not_bring_an_older_version_back() {
    let addon = |spec: &'static str| Package {
        spec,
        postinstall: "process.exit(process.env.CUT_SHORT ? 1 : 0);\n",
        ..Default::default()
    };
    let registry = Registry::start(&[addon("addon@1.0.0"), addon("addon@2.0.0")]);
    let project = registry.project();
    let npmrc = std::fs::read_to_string(project.dir.join(".npmrc")).unwrap();
    project.write(".npmrc", &format!("{npmrc}node-linker=hoisted\n"));
    project.write("package.json", APP_WITH_ADDON);
    let failed = project
        .command(&["install"])
        .env("CUT_SHORT", "1")
        .output()
        .unwrap();
    assert!(!failed.status.success(), "control: the build fails");

    let newer = APP_WITH_ADDON.replace(r#""addon": "1.0.0""#, r#""addon": "2.0.0""#);
    project.write("package.json", &newer);
    project.nub(&["install", "--no-frozen-lockfile"]);

    assert_eq!(project.tree()["/addon"], "2.0.0");
}

/// The script goes on after its own install failed half-way, and so does the
/// outer install, which must not record the tree as the one it linked.
#[test]
fn a_failed_install_inside_a_script_leaves_the_tree_unfinished() {
    let registry = Registry::start(&[
        Package {
            spec: "dep@1.0.0",
            ..Default::default()
        },
        Package {
            spec: "dep@2.0.0",
            postinstall: "process.exit(1);\n",
            ..Default::default()
        },
    ]);
    let project = registry.project();
    project.write(
        "nest.js",
        "if (process.env.NEST) require('child_process').spawnSync(\n\
         process.env.NEST, ['add', 'dep@2.0.0'], { stdio: 'inherit' });\n",
    );
    project.write(
        "package.json",
        r#"{
            "name": "app", "version": "1.0.0", "private": true,
            "dependencies": { "dep": "1.0.0" }, "allowScripts": { "dep": true },
            "scripts": { "postinstall": "node nest.js" }
        }"#,
    );
    let installed = || {
        let manifest = project.dir.join("node_modules/dep/package.json");
        let manifest = std::fs::read(manifest).unwrap();
        serde_json::from_slice::<Value>(&manifest).unwrap()["version"].clone()
    };
    let outer = project
        .command(&["install", "--no-frozen-lockfile"])
        .env("NEST", scratch::nub_binary())
        .output()
        .unwrap();
    assert!(outer.status.success(), "{outer:?}");
    assert_eq!(installed(), "2.0.0", "control: the tree changed");

    let manifest = std::fs::read_to_string(project.dir.join("package.json")).unwrap();
    assert!(!manifest.contains("2.0.0"), "control: the add was undone");
    project.nub_shared_store(&["install"]);

    assert_eq!(installed(), "1.0.0");
}

/// npm installs what a linked `file:` directory's `package.json` declares as
/// the install read it. A `prepare` there that adds a dependency edits it after
/// that read, so the next install installs the dependency.
#[test]
fn a_dependency_a_linked_directory_adds_while_it_builds_is_installed_next() {
    let registry = Registry::start(&[
        Package {
            spec: "one@1.0.0",
            ..Default::default()
        },
        Package {
            spec: "two@1.0.0",
            ..Default::default()
        },
    ]);
    let project = registry.project();
    std::fs::create_dir_all(project.dir.join("dep")).unwrap();
    project.write(
        "dep/add.js",
        "const fs = require('fs');\n\
         const manifest = JSON.parse(fs.readFileSync('package.json'));\n\
         manifest.dependencies = { two: '1.0.0' };\n\
         fs.writeFileSync('package.json', JSON.stringify(manifest));\n",
    );
    project.write(
        "dep/package.json",
        r#"{"name":"dep","version":"1.0.0","scripts":{"prepare":"node add.js"}}"#,
    );
    project.write(
        "package.json",
        r#"{"name":"app","version":"1.0.0","private":true,
            "dependencies":{"dep":"file:./dep","one":"1.0.0"}}"#,
    );
    project.write(
        "package-lock.json",
        r#"{"name":"app","version":"1.0.0","lockfileVersion":3,"requires":true,"packages":{"":{"name":"app","version":"1.0.0"}}}"#,
    );
    let two = project.dir.join("dep/node_modules/two");

    project.nub_shared_store(&["install"]);
    assert!(!two.exists(), "control: added after the install read it");
    project.nub_shared_store(&["install"]);

    assert!(two.exists(), "the next install installs it");
}

/// `"lib": "./lib"` is the folder to every package manager. So is
/// `"deep": "vendor/deep/lib"` to npm and pnpm, and `"packed": "packed.tgz"` is
/// the tarball to npm and Bun; the others look for a dist-tag of that name and
/// find none. A frozen install took them from the lockfile while anything that
/// resolved asked the registry for each. `update --latest` and `outdated` did
/// that for every local dependency, `file:` ones too.
#[test]
fn a_bare_path_is_installed_from_disk() {
    let registry = Registry::start(&[
        Package {
            spec: "dep@1.0.0",
            ..Default::default()
        },
        Package {
            spec: "other@1.0.0",
            ..Default::default()
        },
        Package {
            spec: "protocol@1.0.0",
            ..Default::default()
        },
    ]);
    // pnpm links the folder. npm links a `file:` folder too, and Bun copies it.
    for (file, manager, lib) in [
        ("nub.lock", "", "link:"),
        ("pnpm-lock.yaml", "pnpm@10.34.9", "link:"),
        ("package-lock.json", "npm@11.0.0", "\"link\": true"),
        ("bun.lock", "bun@1.3.0", "file:"),
    ] {
        let project = registry.project();
        for (name, dir) in [
            ("lib", "lib"),
            ("deep", "vendor/deep/lib"),
            ("packed", "packed"),
            ("protocol", "protocol"),
            ("home", "../home/lib"),
        ] {
            let source = project.dir.join(dir);
            std::fs::create_dir_all(&source).unwrap();
            let manifest = json!({
                "name": name, "version": "1.2.3", "dependencies": { "dep": "^1.0.0" },
            });
            std::fs::write(source.join("package.json"), manifest.to_string()).unwrap();
        }
        let status = scratch::command("tar")
            .args(["-czf", "packed.tgz", "packed"])
            .current_dir(&project.dir)
            .status()
            .expect("spawn tar");
        assert!(status.success());
        let local = [
            ("lib", "./lib"),
            ("deep", "vendor/deep/lib"),
            ("packed", "packed.tgz"),
            ("protocol", "file:./protocol"),
            ("home", "~/lib"),
        ];
        let mut manifest = json!({
            "name": "app", "version": "1.0.0", "private": true,
            "dependencies": BTreeMap::from(local),
        });
        if !manager.is_empty() {
            manifest["packageManager"] = manager.into();
        }
        project.write("package.json", &manifest.to_string());
        let read = |file: &str| std::fs::read_to_string(project.dir.join(file)).unwrap();
        let installed = |command: &str| {
            let declared: Value = serde_json::from_str(&read("package.json")).unwrap();
            for (name, spec) in local {
                let manifest: Value =
                    serde_json::from_str(&read(&format!("node_modules/{name}/package.json")))
                        .unwrap();
                assert_eq!(manifest["version"], "1.2.3", "{file}: {command}: {name}");
                assert_eq!(declared["dependencies"][name], spec, "{file}: {command}");
            }
        };

        project.nub(&["install"]);
        installed("install");
        let locked = read(file);
        assert!(locked.contains(lib), "{file}:\n{locked}");
        assert!(locked.contains("../home/lib"), "{file}:\n{locked}");
        for command in [
            &["install", "--frozen-lockfile"][..],
            &["add", "other"],
            &["update"],
            &["update", "--latest"],
        ] {
            project.nub(command);
            installed(&command.join(" "));
        }
        // `add` saves a folder as the project's package manager reads one.
        project.nub(&["add", "added@vendor/deep/lib"]);
        let declared: Value = serde_json::from_str(&read("package.json")).unwrap();
        let protocol = if lib == "link:" { lib } else { "file:" };
        let saved = format!("{protocol}vendor/deep/lib");
        assert_eq!(declared["dependencies"]["added"], saved, "{file}");
        let outdated = project.run(&["outdated"]);
        let stderr = String::from_utf8_lossy(&outdated.stderr);
        assert!(!stderr.contains("not found"), "{file}: {stderr}");

        // Only a version the command names replaces the source.
        project.nub(&["update", "protocol@1.0.0"]);
        let declared: Value = serde_json::from_str(&read("package.json")).unwrap();
        assert_eq!(declared["dependencies"]["protocol"], "1.0.0", "{file}");
    }
}

/// The lockfile has `file:/abs/lib` from the project, as npm, pnpm and Bun record it. Bun
/// alone spells an archive as `package.json` does. Up to 0.11.8 the root project's were
/// recorded as they are: a frozen install takes such a lockfile, and a plain one corrects it.
#[test]
fn an_absolute_path_is_recorded_from_the_project() {
    let registry = Registry::start(&[]);
    for (file, manager) in [
        ("nub.lock", ""),
        ("pnpm-lock.yaml", "pnpm@11.29.1"),
        ("package-lock.json", "npm@11.20.0"),
        ("bun.lock", "bun@1.4.0"),
    ] {
        let project = registry.project();
        for name in ["lib", "packed"] {
            let source = project.home.join("outside").join(name);
            std::fs::create_dir_all(&source).unwrap();
            let manifest = json!({ "name": name, "version": "1.0.0" });
            std::fs::write(source.join("package.json"), manifest.to_string()).unwrap();
            let module = format!("module.exports = '{name}'");
            std::fs::write(source.join("index.js"), module).unwrap();
        }
        let status = scratch::command("tar")
            .args(["-czf", "packed.tgz", "packed"])
            .current_dir(project.home.join("outside"))
            .status()
            .expect("spawn tar");
        assert!(status.success());
        let home = project.home.to_str().unwrap().replace('\\', "/");
        let mut manifest = json!({
            "name": "app", "version": "1.0.0", "private": true,
            "dependencies": {
                "lib": format!("file:{home}/outside/lib"),
                "packed": format!("file:{home}/outside/packed.tgz"),
            },
        });
        if !manager.is_empty() {
            manifest["packageManager"] = manager.into();
        }
        project.write("package.json", &manifest.to_string());
        let installs = |args: &[&str], want: &str| {
            project.nub_outside_ci(args);
            assert_eq!(project.load("lib"), "lib", "{file}: {args:?}");
            assert_eq!(project.load("packed"), "packed", "{file}: {args:?}");
            assert_eq!(project.read(file), want, "{file}: {args:?}");
        };

        project.nub(&["install", "--no-frozen-lockfile"]);
        let locked = project.read(file);
        let [lib, packed] = match file {
            "package-lock.json" => [
                r#""resolved": "../home/outside/lib""#.to_string(),
                r#""resolved": "file:../home/outside/packed.tgz""#.to_string(),
            ],
            "bun.lock" => [
                "lib@file:../home/outside/lib".to_string(),
                format!("packed@{home}/outside/packed.tgz"),
            ],
            _ => ["lib", "packed.tgz"].map(|it| format!("version: file:../home/outside/{it}")),
        };
        assert!(locked.contains(&lib), "{file}:\n{locked}");
        assert!(locked.contains(&packed), "{file}:\n{locked}");
        installs(&["install", "--frozen-lockfile"], &locked);

        let older = ["file:", "directory: "]
            .iter()
            .fold(locked.clone(), |text, at| {
                text.replace(&format!("{at}../home"), &format!("{at}{home}"))
            });
        assert_ne!(older, locked, "{file}");
        let modules = project.dir.join("node_modules");
        let state = modules.join(".store/.nub-state/fresh.json");
        for by_the_older_version in [false, true] {
            project.write(file, &older);
            std::fs::remove_dir_all(&modules).unwrap();
            installs(&["install", "--frozen-lockfile"], &older);
            if by_the_older_version {
                let text = std::fs::read_to_string(&state).unwrap();
                let mut json: Value = serde_json::from_str(&text).unwrap();
                let behind = json.as_object_mut().unwrap().remove("lockfile_behind");
                assert_eq!(behind, Some(true.into()), "{file}");
                json["local_drift_accepted"] = false.into();
                json["layout"]["links_revision"] = 5.into();
                std::fs::write(&state, json.to_string()).unwrap();
            }
            installs(&["install"], &locked);
        }
    }
}

/// The lockfile keeps the path an override gives as it is written, as pnpm's
/// does, and a frozen install finds the two in agreement.
#[test]
fn an_override_can_name_a_bare_path() {
    let registry = Registry::start(&[Package {
        spec: "lib@1.0.0",
        ..Default::default()
    }]);
    for (file, manager) in [("nub.lock", ""), ("pnpm-lock.yaml", "pnpm@10.34.9")] {
        let project = registry.project();
        std::fs::create_dir_all(project.dir.join("lib")).unwrap();
        project.write(
            "lib/package.json",
            r#"{ "name": "lib", "version": "1.2.3" }"#,
        );
        let mut manifest = json!({
            "name": "app", "version": "1.0.0", "private": true,
            "dependencies": { "lib": "^1.0.0" },
        });
        if manager.is_empty() {
            manifest["overrides"] = json!({ "lib": "./lib" });
        } else {
            manifest["packageManager"] = manager.into();
            manifest["pnpm"] = json!({ "overrides": { "lib": "./lib" } });
        }
        project.write("package.json", &manifest.to_string());
        for command in [&["install"][..], &["install", "--frozen-lockfile"]] {
            project.nub(command);
            let read = |file: &str| std::fs::read_to_string(project.dir.join(file)).unwrap();
            let installed: Value =
                serde_json::from_str(&read("node_modules/lib/package.json")).unwrap();
            assert_eq!(installed["version"], "1.2.3", "{file}: {command:?}");
            let locked = read(file);
            assert!(locked.contains("specifier: ./lib"), "{file}:\n{locked}");
        }
    }
}

/// A login in `resolved` says how to reach the archive and not which one it is,
/// so npm installs such an entry. An address of another archive is refused, and
/// the message leaves the login out.
#[test]
fn a_login_in_a_locked_address_does_not_make_it_another_address() {
    let registry = Registry::start(&[Package {
        spec: "dep@1.0.0",
        source: "module.exports = 'dep'",
        ..Default::default()
    }]);
    let project = registry.project();
    project.write(
        "package.json",
        r#"{"name":"app","version":"1.0.0","dependencies":{"dep":"1.0.0"}}"#,
    );
    let lockfile = registry
        .lockfile(LockfileKind::Npm, &["dep@1.0.0"], &["dep@1.0.0"])
        .replace("http://", "http://reader:hunter2@");

    project.write(
        "package-lock.json",
        &lockfile.replace("/dep/-/", "/other/-/"),
    );
    let refused = project.nub_fails(&["install", "--frozen-lockfile"]);
    assert!(refused.contains("TARBALL_URL_MISMATCH"), "{refused}");
    assert!(!refused.contains("hunter2"), "{refused}");

    project.write("package-lock.json", &lockfile);
    project.nub(&["install", "--frozen-lockfile"]);
    assert_eq!(project.load("dep"), "dep");
}

/// The version of `loglevel` beside the package at `from` in the store, where that
/// package's import finds it.
fn loglevel_beside(project: &Project, from: &str) -> Option<String> {
    let package = project.dir.join("node_modules").join(from);
    let package = std::fs::canonicalize(package).unwrap();
    let linked = package.parent().unwrap().join("loglevel/package.json");
    let manifest = std::fs::read_to_string(linked).ok()?;
    let manifest: Value = serde_json::from_str(&manifest).unwrap();
    Some(manifest["version"].as_str().unwrap().to_string())
}

/// `loglevel-plugin-prefix` imports `loglevel` and names it nowhere, which the
/// compatibility database makes up for. No package manager knows of that link, so no
/// lockfile gets it, and every install makes it, whoever wrote the lockfile.
#[test]
fn a_link_from_the_compatibility_database_is_in_the_tree_and_in_no_lockfile() {
    let registry = Registry::start(&[
        Package {
            spec: "loglevel-plugin-prefix@0.8.4",
            source: "module.exports = 'prefix'",
            ..Default::default()
        },
        Package {
            spec: "loglevel@1.9.2",
            source: "module.exports = 'loglevel'",
            ..Default::default()
        },
        Package {
            spec: "loglevel@1.8.0",
            source: "module.exports = 'older'",
            ..Default::default()
        },
        Package {
            spec: "holder@1.0.0",
            dependencies: &["loglevel-plugin-prefix@0.8.4", "loglevel@1.8.0"],
            ..Default::default()
        },
    ]);
    let specs = ["loglevel-plugin-prefix@0.8.4", "loglevel@1.9.2"];
    let linked = loglevel_beside;
    let prefix = "loglevel-plugin-prefix";

    for (manager, lockfile) in [
        (None, "nub.lock"),
        (Some("pnpm@10.34.10"), "pnpm-lock.yaml"),
        (Some("npm@11.21.3"), "package-lock.json"),
        (Some("bun@1.5.0"), "bun.lock"),
    ] {
        let project = registry.project();
        let mut manifest = json!({ "name": "app", "version": "1.0.0" });
        manifest["dependencies"] = ranges(&specs).into();
        if let Some(manager) = manager {
            manifest["packageManager"] = manager.into();
        }
        project.write("package.json", &manifest.to_string());
        project.nub_outside_ci(&["install"]);
        assert_eq!(
            linked(&project, prefix).as_deref(),
            Some("1.9.2"),
            "{lockfile}"
        );
        let written = project.read(lockfile);
        assert!(!written.contains("optionalDependencies"), "{written}");

        // Only the install state knows of the database, as no file changes with it.
        let again = project.nub_outside_ci(&["install"]);
        assert!(again.contains("Already up to date"), "{lockfile}: {again}");
        let mut without = project.command(&["install"]);
        without.env("npm_config_ignore_compatibility_db", "true");
        let out = without.env("CI", "false").output().unwrap();
        assert!(out.status.success(), "{lockfile}: {out:?}");
        assert_eq!(linked(&project, prefix), None, "{lockfile}");
        assert_eq!(project.read(lockfile), written);

        std::fs::remove_dir_all(project.dir.join("node_modules")).unwrap();
        project.nub(&["install", "--frozen-lockfile"]);
        assert_eq!(
            linked(&project, prefix).as_deref(),
            Some("1.9.2"),
            "{lockfile}"
        );
    }

    for kind in [LockfileKind::Npm, LockfileKind::Pnpm, LockfileKind::Yarn] {
        let project = registry.project();
        let manifest = json!({ "name": "app", "version": "1.0.0", "dependencies": ranges(&specs) });
        project.write("package.json", &manifest.to_string());
        project.write(kind.filename(), &registry.lockfile(kind, &specs, &specs));
        project.nub(&["install", "--frozen-lockfile"]);
        assert_eq!(
            linked(&project, prefix).as_deref(),
            Some("1.9.2"),
            "{kind:?}"
        );
    }

    let project = registry.project();
    let manifest = json!({
        "name": "app", "version": "1.0.0",
        "dependencies": ranges(&["holder@1.0.0"]),
        "devDependencies": ranges(&["loglevel@1.9.2", "loglevel-plugin-prefix@0.8.4"]),
    });
    project.write("package.json", &manifest.to_string());
    project.nub(&["install", "--no-frozen-lockfile"]);
    assert_eq!(linked(&project, prefix).as_deref(), Some("1.9.2"));

    // Without the project's own `loglevel` the one beside the package's owner is left.
    std::fs::remove_dir_all(project.dir.join("node_modules")).unwrap();
    project.nub(&["install", "--frozen-lockfile", "--prod"]);
    let store = std::fs::read_dir(project.dir.join("node_modules/.store")).unwrap();
    let store = store.map(|entry| entry.unwrap().file_name().into_string().unwrap());
    let store: Vec<String> = store.filter(|name| name.starts_with("loglevel@")).collect();
    assert_eq!(store, ["loglevel@1.8.0"]);
    let nested = format!(".store/{prefix}@0.8.4/node_modules/{prefix}");
    assert_eq!(linked(&project, &nested).as_deref(), Some("1.8.0"));

    // In a flat tree the package finds what npm would give it, and gets no copy.
    std::fs::remove_dir_all(project.dir.join("node_modules")).unwrap();
    project.nub(&["install", "--frozen-lockfile", "--node-linker", "hoisted"]);
    let copies = project
        .dir
        .join("node_modules")
        .join(prefix)
        .join("node_modules");
    assert!(!copies.exists());
}

/// An install names its entries in the shared store while the downloads run, and links
/// them once more when they are done. A `loglevel` that only another platform installs is
/// a provider for neither pass. Were it one for the first, the second would put its link
/// into the entry that a project without any `loglevel` uses.
#[test]
fn a_package_for_another_platform_gets_no_link_from_the_compatibility_database() {
    let registry = Registry::start(&[
        Package {
            spec: "loglevel-plugin-prefix@0.8.4",
            ..Default::default()
        },
        Package {
            spec: "loglevel@1.9.2",
            os: &["aix"],
            ..Default::default()
        },
        Package {
            spec: "loglevel@1.8.0",
            ..Default::default()
        },
        Package {
            spec: "holder@1.0.0",
            dependencies: &["loglevel-plugin-prefix@0.8.4", "loglevel@1.8.0"],
            ..Default::default()
        },
    ]);
    let prefix = "loglevel-plugin-prefix";
    let manifest = |dependencies: &[&str], optional: &[&str]| {
        let manifest = json!({
            "name": "app", "version": "1.0.0",
            "dependencies": ranges(dependencies),
            "optionalDependencies": ranges(optional),
        });
        manifest.to_string()
    };
    for shared_store in [true, false] {
        let install = |project: &Project, args: &[&str]| match shared_store {
            true => project.nub_shared_store(args),
            false => drop(project.nub(args)),
        };
        let without = registry.project();
        without.write(
            "package.json",
            &manifest(&["loglevel-plugin-prefix@0.8.4"], &[]),
        );
        let with = registry.project();
        let dependencies = ["loglevel-plugin-prefix@0.8.4", "holder@1.0.0"];
        with.write(
            "package.json",
            &manifest(&dependencies, &["loglevel@1.9.2"]),
        );

        install(&with, &["install", "--no-frozen-lockfile"]);
        let locked = with.read("nub.lock");
        assert!(locked.contains("loglevel@1.9.2"), "{locked}");
        let found = loglevel_beside(&with, prefix);
        assert_eq!(found.as_deref(), Some("1.8.0"), "shared: {shared_store}");

        install(&without, &["install", "--no-frozen-lockfile"]);
        let found = loglevel_beside(&without, prefix);
        assert_eq!(found, None, "shared: {shared_store}");
    }
}

/// A yarn.lock written before Yarn 1.10 records no `integrity`, and Yarn 1
/// checks such a tarball against the SHA-1 after `#` in `resolved`. With
/// neither, the tarball goes in unchecked, and the warning names the lockfile.
#[test]
fn a_yarn_1_entry_without_integrity_is_checked_against_its_resolved_sha1() {
    let registry = Registry::start(&[Package {
        spec: "dep@1.0.0",
        ..Default::default()
    }]);
    let project = registry.project();
    project.write(
        "package.json",
        r#"{"name":"app","version":"1.0.0","dependencies":{"dep":"1.0.0"}}"#,
    );
    let lock = |fragment: &str| {
        let url = format!("{}dep/-/dep-1.0.0.tgz{fragment}", registry.url);
        let entry = format!("dep@1.0.0:\n  version \"1.0.0\"\n  resolved \"{url}\"\n");
        project.write("yarn.lock", &format!("# yarn lockfile v1\n\n\n{entry}"));
    };
    let installed = || project.dir.join("node_modules/dep/package.json").exists();

    lock("");
    let out = project.run(&["install", "--frozen-lockfile"]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{stderr}");
    assert!(
        stderr.contains("the lockfile records no integrity") && !stderr.contains("dist.integrity"),
        "{stderr}"
    );
    std::fs::remove_dir_all(project.dir.join("node_modules")).unwrap();

    lock(&format!("#{}", "0".repeat(40)));
    let refused = project.nub_fails(&["install", "--frozen-lockfile"]);
    assert!(!installed(), "{refused}");
    let actual: String = refused
        .split("got sha1-")
        .nth(1)
        .unwrap_or_else(|| panic!("names the tarball's SHA-1:\n{refused}"))
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '/' | '='))
        .collect();
    let digest = base64::engine::general_purpose::STANDARD
        .decode(actual)
        .unwrap();
    let hex: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();

    lock(&format!("#{hex}"));
    project.nub(&["install", "--frozen-lockfile"]);
    assert!(installed());
}

/// npm and Bun leave a locked package without a checksum as it is, and a pnpm
/// lockfile gets the one that is missing. A package pinned to another host than its
/// registry's gets one in all of them, since a frozen install refuses it without.
/// What the store holds changes none of this.
#[test]
fn a_missing_checksum_is_filled_by_the_lockfiles_format_and_not_by_the_store() {
    let specs = ["dep@1.0.0", "added@1.0.0"];
    let [registry, elsewhere] =
        ["exports.from = 'registry'", "exports.from = 'elsewhere'"].map(|source| {
            Registry::start(&specs.map(|spec| Package {
                spec,
                source,
                ..Default::default()
            }))
        });
    let added = &registry.integrity[specs[1]];
    for (file, fills) in [
        ("package-lock.json", false),
        ("bun.lock", false),
        ("pnpm-lock.yaml", true),
    ] {
        let mut project = registry.project();
        let manifest = json!({ "name": "app", "version": "1.0.0", "dependencies": ranges(&specs) });
        project.write("package.json", &manifest.to_string());
        let store = project.dir.with_extension("home");
        for (from, name, filled) in [
            (&registry, "registry", fills),
            (&elsewhere, "elsewhere", true),
        ] {
            let checksum = &from.integrity[specs[0]];
            let url = format!("{}dep/-/dep-1.0.0.tgz", from.url);
            let locked = |kind| from.lockfile(kind, &specs[..1], &specs[..1]);
            let lockfile = match file {
                "package-lock.json" => {
                    locked(LockfileKind::Npm).replace(&format!(r#""integrity":"{checksum}","#), "")
                }
                "pnpm-lock.yaml" => locked(LockfileKind::Pnpm).replace(
                    &format!("integrity: {checksum}"),
                    &format!("tarball: {url}"),
                ),
                _ => json!({
                    "lockfileVersion": 1,
                    "workspaces": { "": { "name": "app", "dependencies": ranges(&specs[..1]) } },
                    "packages": { "dep": ["dep@1.0.0", url, {}, ""] },
                })
                .to_string(),
            };
            assert!(!lockfile.contains(checksum), "{file} starts without it");

            project.home = store.clone();
            let [first, second] = ["first", "second"].map(|run| {
                project.write(file, &lockfile);
                project.nub_shared_store(&["install"]);
                assert_eq!(
                    project.load("dep"),
                    format!("{{ from: '{name}' }}"),
                    "{file}"
                );
                std::fs::remove_dir_all(project.dir.join("node_modules")).unwrap();
                let written = std::fs::read_to_string(project.dir.join(file)).unwrap();
                assert!(written.contains(added), "{name}, {run} run:\n{written}");
                assert_eq!(
                    written.contains(checksum),
                    filled,
                    "{name}, {run} run:\n{written}"
                );
                written
            });
            assert_eq!(first, second, "{file}, {name}");

            project.home = tmpdir();
            project.nub(&["install", "--frozen-lockfile"]);
            assert_eq!(
                project.load("dep"),
                format!("{{ from: '{name}' }}"),
                "{file}"
            );
            std::fs::remove_dir_all(project.dir.join("node_modules")).unwrap();
        }
    }
}

/// Two registries can hold other bytes for one version, and a lockfile without the
/// checksum doesn't tell them apart. The folder projects share has to.
#[test]
fn projects_on_two_registries_do_not_share_a_package_without_a_checksum() {
    let specs = ["dep@1.0.0", "user@1.0.0"];
    let store = tmpdir();
    for (source, loads) in [("module.exports = 1", "1"), ("module.exports = 2", "2")] {
        let registry = Registry::start(&[
            Package {
                spec: specs[0],
                source,
                ..Default::default()
            },
            Package {
                spec: specs[1],
                source: "module.exports = require('dep')",
                dependencies: &["dep@1.0.0"],
                ..Default::default()
            },
        ]);
        let mut project = registry.project();
        project.home = store.clone();
        let manifest = json!({ "name": "app", "version": "1.0.0", "dependencies": ranges(&specs) });
        project.write("package.json", &manifest.to_string());
        let checksum = format!(r#""integrity":"{}","#, registry.integrity[specs[0]]);
        let lockfile = registry.lockfile(LockfileKind::Npm, &specs, &specs);
        assert!(lockfile.contains(&checksum), "{lockfile}");
        project.write("package-lock.json", &lockfile.replace(&checksum, ""));

        project.nub_shared_store(&["install", "--frozen-lockfile"]);
        for name in ["dep", "user"] {
            assert_eq!(project.load(name), loads, "{name}");
        }
    }
}

/// pnpm and Bun give a range their lockfile has no answer for the highest
/// version it locks that satisfies the range. Dep-path order, and the order a
/// resolve settles versions in, both put `7.3.8` first.
#[test]
fn a_new_range_takes_the_highest_locked_version_that_satisfies_it() {
    let registry = Registry::start(&[
        Package {
            spec: "sv@7.3.8",
            source: "module.exports = '7.3.8'",
            ..Default::default()
        },
        Package {
            spec: "sv@7.5.1",
            source: "module.exports = '7.5.1'",
            ..Default::default()
        },
        Package {
            spec: "sv@7.6.0",
            source: "module.exports = '7.6.0'",
            ..Default::default()
        },
        Package {
            spec: "pa@1.0.0",
            dependencies: &["sv@7.3.8"],
            ..Default::default()
        },
        Package {
            spec: "pb@1.0.0",
            dependencies: &["sv@7.5.1"],
            ..Default::default()
        },
        Package {
            spec: "pc@1.0.0",
            dependencies: &["sv@^7.0.0"],
            source: "module.exports = require('sv')",
            ..Default::default()
        },
    ]);
    let pnpm = Some("lockfileVersion: '9.0'\n");
    for (lockfile, seed) in [("nub.lock", None), ("pnpm-lock.yaml", pnpm)] {
        // A new package's dependency, then a new range of the project's own.
        for (added, from) in [("pc@1.0.0", "pc"), ("sv@^7.0.0", "sv")] {
            let project = registry.project();
            let manifest = |deps: &[&str]| {
                json!({ "name": "app", "version": "1.0.0", "dependencies": ranges(deps) })
                    .to_string()
            };
            project.write("package.json", &manifest(&["pa@1.0.0", "pb@1.0.0"]));
            if let Some(seed) = seed {
                project.write(lockfile, seed);
            }
            project.nub_shared_store(&["install"]);
            assert!(project.dir.join(lockfile).exists(), "{lockfile}");
            project.write("package.json", &manifest(&["pa@1.0.0", "pb@1.0.0", added]));
            project.nub_shared_store(&["install"]);
            assert_eq!(project.load(from), "7.5.1", "{lockfile}, adding {added}");
        }
    }
}

/// An edit elsewhere in the manifest leaves each importer on the version its
/// lockfile entry binds, as pnpm does, whichever of the versions locked for the
/// name that is. The highest locked version is for a range with no entry.
#[test]
fn an_unrelated_edit_keeps_each_importer_on_its_locked_version() {
    let registry = Registry::start(&[
        Package {
            spec: "picocolors@1.0.0",
            ..Default::default()
        },
        Package {
            spec: "picocolors@1.1.1",
            ..Default::default()
        },
        Package {
            spec: "is-number@1.0.0",
            ..Default::default()
        },
    ]);
    let binding = |specifier: &str, version: &str| {
        format!("      picocolors:\n        specifier: {specifier}\n        version: {version}\n")
    };
    for (root, member) in [("1.0.0", "1.1.1"), ("1.1.1", "1.0.0")] {
        let project = registry.project();
        project.write("pnpm-workspace.yaml", "packages:\n  - packages/*\n");
        std::fs::create_dir_all(project.dir.join("packages/m")).unwrap();
        let deps = json!({ "picocolors": member });
        project.write(
            "packages/m/package.json",
            &json!({ "name": "m", "version": "1.0.0", "dependencies": deps }).to_string(),
        );
        let packages: String = ["1.0.0", "1.1.1"]
            .iter()
            .map(|version| {
                let integrity = &registry.integrity[format!("picocolors@{version}").as_str()];
                format!("\n  picocolors@{version}:\n    resolution: {{integrity: {integrity}}}\n")
            })
            .collect();
        project.write(
            "pnpm-lock.yaml",
            &format!(
                "lockfileVersion: '9.0'\n\nsettings:\n  autoInstallPeers: true\n  excludeLinksFromLockfile: false\n\nimporters:\n\n  .:\n    dependencies:\n{}\n  packages/m:\n    dependencies:\n{}\npackages:\n{packages}\nsnapshots:\n\n  picocolors@1.0.0: {{}}\n\n  picocolors@1.1.1: {{}}\n",
                binding("^1.0.0", root),
                binding(member, member),
            ),
        );
        let deps = json!({ "picocolors": "^1.0.0", "is-number": "1.0.0" });
        project.write(
            "package.json",
            &json!({ "name": "app", "version": "1.0.0", "private": true, "dependencies": deps })
                .to_string(),
        );
        project.nub(&["install", "--lockfile-only"]);
        let lockfile = std::fs::read_to_string(project.dir.join("pnpm-lock.yaml")).unwrap();
        assert!(lockfile.contains("is-number"), "{lockfile}");
        assert!(
            lockfile.contains(&binding("^1.0.0", root)),
            "the root stays on {root}:\n{lockfile}"
        );
    }
}

/// Each lockfile format `nub` writes in place, and the `packageManager` that
/// asks for it.
const FORMATS: [(&str, &str); 4] = [
    ("nub.lock", ""),
    ("pnpm-lock.yaml", "pnpm@10.34.9"),
    ("package-lock.json", "npm@11.0.0"),
    ("bun.lock", "bun@1.3.0"),
];

/// `direct`, which depends on `deep`, and three packages nothing depends on.
/// Each has a 1.0.0 and a 1.1.0, and loads as its version.
fn two_releases_of_each() -> Registry {
    let package = |spec, source| Package {
        spec,
        source,
        ..Default::default()
    };
    let direct = |spec, source| Package {
        dependencies: &["deep@^1.0.0"],
        ..package(spec, source)
    };
    Registry::start(&[
        direct(
            "direct@1.0.0",
            "module.exports = '1.0.0,' + require('deep')",
        ),
        direct(
            "direct@1.1.0",
            "module.exports = '1.1.0,' + require('deep')",
        ),
        package("deep@1.0.0", "module.exports = '1.0.0'"),
        package("deep@1.1.0", "module.exports = '1.1.0'"),
        package("left@1.0.0", "module.exports = '1.0.0'"),
        package("left@1.1.0", "module.exports = '1.1.0'"),
        package("right@1.0.0", "module.exports = '1.0.0'"),
        package("right@1.1.0", "module.exports = '1.1.0'"),
    ])
}

impl Registry {
    /// A project with `^1.0.0` of each of `names`, and the lockfile it had
    /// when 1.0.0 was the only release of everything.
    fn locked_behind(&self, file: &str, manager: &str, names: &[&str]) -> (Project, String) {
        let project = self.project();
        project.depend(manager, names);
        let lockfile = self.lock_behind(&project, file);
        (project, lockfile)
    }

    /// A workspace whose root and members, in `packages/<name>`, add these fields
    /// to their manifests.
    fn workspace(&self, manager: &str, root: &Value, members: &[(&str, Value)]) -> Project {
        let project = self.project();
        let write = |file: &str, mut manifest: Value, fields: &Value| {
            let fields = fields.as_object().unwrap().clone();
            manifest.as_object_mut().unwrap().extend(fields);
            project.write(file, &manifest.to_string());
        };
        let mut manifest = json!({ "name": "app", "version": "1.0.0", "private": true });
        manifest["workspaces"] = json!(["packages/*"]);
        if !manager.is_empty() {
            manifest["packageManager"] = manager.into();
        }
        write("package.json", manifest, root);
        if manager.starts_with("pnpm") {
            project.write("pnpm-workspace.yaml", "packages: ['packages/*']\n");
        }
        for (name, fields) in members {
            std::fs::create_dir_all(project.dir.join("packages").join(name)).unwrap();
            let manifest = json!({ "name": name, "version": "1.0.0" });
            write(&format!("packages/{name}/package.json"), manifest, fields);
        }
        project
    }

    /// Give `project` the lockfile it had when 1.0.0 was the only release of
    /// everything.
    fn lock_behind(&self, project: &Project, file: &str) -> String {
        project.nub(&["install"]);
        let mut lockfile = project.read(file);
        for (spec, integrity) in &self.integrity {
            if let (name, "1.1.0") = split(spec) {
                let older = &self.integrity[format!("{name}@1.0.0").as_str()];
                lockfile = lockfile.replace(integrity, older);
            }
        }
        let lockfile = lockfile.replace("1.1.0", "1.0.0");
        std::fs::remove_dir_all(project.dir.join("node_modules")).unwrap();
        project.write(file, &lockfile);
        lockfile
    }
}

impl Project {
    fn member(&self, name: &str) -> Project {
        Project {
            dir: self.dir.join("packages").join(name),
            home: self.home.clone(),
        }
    }

    fn depend(&self, manager: &str, names: &[&str]) {
        let ranges: Map<String, Value> = names
            .iter()
            .map(|name| (name.to_string(), "^1.0.0".into()))
            .collect();
        let mut manifest = json!({ "name": "app", "version": "1.0.0", "dependencies": ranges });
        if !manager.is_empty() {
            manifest["packageManager"] = manager.into();
        }
        self.write("package.json", &manifest.to_string());
    }

    fn read(&self, file: &str) -> String {
        std::fs::read_to_string(self.dir.join(file)).unwrap()
    }

    /// Make the installed tree one that an older version linked, from the lockfile that is
    /// there now.
    fn linked_by_an_older_nub(&self, lockfile: &str, links_revision: u32) {
        let written = std::fs::metadata(self.dir.join(lockfile)).unwrap();
        let since = written.modified().unwrap();
        let since = since.duration_since(std::time::UNIX_EPOCH).unwrap();
        let state = self.dir.join("node_modules/.store/.nub-state");
        for file in ["fresh.json", "state.json"] {
            let Ok(text) = std::fs::read_to_string(state.join(file)) else {
                continue;
            };
            let mut json: Value = serde_json::from_str(&text).unwrap();
            json["layout"]["links_revision"] = links_revision.into();
            json["lockfile_meta"] = json!({
                "size": written.len(),
                "mtime_secs": since.as_secs(),
                "mtime_nanos": since.subsec_nanos(),
            });
            std::fs::write(state.join(file), json.to_string()).unwrap();
        }
    }

    /// The version of `name` at the top of its `node_modules`.
    fn installed(&self, name: &str) -> String {
        let manifest = self.read(&format!("node_modules/{name}/package.json"));
        let manifest: Value = serde_json::from_str(&manifest).unwrap();
        manifest["version"].as_str().unwrap().to_string()
    }
}

/// `--no-frozen-lockfile`, `--force` and `preferFrozenLockfile: false` resolve
/// again and keep the versions the lockfile has, as pnpm 10, 11 and 12 do for
/// each of them, and npm, Yarn 1 and Bun for `--force`. `update` upgrades.
#[test]
fn an_install_that_always_resolves_keeps_the_locked_versions() {
    let registry = two_releases_of_each();
    for (file, manager) in FORMATS {
        let (project, lockfile) = registry.locked_behind(file, manager, &["direct"]);
        for flag in [
            "--no-frozen-lockfile",
            "--force",
            "--no-prefer-frozen-lockfile",
        ] {
            project.nub(&["install", flag]);
            assert_eq!(project.load("direct"), "1.0.0,1.0.0", "{file} {flag}");
            assert_eq!(project.read(file), lockfile, "{file} {flag}");
        }
        let npmrc = project.read(".npmrc");
        project.write(".npmrc", &format!("{npmrc}prefer-frozen-lockfile=false\n"));
        project.nub(&["install"]);
        assert_eq!(project.read(file), lockfile, "{file}, by the setting");

        project.depend(manager, &["direct", "left"]);
        project.nub(&["install", "--no-frozen-lockfile"]);
        assert_eq!(project.load("left"), "1.1.0", "{file}: a new dependency");
        assert_eq!(project.load("direct"), "1.0.0,1.0.0", "{file}: beside it");
    }
}

/// An override added beside an existing lockfile moves what it names, and
/// nothing else. In an npm project only such an install applies one: a plain
/// install leaves it aside, as npm does.
#[test]
fn an_install_that_always_resolves_applies_a_new_override() {
    let registry = two_releases_of_each();
    for (file, manager) in FORMATS {
        // npm and Bun have no `>` selector.
        let selectors = match file {
            "package-lock.json" | "bun.lock" => ["deep"].as_slice(),
            _ => &["deep", "direct>deep"],
        };
        for selector in selectors {
            let overrides = json!({ *selector: "1.1.0" });
            let (project, _) = registry.locked_behind(file, manager, &["direct", "left"]);
            let mut manifest: Value = serde_json::from_str(&project.read("package.json")).unwrap();
            match file {
                "pnpm-lock.yaml" => manifest["pnpm"] = json!({ "overrides": overrides }),
                _ => manifest["overrides"] = overrides,
            }
            project.write("package.json", &manifest.to_string());
            project.nub(&["install", "--no-frozen-lockfile"]);
            assert_eq!(project.load("direct"), "1.0.0,1.1.0", "{file} {selector}");
            assert_eq!(project.load("left"), "1.0.0", "{file} {selector}");
        }
    }
}

/// A lockfile that can't be read stops an install, and is replaced by one that
/// was asked to resolve again. pnpm starts over from it either way.
#[test]
fn an_unreadable_lockfile_is_replaced_only_on_request() {
    let registry = two_releases_of_each();
    for (file, manager) in FORMATS {
        let (project, lockfile) = registry.locked_behind(file, manager, &["direct"]);
        let truncated = lockfile[..lockfile.len() * 2 / 3].to_string();
        // pnpm 12's optional format, which leaves out fields v9 always has.
        let newer = lockfile.replace("lockfileVersion: '9.0'", "lockfileVersion: '13.0'");
        for damaged in [truncated, newer] {
            if damaged == lockfile {
                continue;
            }
            project.write(file, &damaged);
            project.nub_fails(&["install", "--prefer-frozen-lockfile"]);
            assert_eq!(project.read(file), damaged, "{file} is left as it was");

            let out = project.run(&["install", "--no-frozen-lockfile"]);
            let stderr = String::from_utf8_lossy(&out.stderr);
            assert!(out.status.success(), "{file}:\n{stderr}");
            assert!(
                stderr.contains("resolving without the lockfile"),
                "{file}:\n{stderr}"
            );
            assert_eq!(project.load("direct"), "1.1.0,1.1.0", "{file}");
            project.nub(&["install", "--frozen-lockfile"]);
        }
    }
}

/// Git's conflict markers cost no locked version: an install merges the two
/// sides, as pnpm does, and writes the lockfile whole.
#[test]
fn a_conflicted_lockfile_keeps_what_both_sides_lock() {
    let registry = two_releases_of_each();
    for (file, manager) in FORMATS {
        let (_, ours) = registry.locked_behind(file, manager, &["direct", "left"]);
        let (project, theirs) = registry.locked_behind(file, manager, &["direct", "right"]);
        project.depend(manager, &["direct", "left", "right"]);
        let conflict = format!("<<<<<<< HEAD\n{ours}=======\n{theirs}>>>>>>> theirs\n");
        // pnpm 11 and later lead with a document of their own, which stays whole.
        let led = (file == "pnpm-lock.yaml").then(|| {
            let env = "lockfileVersion: '9.0'\n\nimporters:\n\n  .:\n    packageManagerDependencies: {}\n";
            format!("---\n{env}\n---\n{conflict}")
        });
        for conflicted in [conflict].into_iter().chain(led) {
            project.write(file, &conflicted);
            project.nub(&["install", "--prefer-frozen-lockfile"]);
            for (name, loaded) in [
                ("direct", "1.0.0,1.0.0"),
                ("left", "1.0.0"),
                ("right", "1.0.0"),
            ] {
                assert_eq!(project.load(name), loaded, "{file}: {name}");
            }
            assert!(!project.read(file).contains("<<<<<<<"), "{file}");
            project.nub(&["install", "--frozen-lockfile"]);
        }
    }
}

/// A `pnpm-lock.yaml` that holds pnpm's own document and nothing about the project
/// is no lockfile, as in pnpm, which leaves one after a first install that failed.
/// What replaces it keeps that document.
#[test]
fn a_pnpm_lockfile_with_nothing_about_the_project_is_none() {
    let registry = two_releases_of_each();
    let (manager, file) = ("pnpm@10.34.9", "pnpm-lock.yaml");
    let env = "---\nlockfileVersion: '9.0'\n\nimporters:\n\n  .:\n    configDependencies: {}\n    \
               packageManagerDependencies:\n      pnpm:\n        specifier: 12.30.1\n        \
               version: 12.30.1\n\n---\n";
    let project = |text: Option<&str>| {
        let project = registry.project();
        project.depend(manager, &["direct", "right"]);
        if let Some(text) = text {
            project.write(file, text);
        }
        project
    };
    let lockfile = |project: &Project| std::fs::read_to_string(project.dir.join(file)).ok();
    for args in [
        &["install"][..],
        &["install", "--no-frozen-lockfile"],
        &["install", "--frozen-lockfile"],
        &["ci"],
        &["add", "left"],
        &["remove", "right"],
        &["update"],
        &["dedupe"],
        &["list"],
    ] {
        let without = project(None);
        let expected = without.run(args).status.code();
        let written = lockfile(&without);
        for (rest, kept) in [("", true), ("---\n", true), ("# none\n", true), ("", false)] {
            let text = if kept {
                format!("{env}{rest}")
            } else {
                String::new()
            };
            let project = project(Some(&text));
            let out = project.run(args);
            let stderr = String::from_utf8_lossy(&out.stderr);
            assert_eq!(
                out.status.code(),
                expected,
                "{args:?} on {text:?}:\n{stderr}"
            );
            let expected = match &written {
                Some(main) if kept => format!("{env}{main}"),
                Some(main) => main.clone(),
                None => text.clone(),
            };
            assert_eq!(project.read(file), expected, "{args:?} on {text:?}");
        }
    }

    // It isn't in the way of an import either.
    let (project, _) = registry.locked_behind("package-lock.json", "npm@11.0.0", &["direct"]);
    project.depend(manager, &["direct"]);
    project.write(file, env);
    project.nub(&["import"]);
    let imported = project.read(file);
    assert!(
        imported.starts_with(env) && imported.contains("direct@1.0.0"),
        "{imported}"
    );
    project.nub(&["install", "--frozen-lockfile"]);
    assert_eq!(project.load("direct"), "1.0.0,1.0.0");

    // Where each project has a lockfile, the root's says nothing about the others'.
    let workspace = registry.workspace(manager, &json!({}), &[("a", json!({}))]);
    let settings = "packages: ['packages/*']\nsharedWorkspaceLockfile: false\n";
    workspace.write("pnpm-workspace.yaml", settings);
    let (a, locked) = registry.locked_behind(file, manager, &["direct"]);
    workspace.write("packages/a/package.json", &a.read("package.json"));
    workspace.write("packages/a/pnpm-lock.yaml", &locked);
    let frozen = || workspace.run(&["install", "--frozen-lockfile"]).status;
    let without = frozen().code();
    workspace.write(file, env);
    assert_eq!(frozen().code(), without);
    workspace.nub(&["install", "--no-frozen-lockfile"]);
    assert_eq!(workspace.read("packages/a/pnpm-lock.yaml"), locked);
    assert_eq!(workspace.member("a").load("direct"), "1.0.0,1.0.0");
}

/// A lockfile entry without an integrity gets one, at the version it locks,
/// which is what the message about such an entry says these flags do.
#[test]
fn a_missing_integrity_is_filled_in_at_the_locked_version() {
    let user = |spec, dependencies, source| Package {
        spec,
        dependencies,
        source,
        ..Default::default()
    };
    let registry = Registry::start(&[
        user(
            "direct@1.0.0",
            &["deep@^1.0.0"],
            "module.exports = require('deep')",
        ),
        // The registry has no `renamed`.
        user(
            "alias@1.0.0",
            &["renamed@npm:deep@^1.0.0"],
            "module.exports = require('renamed')",
        ),
        user("deep@1.0.0", &[], "module.exports = '1.0.0'"),
        user("deep@1.1.0", &[], "module.exports = '1.1.0'"),
    ]);
    let integrity = &registry.integrity["deep@1.0.0"];
    for (file, entry) in [
        ("nub.lock", format!("integrity: {integrity}")),
        ("pnpm-lock.yaml", format!("integrity: {integrity}")),
        (
            "package-lock.json",
            format!("\"integrity\": \"{integrity}\""),
        ),
    ] {
        let manager = FORMATS.iter().find(|(name, _)| *name == file).unwrap().1;
        for user in ["direct", "alias"] {
            let (project, lockfile) = registry.locked_behind(file, manager, &[user]);
            assert!(lockfile.contains(&entry), "{file}:\n{lockfile}");
            let without = match file {
                "package-lock.json" => "\"license\": \"MIT\"".to_string(),
                _ => format!("tarball: {}deep/-/deep-1.0.0.tgz", registry.url),
            };
            project.write(file, &lockfile.replace(&entry, &without));
            project.nub(&["install", "--no-frozen-lockfile"]);
            assert_eq!(project.load(user), "1.0.0", "{file} {user}");
            assert!(project.read(file).contains(&entry), "{file} {user}");
        }
    }
}

/// With a lockfile per project, a root that is no project has none, and its
/// members keep theirs, each the dependencies that it locks for one package.
#[test]
fn members_of_a_root_without_a_manifest_keep_their_locked_versions() {
    let registry = two_releases_of_each();
    let file = "pnpm-lock.yaml";
    let (locked, app) = registry.locked_behind(file, "pnpm@10.34.9", &["direct"]);
    let [old, new] = ["deep@1.0.0", "deep@1.1.0"].map(|spec| &registry.integrity[spec]);
    let later = app
        .replace("deep@1.0.0", "deep@1.1.0")
        .replace("deep: 1.0.0", "deep: 1.1.0")
        .replace(old, new);
    let project = registry.project();
    let settings = "packages: [\"packages/*\"]\nsharedWorkspaceLockfile: false\n";
    project.write("pnpm-workspace.yaml", settings);
    let members = [("app", &app, "1.0.0"), ("later", &later, "1.1.0")];
    for (name, lockfile, _) in members {
        std::fs::create_dir_all(project.dir.join("packages").join(name)).unwrap();
        let write =
            |file: &str, text: &str| project.write(&format!("packages/{name}/{file}"), text);
        let manifest = locked.read("package.json").replace("app", name);
        write("package.json", &manifest);
        write(file, lockfile);
        write("index.js", "module.exports = require('direct');");
    }
    for flag in [
        "--no-frozen-lockfile",
        "--prefer-frozen-lockfile",
        "--frozen-lockfile",
    ] {
        project.nub(&["install", flag]);
        for (name, lockfile, deep) in members {
            let loaded = project.load(&format!("./packages/{name}"));
            assert_eq!(loaded, format!("1.0.0,{deep}"), "{name} {flag}");
            let after = project.read(&format!("packages/{name}/{file}"));
            assert_eq!(after, *lockfile, "{name} {flag}");
        }
        std::fs::remove_dir_all(project.dir.join("node_modules")).unwrap();
    }
    std::fs::remove_file(project.dir.join("packages/app").join(file)).unwrap();
    project.nub_fails(&["install", "--frozen-lockfile"]);
}

/// `dedupe --check` passes on a lockfile the package manager just wrote, as its
/// own check does: a yarn.lock or package-lock.json keys a package with a peer
/// by its version alone, and a release published since locking is no
/// duplicate.
#[test]
fn dedupe_check_passes_on_a_lockfile_with_peers_and_a_newer_release() {
    let registry = Registry::start(&[
        Package {
            spec: "provider@1.0.0",
            ..Default::default()
        },
        Package {
            spec: "consumer@1.0.0",
            peers: &["provider@1.0.0"],
            ..Default::default()
        },
        Package {
            spec: "sv@7.5.1",
            ..Default::default()
        },
        Package {
            spec: "sv@7.6.0",
            ..Default::default()
        },
    ]);
    let specs = ["provider@1.0.0", "consumer@1.0.0", "sv@7.5.1"];
    for (kind, file) in [
        (LockfileKind::YarnBerry, "yarn.lock"),
        (LockfileKind::Npm, "package-lock.json"),
        (LockfileKind::Pnpm, "pnpm-lock.yaml"),
    ] {
        // The helper writes pnpm's file without the peer a sibling provides.
        let locked = match kind {
            LockfileKind::Pnpm => &specs[2..],
            _ => &specs[..],
        };
        let project = registry.project();
        let deps: Map<String, Value> = locked
            .iter()
            .map(|spec| match split(spec) {
                ("sv", _) => ("sv".to_string(), "^7.0.0".into()),
                (name, version) => (name.to_string(), version.into()),
            })
            .collect();
        project.write(
            "package.json",
            &json!({ "name": "app", "version": "1.0.0", "dependencies": deps }).to_string(),
        );
        // As each tool records `sv@^7.0.0` resolved to 7.5.1.
        let lockfile = registry.lockfile(kind, locked, locked);
        let lockfile = match kind {
            LockfileKind::YarnBerry => lockfile
                .replace("\"sv@npm:7.5.1\":", "\"sv@npm:^7.0.0\":")
                .replace("sv: \"npm:7.5.1\"", "sv: \"npm:^7.0.0\""),
            LockfileKind::Npm => lockfile.replace("\"sv\":\"7.5.1\"", "\"sv\":\"^7.0.0\""),
            _ => lockfile.replace("specifier: 7.5.1", "specifier: ^7.0.0"),
        };
        project.write(file, &lockfile);
        if matches!(kind, LockfileKind::YarnBerry) {
            project.write(".yarnrc.yml", "nodeLinker: node-modules\n");
        }
        let out = project.run(&["dedupe", "--check"]);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "{file}:\n{stderr}");
        assert!(stderr.contains("already deduped"), "{file}:\n{stderr}");
    }
}

/// `dedupe --check` follows the format's own dedupe. Yarn's moves each range to
/// the highest version the lockfile holds. pnpm's weighs a version any manifest
/// names above the rest, so a member's `^1.0.0` moves onto the root's `1.0.0` and
/// the root's onto a member's alike. Both report a range that moves onto a
/// version another importer keeps.
#[test]
fn dedupe_check_follows_the_formats_own_dedupe() {
    let registry = Registry::start(&[
        Package {
            spec: "picocolors@1.0.0",
            ..Default::default()
        },
        Package {
            spec: "picocolors@1.1.1",
            ..Default::default()
        },
    ]);
    // Each importer's picocolors specifier and locked version; then what Yarn
    // 4 and pnpm 10 report for the lockfile, and the lines Nub must print.
    type Importers<'a> = &'a [(&'a str, &'a str, &'a str)];
    let cases: [(Importers, bool, bool, &[&str]); 3] = [
        (
            &[(".", "1.0.0", "1.0.0"), ("packages/m", "^1.0.0", "1.1.1")],
            true,
            false,
            &[
                "- picocolors@1.1.1",
                "~ packages/m: picocolors 1.1.1 → 1.0.0",
            ],
        ),
        (
            &[(".", "^1.0.0", "1.1.1"), ("packages/m", "1.0.0", "1.0.0")],
            true,
            false,
            &["- picocolors@1.1.1", "~ .: picocolors 1.1.1 → 1.0.0"],
        ),
        (
            &[
                (".", "^1.0.0", "1.0.0"),
                ("packages/a", "1.0.0", "1.0.0"),
                ("packages/b", "1.1.1", "1.1.1"),
            ],
            false,
            false,
            &["~ .: picocolors 1.0.0 → 1.1.1"],
        ),
    ];
    for (importers, yarn_deduped, pnpm_deduped, changes) in cases {
        for (kind, deduped) in [
            (LockfileKind::YarnBerry, yarn_deduped),
            (LockfileKind::Pnpm, pnpm_deduped),
        ] {
            let project = registry.project();
            let mut root = json!({ "name": "app", "version": "1.0.0", "private": true });
            for &(importer, specifier, _) in importers {
                let deps = json!({ "picocolors": specifier });
                if importer == "." {
                    root["dependencies"] = deps;
                    continue;
                }
                let name = importer.trim_start_matches("packages/");
                std::fs::create_dir_all(project.dir.join(importer)).unwrap();
                project.write(
                    &format!("{importer}/package.json"),
                    &json!({ "name": name, "version": "1.0.0", "dependencies": deps }).to_string(),
                );
            }
            let lockfile = match kind {
                LockfileKind::YarnBerry => {
                    root["workspaces"] = json!(["packages/*"]);
                    project.write(".yarnrc.yml", "nodeLinker: node-modules\n");
                    let mut blocks: Vec<String> = importers
                        .iter()
                        .map(|&(importer, specifier, _)| {
                            let name = match importer {
                                "." => "app",
                                member => member.trim_start_matches("packages/"),
                            };
                            format!(
                                "\n\"{name}@workspace:{importer}\":\n  version: 0.0.0-use.local\n  resolution: \"{name}@workspace:{importer}\"\n  dependencies:\n    picocolors: \"npm:{specifier}\"\n  languageName: unknown\n  linkType: soft\n"
                            )
                        })
                        .collect();
                    for version in ["1.0.0", "1.1.1"] {
                        let mut descriptors: Vec<String> = importers
                            .iter()
                            .filter(|&&(_, _, locked)| locked == version)
                            .map(|&(_, specifier, _)| format!("picocolors@npm:{specifier}"))
                            .collect();
                        descriptors.sort();
                        descriptors.dedup();
                        blocks.push(format!(
                            "\n\"{}\":\n  version: {version}\n  resolution: \"picocolors@npm:{version}\"\n  languageName: node\n  linkType: hard\n",
                            descriptors.join(", ")
                        ));
                    }
                    format!(
                        "__metadata:\n  version: 8\n  cacheKey: 10c0\n{}",
                        blocks.concat()
                    )
                }
                _ => {
                    project.write("pnpm-workspace.yaml", "packages:\n  - packages/*\n");
                    let importers: String = importers
                        .iter()
                        .map(|(importer, specifier, version)| {
                            format!(
                                "\n  {importer}:\n    dependencies:\n      picocolors:\n        specifier: {specifier}\n        version: {version}\n"
                            )
                        })
                        .collect();
                    let packages: String = ["1.0.0", "1.1.1"]
                        .iter()
                        .map(|version| {
                            let integrity =
                                &registry.integrity[format!("picocolors@{version}").as_str()];
                            format!(
                                "\n  picocolors@{version}:\n    resolution: {{integrity: {integrity}}}\n"
                            )
                        })
                        .collect();
                    format!(
                        "lockfileVersion: '9.0'\n\nsettings:\n  autoInstallPeers: true\n  excludeLinksFromLockfile: false\n\nimporters:\n{importers}\npackages:\n{packages}\nsnapshots:\n\n  picocolors@1.0.0: {{}}\n\n  picocolors@1.1.1: {{}}\n"
                    )
                }
            };
            project.write(kind.filename(), &lockfile);
            project.write("package.json", &root.to_string());
            let out = project.run(&["dedupe", "--check"]);
            let stderr = String::from_utf8_lossy(&out.stderr);
            assert_eq!(
                out.status.success(),
                deduped,
                "{kind:?} {importers:?}:\n{stderr}"
            );
            if !deduped {
                for change in changes {
                    assert!(
                        stderr.contains(change),
                        "{kind:?} {importers:?}, {change}:\n{stderr}"
                    );
                }
            }
        }
    }
}

/// Yarn locks every platform's optional variant, with its `os` as the block's
/// `conditions:`, whatever host writes the lockfile. `dedupe --check` passes on
/// such a lockfile; the re-resolve it compares against once dropped the variant
/// this host never installs and read it as a removal.
#[test]
fn dedupe_check_keeps_another_platforms_optional_dependency_in_a_yarn_lockfile() {
    let registry = Registry::start(&[
        Package {
            spec: "tool@1.0.0",
            optional: &["tool-aix@1.0.0"],
            ..Default::default()
        },
        Package {
            spec: "tool-aix@1.0.0",
            os: &["aix"],
            ..Default::default()
        },
    ]);
    let project = registry.project();
    project.write(
        "package.json",
        &json!({
            "name": "app",
            "version": "1.0.0",
            "private": true,
            "dependencies": { "tool": "1.0.0" },
        })
        .to_string(),
    );
    project.write(".yarnrc.yml", "nodeLinker: node-modules\n");
    project.write(
        "yarn.lock",
        r#"__metadata:
  version: 8
  cacheKey: 10c0

"app@workspace:.":
  version: 0.0.0-use.local
  resolution: "app@workspace:."
  dependencies:
    tool: "npm:1.0.0"
  languageName: unknown
  linkType: soft

"tool-aix@npm:1.0.0":
  version: 1.0.0
  resolution: "tool-aix@npm:1.0.0"
  conditions: os=aix
  languageName: node
  linkType: hard

"tool@npm:1.0.0":
  version: 1.0.0
  resolution: "tool@npm:1.0.0"
  dependencies:
    tool-aix: "npm:1.0.0"
  dependenciesMeta:
    tool-aix:
      optional: true
  languageName: node
  linkType: hard
"#,
    );
    let out = project.run(&["dedupe", "--check"]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{stderr}");
    assert!(stderr.contains("already deduped"), "{stderr}");
}

/// Yarn's dedupe moves a package's dependency as it moves an importer's: with
/// `1.0.0` and `1.1.1` both kept by the workspaces, `parent`'s `^1.0.0` moves from
/// 1.0.0 to 1.1.1, which adds and removes no package, and Yarn 4's `dedupe --check`
/// reports it.
#[test]
fn dedupe_check_reports_a_moved_transitive_dependency() {
    let registry = Registry::start(&[
        Package {
            spec: "picocolors@1.0.0",
            ..Default::default()
        },
        Package {
            spec: "picocolors@1.1.1",
            ..Default::default()
        },
        Package {
            spec: "parent@1.0.0",
            dependencies: &["picocolors@^1.0.0"],
            ..Default::default()
        },
    ]);
    let project = registry.project();
    project.write(
        "package.json",
        &json!({
            "name": "app",
            "version": "1.0.0",
            "private": true,
            "workspaces": ["packages/*"],
            "dependencies": { "parent": "1.0.0", "picocolors": "1.0.0" },
        })
        .to_string(),
    );
    std::fs::create_dir_all(project.dir.join("packages/m")).unwrap();
    project.write(
        "packages/m/package.json",
        &json!({ "name": "m", "version": "1.0.0", "dependencies": { "picocolors": "1.1.1" } })
            .to_string(),
    );
    project.write(".yarnrc.yml", "nodeLinker: node-modules\n");
    project.write(
        "yarn.lock",
        r#"__metadata:
  version: 8
  cacheKey: 10c0

"app@workspace:.":
  version: 0.0.0-use.local
  resolution: "app@workspace:."
  dependencies:
    parent: "npm:1.0.0"
    picocolors: "npm:1.0.0"
  languageName: unknown
  linkType: soft

"m@workspace:packages/m":
  version: 0.0.0-use.local
  resolution: "m@workspace:packages/m"
  dependencies:
    picocolors: "npm:1.1.1"
  languageName: unknown
  linkType: soft

"parent@npm:1.0.0":
  version: 1.0.0
  resolution: "parent@npm:1.0.0"
  dependencies:
    picocolors: "npm:^1.0.0"
  languageName: node
  linkType: hard

"picocolors@npm:1.0.0, picocolors@npm:^1.0.0":
  version: 1.0.0
  resolution: "picocolors@npm:1.0.0"
  languageName: node
  linkType: hard

"picocolors@npm:1.1.1":
  version: 1.1.1
  resolution: "picocolors@npm:1.1.1"
  languageName: node
  linkType: hard
"#,
    );
    let out = project.run(&["dedupe", "--check"]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success(), "{stderr}");
    assert!(
        stderr.contains("~ parent@1.0.0: picocolors 1.0.0 → 1.1.1"),
        "{stderr}"
    );
}

/// Yarn 1 installs from a yarn.lock that has no entry for a package's
/// dependency: it resolves that one from the registry and leaves the lockfile
/// as it was, under `--frozen-lockfile` too. A conversion writes the entry out.
#[test]
fn a_yarn_1_lockfile_missing_an_entry_gets_it_from_the_registry() {
    let registry = Registry::start(&[
        Package {
            spec: "parent@1.0.0",
            dependencies: &["child@1.0.0"],
            source: "module.exports = require('child')",
            ..Default::default()
        },
        Package {
            spec: "child@1.0.0",
            source: "module.exports = 'child 1.0.0'",
            ..Default::default()
        },
    ]);
    let manifest = json!({
        "name": "app", "version": "1.0.0", "private": true,
        "dependencies": ranges(&["parent@1.0.0"]),
    });
    let project = registry.yarn_project(manifest, &["parent@1.0.0"]);
    let lock = std::fs::read_to_string(project.dir.join("yarn.lock")).unwrap();
    project.nub(&["install", "--frozen-lockfile"]);
    assert_eq!(project.load("parent"), "child 1.0.0");
    let after = std::fs::read_to_string(project.dir.join("yarn.lock")).unwrap();
    assert_eq!(after, lock, "yarn.lock must stay as it was");
    project.nub(&["import"]);
    let pnpm = std::fs::read_to_string(project.dir.join("pnpm-lock.yaml")).unwrap();
    assert!(
        pnpm.contains(&registry.integrity["child@1.0.0"]),
        "no child@1.0.0 in\n{pnpm}"
    );
}

/// That resolve holds to the release age `nub import` is given.
#[test]
fn import_fills_a_yarn_1_lockfile_within_the_release_age() {
    let registry = Registry::start(&[
        Package {
            spec: "parent@1.0.0",
            dependencies: &["child@1.0.0"],
            ..Default::default()
        },
        Package {
            spec: "child@1.0.0",
            ..Default::default()
        },
    ]);
    let manifest = json!({
        "name": "app", "version": "1.0.0", "private": true,
        "dependencies": ranges(&["parent@1.0.0"]),
    });
    let project = registry.yarn_project(manifest, &["parent@1.0.0"]);
    let npmrc = std::fs::read_to_string(project.dir.join(".npmrc")).unwrap();
    project.write(".npmrc", &format!("{npmrc}minimumReleaseAgeStrict=true\n"));
    // A century: the registry dates every package 2020.
    let mut import = vec!["import", "--minimum-release-age", "5200w"];
    import.extend(["--minimum-release-age-exclude", "parent"]);
    let stderr = project.nub_fails(&import);
    assert!(stderr.contains("child@1.0.0"), "{stderr}");
    import.extend(["--minimum-release-age-exclude", "child"]);
    project.nub(&import);
}

/// npm installs a workspace member's package without a dependency that has no entry,
/// and `npm install` leaves the gap. No other package manager takes such a lockfile, so a
/// switch adds the entry, for a yarn.lock with one as well.
#[test]
fn a_switch_adds_an_entry_the_lockfile_lacks() {
    let manager = |spec| Package {
        spec,
        runs: true,
        ..Default::default()
    };
    let registry = Registry::start(&[
        Package {
            spec: "parent@1.0.0",
            dependencies: &["child@1.0.0"],
            source: "module.exports = require('child')",
            ..Default::default()
        },
        Package {
            spec: "child@1.0.0",
            source: "module.exports = 'child 1.0.0'",
            ..Default::default()
        },
        manager("npm@11.21.3"),
        manager("pnpm@11.29.1"),
        manager("yarn@1.22.22"),
        manager("bun@1.5.0"),
    ]);
    let asks = json!({ "parent": "1.0.0" });
    let from_npm = || {
        let root = registry.project();
        let manifest = json!({
            "name": "root", "version": "1.0.0", "private": true,
            "packageManager": "npm@11.21.3", "workspaces": ["app"],
        });
        root.write("package.json", &manifest.to_string());
        let app = Project {
            dir: root.dir.join("app"),
            home: root.home.clone(),
        };
        std::fs::create_dir(&app.dir).unwrap();
        let manifest = json!({ "name": "app", "version": "1.0.0", "dependencies": asks });
        app.write("package.json", &manifest.to_string());
        root.nub(&["install", "--lockfile-only"]);
        let path = root.dir.join("package-lock.json");
        let mut lock: Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        let packages = lock["packages"].as_object_mut().unwrap();
        packages.retain(|path, _| !path.ends_with("node_modules/child"));
        std::fs::write(&path, lock.to_string()).unwrap();
        root.nub(&["install", "--frozen-lockfile"]);
        assert!(app.load("parent").contains("Cannot find module 'child'"));
        (root, app)
    };
    let from_yarn = || {
        let manifest = json!({
            "name": "app", "version": "1.0.0", "private": true, "dependencies": asks,
        });
        let root = registry.yarn_project(manifest, &["parent@1.0.0"]);
        let app = Project {
            dir: root.dir.clone(),
            home: root.home.clone(),
        };
        (root, app)
    };
    let targets = [
        ("npm@11.21.3", "package-lock.json"),
        ("pnpm@11.29.1", "pnpm-lock.yaml"),
        ("yarn@1.22.22", "yarn.lock"),
        ("bun@1.5.0", "bun.lock"),
        ("nub", "nub.lock"),
    ];
    for (to, lockfile) in targets {
        let projects = [
            (
                "npm",
                (lockfile != "package-lock.json").then_some(from_npm()),
            ),
            ("yarn", (lockfile != "yarn.lock").then_some(from_yarn())),
        ];
        for (from, project) in projects {
            let Some((root, app)) = project else {
                continue;
            };
            root.nub(&["pm", "use", to]);
            let written = std::fs::read_to_string(root.dir.join(lockfile)).unwrap();
            let child = &registry.integrity["child@1.0.0"];
            assert!(written.contains(child), "{from} to {to}:\n{written}");
            root.nub(&["install", "--frozen-lockfile"]);
            assert_eq!(app.load("parent"), "child 1.0.0", "{from} to {to}");
        }
    }
}

/// So does an update of another project, which copies what it leaves alone.
#[test]
fn an_update_adds_the_entry_another_projects_package_lacks() {
    let package = |spec| Package {
        spec,
        ..Default::default()
    };
    let registry = Registry::start(&[
        Package {
            dependencies: &["child@1.0.0"],
            source: "module.exports = require('child')",
            ..package("parent@1.0.0")
        },
        Package {
            source: "module.exports = 'child 1.0.0'",
            ..package("child@1.0.0")
        },
        package("tool@1.0.0"),
        package("tool@1.1.0"),
    ]);
    let root = registry.project();
    let app = Project {
        dir: root.dir.join("app"),
        home: root.home.clone(),
    };
    let manifest = |tool: &str| {
        let manifest = json!({
            "name": "root", "version": "1.0.0", "private": true,
            "packageManager": "npm@11.21.3", "workspaces": ["app"],
            "dependencies": { "tool": tool },
        });
        root.write("package.json", &manifest.to_string());
    };
    manifest("1.0.0");
    let dependencies = json!({ "parent": "1.0.0", "tool": "^1.0.0" });
    let member = json!({ "name": "app", "version": "1.0.0", "dependencies": dependencies });
    app.write("package.json", &member.to_string());
    root.nub(&["install", "--lockfile-only"]);
    let mut lock: Value = serde_json::from_str(&root.read("package-lock.json")).unwrap();
    let packages = lock["packages"].as_object_mut().unwrap();
    packages.retain(|path, _| !path.ends_with("node_modules/child"));
    packages[""]["dependencies"]["tool"] = "^1.0.0".into();
    root.write("package-lock.json", &lock.to_string());
    manifest("^1.0.0");

    root.nub_outside_ci(&["update", "tool"]);
    let lock = root.read("package-lock.json");
    assert!(lock.contains(&registry.integrity["child@1.0.0"]), "{lock}");
    assert_eq!(app.load("parent"), "child 1.0.0");
    let tool = |project: &Project| version_at(&found_from(&project.dir, "tool"));
    assert_eq!([tool(&root), tool(&app)], ["1.1.0", "1.0.0"], "{lock}");
}

/// npm's update forgets a member whose folder was deleted, and what only that needed, also
/// where the lockfile lacks an entry for something below it.
#[test]
fn an_update_forgets_a_deleted_member_of_an_npm_workspace() {
    let package = |spec| Package {
        spec,
        ..Default::default()
    };
    let registry = Registry::start(&[
        Package {
            dependencies: &["child@1.0.0"],
            ..package("parent@1.0.0")
        },
        package("child@1.0.0"),
        package("tool@1.0.0"),
        package("tool@1.1.0"),
    ]);
    for lacks in ["nothing", "child"] {
        let root = registry.project();
        let manifest = |tool: &str| {
            let manifest = json!({
                "name": "root", "version": "1.0.0", "private": true,
                "packageManager": "npm@11.21.3", "workspaces": ["app", "gone"],
                "dependencies": { "tool": tool },
            });
            root.write("package.json", &manifest.to_string());
        };
        manifest("1.0.0");
        for (name, dependency) in [("app", "tool"), ("gone", "parent")] {
            let member = json!({ "name": name, "version": "1.0.0",
                "dependencies": { dependency: "1.0.0" } });
            root.write(&format!("{name}/package.json"), &member.to_string());
        }
        root.nub(&["install", "--lockfile-only"]);
        let mut lock: Value = serde_json::from_str(&root.read("package-lock.json")).unwrap();
        let packages = lock["packages"].as_object_mut().unwrap();
        packages.retain(|path, _| !path.ends_with(&format!("node_modules/{lacks}")));
        packages[""]["dependencies"]["tool"] = "^1.0.0".into();
        root.write("package-lock.json", &lock.to_string());
        manifest("^1.0.0");
        std::fs::remove_dir_all(root.dir.join("gone")).unwrap();

        root.nub_outside_ci(&["update", "tool"]);
        let lock: Value = serde_json::from_str(&root.read("package-lock.json")).unwrap();
        let paths: Vec<&String> = lock["packages"].as_object().unwrap().keys().collect();
        let wanted = [
            "",
            "app",
            "app/node_modules/tool",
            "node_modules/app",
            "node_modules/tool",
        ];
        assert_eq!(paths, wanted, "without {lacks}");
    }
}

/// A lockfile that can't be written ends every command that writes one with the same code,
/// help and exit status.
#[test]
fn a_lockfile_that_cannot_be_written_keeps_its_error_code() {
    let registry = Registry::start(&[
        Package {
            spec: "a@1.0.0",
            dependencies: &["b@1.0.0"],
            ..Default::default()
        },
        Package {
            spec: "b@1.0.0",
            dependencies: &["a@2.0.0"],
            ..Default::default()
        },
        Package {
            spec: "a@2.0.0",
            dependencies: &["b@2.0.0"],
            ..Default::default()
        },
        Package {
            spec: "b@2.0.0",
            dependencies: &["a@1.0.0"],
            ..Default::default()
        },
        Package {
            spec: "bun@1.5.0",
            runs: true,
            ..Default::default()
        },
    ]);
    let commands: [(&str, &[&str], &[&str]); 6] = [
        ("bun@1.5.0", &["a@1.0.0"], &["install"]),
        ("bun@1.5.0", &["a@1.0.0"], &["install", "--lockfile-only"]),
        ("bun@1.5.0", &[], &["add", "a@1.0.0"]),
        ("bun@1.5.0", &["a@1.0.0"], &["dedupe"]),
        ("bun@1.5.0", &["a@1.0.0"], &["update"]),
        ("npm@11.21.3", &["a@1.0.0"], &["pm", "use", "bun@1.5.0"]),
    ];
    for (manager, dependencies, args) in commands {
        let project = registry.project();
        let manifest = json!({
            "name": "app", "version": "1.0.0", "private": true,
            "packageManager": manager, "dependencies": ranges(dependencies),
        });
        project.write("package.json", &manifest.to_string());
        if manager.starts_with("npm") {
            project.nub(&["install", "--lockfile-only"]);
        }
        let out = project.command(args).env("CI", "false").output();
        let out = out.expect("spawn nub");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(95), "nub {args:?}:\n{stderr}");
        for part in [
            "ERR_NUB_LOCKFILE_DEPENDENCY_CYCLE",
            "`overrides` in package.json",
        ] {
            assert!(stderr.contains(part), "nub {args:?}:\n{stderr}");
        }
    }
}

/// npm links a `file:` folder and installs its dependencies in it; the others copy it.
/// A `link:` folder is a link to all of them but npm, which can't read one. A switched
/// lockfile has each folder as a first install by the new package manager writes it.
#[test]
fn a_switch_writes_a_folder_as_the_new_package_manager_does() {
    let manager = |spec| Package {
        spec,
        runs: true,
        ..Default::default()
    };
    let registry = Registry::start(&[
        Package {
            spec: "leaf@1.0.0",
            source: "module.exports = 'leaf 1'",
            ..Default::default()
        },
        Package {
            spec: "leaf@2.0.0",
            source: "module.exports = 'leaf 2'",
            ..Default::default()
        },
        manager("npm@11.21.3"),
        manager("pnpm@11.29.1"),
        manager("yarn@1.22.22"),
        manager("bun@1.5.0"),
    ]);
    let project = |links: bool| {
        let around = registry.project();
        let app = Project {
            dir: around.dir.join("app"),
            home: around.home.clone(),
        };
        app.write(".npmrc", &around.read(".npmrc"));
        let folder = |path: &str, dependencies: Value| {
            let dir = app.dir.join(path);
            std::fs::create_dir_all(&dir).unwrap();
            let name = path.rsplit('/').next().unwrap();
            let nested = dependencies.get("nested").is_some();
            let manifest =
                json!({ "name": name, "version": "1.0.0", "dependencies": dependencies });
            std::fs::write(dir.join("package.json"), manifest.to_string()).unwrap();
            let source = if nested {
                "module.exports = [require('leaf'), require('nested')].join()"
            } else {
                "module.exports = require('leaf')"
            };
            std::fs::write(dir.join("index.js"), source).unwrap();
        };
        let leaf = json!({ "leaf": "^1.0.0" });
        folder(
            "inside",
            json!({ "leaf": "^1.0.0", "nested": "file:./nested" }),
        );
        folder("inside/nested", leaf.clone());
        folder("../outside", leaf.clone());
        folder("linked", leaf.clone());
        folder("packages/member/own", leaf);
        folder("peered", json!({}));
        let peered = json!({
            "name": "peered", "version": "1.0.0", "peerDependencies": { "leaf": "1" },
        });
        app.write("peered/package.json", &peered.to_string());
        let mut asks = json!({
            "leaf": "2.0.0", "inside": "file:./inside", "outside": "file:../outside",
        });
        if links {
            asks["linked"] = json!("link:./linked");
            // The project's `leaf` is its peer, whatever it asks for. npm stops there.
            asks["peered"] = json!("file:./peered");
        }
        let manifest = json!({
            "name": "app", "version": "1.0.0", "private": true,
            "workspaces": ["packages/member"], "dependencies": asks,
        });
        app.write("package.json", &manifest.to_string());
        let member = json!({
            "name": "member", "version": "3.0.0",
            "dependencies": { "own": "file:./own" }, "peerDependencies": { "leaf": "2" },
        });
        app.write("packages/member/package.json", &member.to_string());
        app
    };
    let managers = [
        ("npm@11.21.3", "package-lock.json"),
        ("bun@1.5.0", "bun.lock"),
        ("pnpm@11.29.1", "pnpm-lock.yaml"),
        ("nub", "nub.lock"),
        ("yarn@1.22.22", "yarn.lock"),
    ];
    let first_install = |by: &str, links: bool| {
        let app = project(links);
        app.nub(&["pm", "use", by]);
        app.nub(&["install"]);
        app
    };
    // pnpm-lock.yaml has no tarball URLs for the next one to take over.
    let without_urls = |lockfile: String| -> Vec<String> {
        let parts = lockfile.split_inclusive([',', '\n']).map(str::trim);
        let is_url = |part: &str| part.contains("\"http") || part == "\"\",";
        let kept = parts.filter(|part| !part.is_empty() && !is_url(part));
        kept.map(String::from).collect()
    };
    for (from, written) in &managers[..3] {
        for (to, lockfile) in managers.iter().filter(|(to, _)| to != from) {
            let links = !from.starts_with("npm") && !to.starts_with("npm");
            let app = first_install(from, links);
            app.nub(&["pm", "use", to]);
            assert!(!app.dir.join(written).exists());
            let switched = app.read(lockfile);
            // A switch writes a yarn.lock for Yarn 1, which an install doesn't.
            if *lockfile != "yarn.lock" {
                let first = first_install(to, links).read(lockfile);
                assert_eq!(
                    without_urls(switched),
                    without_urls(first),
                    "{from} to {to}"
                );
            }
            for folder in ["", "inside", "packages/member", "packages/member/own"] {
                let _ = std::fs::remove_dir_all(app.dir.join(folder).join("node_modules"));
            }
            app.nub(&["install", "--frozen-lockfile"]);
            assert_eq!(app.load("inside"), "leaf 1,leaf 1", "{from} to {to}");
            if links {
                assert_eq!(app.load("peered"), "leaf 2", "{from} to {to}");
            }
            let member = Project {
                dir: app.dir.join("packages/member"),
                home: app.home.clone(),
            };
            assert_eq!(member.load("own"), "leaf 1", "{from} to {to}");
        }
    }

    let app = first_install("bun@1.5.0", true);
    let before = app.read("package.json");
    let refused = app.nub_fails(&["pm", "use", "npm@11.21.3"]);
    let named = "package.json: dependencies.linked (link:./linked)";
    assert!(refused.contains(named), "{refused}");
    assert_eq!(app.read("package.json"), before);
}

/// A folder has versions of its own, wherever a lockfile keeps them. What it depends on
/// stays where it is as long as its range allows that, whatever version the project has: in
/// an install and an `add`, and in a switch.
#[test]
fn a_folder_keeps_its_own_locked_versions() {
    let version = |spec| Package {
        spec,
        source: "module.exports = require('./package.json').version",
        ..Default::default()
    };
    let manager = |spec| Package {
        spec,
        runs: true,
        ..Default::default()
    };
    let registry = Registry::start(&[
        version("leaf@1.0.0"),
        version("leaf@1.1.0"),
        version("other@1.0.0"),
        manager("npm@11.21.3"),
        manager("pnpm@11.29.1"),
        manager("bun@1.5.0"),
    ]);
    let managers = ["npm@11.21.3", "pnpm@11.29.1", "bun@1.5.0", "nub"];
    for (own, projects) in [("1.0.0", "1.1.0"), ("1.1.0", "1.0.0")] {
        for from in managers {
            let app = registry.project();
            app.write("folder/index.js", "module.exports = require('leaf')");
            let folder = |leaf: &str| {
                let asks = json!({ "leaf": leaf });
                let folder = json!({ "name": "folder", "version": "1.0.0", "dependencies": asks });
                app.write("folder/package.json", &folder.to_string());
            };
            folder(own);
            let manifest = json!({
                "name": "app", "version": "1.0.0", "private": true,
                "dependencies": { "folder": "file:./folder", "leaf": projects },
            });
            app.write("package.json", &manifest.to_string());
            app.nub(&["pm", "use", from]);
            app.nub(&["install"]);
            let keeps = |step: &str| {
                for dir in ["", "folder"] {
                    let _ = std::fs::remove_dir_all(app.dir.join(dir).join("node_modules"));
                }
                app.nub(&["install", "--frozen-lockfile"]);
                let has = [app.load("folder"), app.load("leaf")];
                assert_eq!(has, [own, projects], "{from}, {step}");
            };
            folder("^1.0.0");
            app.nub_outside_ci(&["install"]);
            keeps("a wider range");
            app.nub(&["add", "other"]);
            keeps("an unrelated add");
            for to in managers.iter().filter(|to| **to != from) {
                app.nub(&["pm", "use", to]);
                keeps(to);
                app.nub(&["pm", "use", from]);
                keeps("back");
            }
        }
    }
}

/// bun.lock has a path where package-lock.json has the version of a workspace's project,
/// and no peers of it.
#[test]
fn a_switch_from_bun_to_npm_records_what_each_project_is() {
    let registry = Registry::start(&[
        Package {
            spec: "leaf@2.0.0",
            ..Default::default()
        },
        Package {
            spec: "npm@11.21.3",
            runs: true,
            ..Default::default()
        },
    ]);
    let peers = json!({
        "peerDependencies": { "leaf": "2", "other": "1" },
        "peerDependenciesMeta": { "other": { "optional": true } },
    });
    let mut member = peers.clone();
    member["version"] = "3.0.0".into();
    let root = registry.workspace("bun@1.5.0", &peers, &[("member", member.clone())]);
    root.nub(&["install"]);
    root.nub(&["pm", "use", "npm@11.21.3"]);
    let lockfile: Value = serde_json::from_str(&root.read("package-lock.json")).unwrap();
    for (path, own) in [("", &peers), ("packages/member", &member)] {
        let recorded = &lockfile["packages"][path];
        for (field, value) in own.as_object().unwrap() {
            assert_eq!(&recorded[field], value, "{recorded}");
        }
    }
}

/// What the Yarn 1 fill resolves was never locked, so it is vetted as a fresh
/// resolve's picks are, before anything is fetched: here, by the security
/// scanner.
#[test]
fn a_yarn_1_fill_is_vetted_as_a_fresh_resolve() {
    let registry = Registry::start(&[
        Package {
            spec: "parent@1.0.0",
            dependencies: &["child@1.0.0"],
            source: "module.exports = require('child')",
            ..Default::default()
        },
        Package {
            spec: "child@1.0.0",
            source: "module.exports = 'child 1.0.0'",
            ..Default::default()
        },
    ]);
    let manifest = json!({
        "name": "app", "version": "1.0.0", "private": true,
        "dependencies": ranges(&["parent@1.0.0"]),
    });
    let project = registry.yarn_project(manifest, &["parent@1.0.0"]);
    let scanner = project.dir.join("scanner.mjs");
    project.write(
        "scanner.mjs",
        "export const scanner = { version: '1', async scan({ packages }) {\n\
         \x20 return packages.filter((p) => p.name === 'child')\n\
         \x20   .map((p) => ({ level: 'fatal', package: p.name, description: 'flagged by the test' }));\n\
         } };\n",
    );
    let npmrc = std::fs::read_to_string(project.dir.join(".npmrc")).unwrap();
    project.write(
        ".npmrc",
        &format!("{npmrc}securityScanner={}\n", scanner.display()),
    );
    let stderr = project.nub_fails(&["install", "--frozen-lockfile"]);
    assert!(stderr.contains("flagged by the test"), "{stderr}");
    assert!(!project.dir.join("node_modules/parent").exists());
}

/// The fill resolves in the install's own network mode, so under `--offline`
/// it reads only the cache and names the entry it could not resolve there.
#[test]
fn an_offline_yarn_1_fill_reads_only_the_cache() {
    let registry = Registry::start(&[
        Package {
            spec: "parent@1.0.0",
            dependencies: &["child@1.0.0"],
            source: "module.exports = require('child')",
            ..Default::default()
        },
        Package {
            spec: "child@1.0.0",
            source: "module.exports = 'child 1.0.0'",
            ..Default::default()
        },
    ]);
    let manifest = json!({
        "name": "app", "version": "1.0.0", "private": true,
        "dependencies": ranges(&["parent@1.0.0"]),
    });
    // Both tarballs in the store, and no metadata: a complete yarn.lock needs none.
    registry
        .yarn_project(manifest.clone(), &["parent@1.0.0", "child@1.0.0"])
        .nub(&["install", "--frozen-lockfile"]);
    let project = registry.yarn_project(manifest, &["parent@1.0.0"]);
    let stderr = project.nub_fails(&["install", "--frozen-lockfile", "--offline"]);
    assert!(
        stderr.contains("no entry for child@1.0.0") && stderr.contains("offline"),
        "{stderr}"
    );
}

/// Yarn 1 installs only what the manifests request, so a leftover yarn.lock
/// entry whose own dependency has no entry, and exists nowhere, stops nothing.
#[test]
fn a_leftover_yarn_1_entry_is_not_filled() {
    let registry = Registry::start(&[
        Package {
            spec: "parent@1.0.0",
            source: "module.exports = 'parent'",
            ..Default::default()
        },
        Package {
            spec: "leftover@1.0.0",
            dependencies: &["ghost@1.0.0"],
            source: "module.exports = 'leftover'",
            ..Default::default()
        },
    ]);
    let manifest = json!({
        "name": "app", "version": "1.0.0", "private": true,
        "dependencies": ranges(&["parent@1.0.0"]),
    });
    let project = registry.yarn_project(manifest, &["parent@1.0.0", "leftover@1.0.0"]);
    project.nub(&["install", "--frozen-lockfile"]);
    assert_eq!(project.load("parent"), "parent");
    assert!(!project.dir.join("node_modules/leftover").exists());
}

/// OSV says nothing about packages from another registry, so an offline install
/// of them owes no advisory check, even a required one.
#[test]
fn an_offline_install_with_nothing_to_ask_osv_passes_a_required_check() {
    let registry = Registry::start(&[Package {
        spec: "parent@1.0.0",
        source: "module.exports = 'parent'",
        ..Default::default()
    }]);
    let manifest = json!({
        "name": "app", "version": "1.0.0", "private": true,
        "dependencies": ranges(&["parent@1.0.0"]),
    });
    let project = registry.yarn_project(manifest, &["parent@1.0.0"]);
    project.nub(&["install", "--frozen-lockfile"]);
    std::fs::remove_dir_all(project.dir.join("node_modules")).unwrap();
    let npmrc = std::fs::read_to_string(project.dir.join(".npmrc")).unwrap();
    project.write(
        ".npmrc",
        &format!("{npmrc}advisoryCheckOnInstall=required\n"),
    );
    project.nub(&["install", "--offline", "--frozen-lockfile"]);
    assert_eq!(project.load("parent"), "parent");
}

/// `add`, `update`, `remove` and `dedupe` take pnpm's `--offline` and `--prefer-offline`,
/// as `install` does. Offline nothing connects, the checks of a new package and the install
/// that prepares a git dependency included.
#[test]
fn a_command_that_ends_in_an_install_works_from_the_cache_alone() {
    let specs = ["leaf@1.0.0", "leaf@1.1.0", "fresh@1.0.0", "tool@1.0.0"];
    let registry = Registry::start(&specs.map(|spec| Package {
        spec,
        ..Default::default()
    }));
    let prepared = json!({
        "name": "prep", "version": "1.0.0", "scripts": { "prepare": "node index.js" },
        "devDependencies": { "tool": "1.0.0" },
    });
    let files = [
        ("package.json", &*prepared.to_string()),
        ("index.js", "require('tool')"),
        (".npmrc", &*format!("registry={}\n", registry.url)),
    ];
    let prep = registry.repository("prep", &files);
    let project = |home: &str, dependencies: Value| {
        let project = registry.project_at_home(home);
        let manifest = json!({
            "name": "app", "dependencies": dependencies,
            "allowScripts": { format!("prep@{prep}"): true },
        });
        project.write("package.json", &manifest.to_string());
        // A global add reads no project's.
        std::fs::write(project.home.join(".npmrc"), project.read(".npmrc")).unwrap();
        project
    };
    // The test's registry is also the proxy, so it hears of every other host too.
    let run = |project: &Project, args: &[&str]| {
        registry.asked.lock().unwrap().clear();
        let mut nub = project.command(args);
        nub.env("CI", "true").env("NO_PROXY", "127.0.0.1");
        for variable in ["HTTP_PROXY", "HTTPS_PROXY"] {
            nub.env(variable, &registry.url);
        }
        let out = nub.output().expect("spawn nub");
        let asked = std::mem::take(&mut *registry.asked.lock().unwrap());
        let output = String::from_utf8_lossy(&[out.stdout, out.stderr].concat()).into_owned();
        (out.status.success(), asked, output)
    };
    let leaf = json!({ "leaf": "^1.0.0" });
    let filled = project("home", leaf.clone());
    assert!(run(&filled, &["install"]).0);
    assert!(run(&filled, &["add", "leaf@1.0.0"]).0);
    assert!(run(&filled, &["add", &prep]).0);

    let offline = |project: &Project, args: &[&str], misses: Option<&str>| {
        let (succeeded, asked, output) = run(project, &[args, &["--offline"]].concat());
        assert_eq!(asked, [""; 0], "{args:?}: {output}");
        assert_eq!(succeeded, misses.is_none(), "{args:?}: {output}");
        let says = |name| output.contains(name) && output.contains("ERR_NUB_OFFLINE");
        assert!(misses.is_none_or(says), "{args:?}: {output}");
    };
    let version = |project: &Project| {
        let leaf = project.read("node_modules/leaf/package.json");
        serde_json::from_str::<Value>(&leaf).unwrap()["version"].to_string()
    };
    let app = project("home", leaf);
    offline(&app, &["add", "leaf@1.0.0"], None);
    assert_eq!(version(&app), "\"1.0.0\"");
    offline(&app, &["update", "leaf", "--latest"], None);
    assert_eq!(version(&app), "\"1.1.0\"");
    for args in [&["install", &prep][..], &["update"], &["dedupe"]] {
        offline(&app, args, None);
    }
    assert!(app.dir.join("node_modules/prep").exists());
    offline(&app, &["remove", "prep"], None);
    offline(&app, &["add", "-g", "leaf"], None);
    for args in [&["add", "fresh"][..], &["add", "-g", "fresh"]] {
        offline(&app, args, Some("fresh"));
    }
    // A clone of a local repository needs no network, but what prepares it isn't cached.
    offline(&project("empty", json!({})), &["add", &prep], Some("tool"));

    let (succeeded, asked, output) = run(&app, &["add", "fresh", "--prefer-offline"]);
    assert!(succeeded && !asked.is_empty(), "{output}");
    let (succeeded, asked, output) = run(&app, &["update", "--prefer-offline"]);
    let asked = asked.iter().any(|path| path.contains("leaf"));
    assert!(succeeded && !asked, "{output}");

    // The packages of the public registry are checked before they are added.
    let public = project("public", json!({}));
    std::fs::remove_file(public.home.join(".npmrc")).unwrap();
    public.write(".npmrc", "fetch-retries=0\n");
    let missing = "nowhere-in-the-cache";
    offline(&public, &["add", missing], Some(missing));
    let (_, asked, output) = run(&public, &["add", missing]);
    assert!(!asked.is_empty(), "{output}");
    public.write(".npmrc", "advisoryCheck=required\n");
    let (succeeded, asked, output) = run(&public, &["add", missing, "--offline"]);
    assert!(!succeeded && asked.is_empty(), "{asked:?}: {output}");
    assert!(output.contains("ERR_NUB_ADVISORY_CHECK_FAILED"), "{output}");
}

/// A package the Yarn 1 fill resolves keeps the publish time the resolve
/// recorded, so the `defaultTrust` floor's cooling window can clear its build.
/// The complete lockfile is the control: its pick is inherited, and an
/// inherited pick has no time to read.
#[test]
fn a_default_trusted_build_the_yarn_1_fill_resolves_runs() {
    for specs in [&["parent@1.0.0", "esbuild@1.0.0"][..], &["parent@1.0.0"]] {
        let registry = Registry::start(&[
            Package {
                spec: "parent@1.0.0",
                dependencies: &["esbuild@1.0.0"],
                source: "module.exports = 'parent'",
                ..Default::default()
            },
            Package {
                spec: "esbuild@1.0.0",
                postinstall: "require('fs').appendFileSync(process.env.BUILDS, 'esbuild ')",
                ..Default::default()
            },
        ]);
        let manifest = json!({
            "name": "app", "version": "1.0.0", "private": true,
            "dependencies": ranges(&["parent@1.0.0"]),
        });
        let project = registry.yarn_project(manifest, specs);
        let npmrc = std::fs::read_to_string(project.dir.join(".npmrc")).unwrap();
        project.write(
            ".npmrc",
            &format!("{npmrc}defaultTrust=true\nminimumReleaseAge=1440\n"),
        );
        let log = registry.root.join("builds.log");
        let out = project
            .command(&["install", "--frozen-lockfile"])
            .env("CI", "true")
            .env("BUILDS", &log)
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "{specs:?}: {stderr}");
        let builds = std::fs::read_to_string(&log).unwrap_or_default();
        assert_eq!(builds, "esbuild ", "{specs:?}: {stderr}");

        // A rebuild runs what the install built, though it vets nothing itself. It
        // knows only what the lockfile holds.
        if specs.contains(&"esbuild@1.0.0") {
            let out = project
                .command(&["rebuild"])
                .env("BUILDS", &log)
                .output()
                .unwrap();
            let stderr = String::from_utf8_lossy(&out.stderr);
            assert!(out.status.success(), "{stderr}");
            let builds = std::fs::read_to_string(&log).unwrap();
            assert_eq!(builds, "esbuild esbuild ", "{stderr}");
        }
    }
}

/// What the Yarn 1 fill vets is what the install reaches, as a fresh resolve
/// vets what it resolved: a leftover yarn.lock entry nothing requests is not a
/// pick, so a scanner verdict on it stops nothing.
#[test]
fn a_yarn_1_fill_vets_only_what_the_install_reaches() {
    let registry = Registry::start(&[
        Package {
            spec: "parent@1.0.0",
            dependencies: &["child@1.0.0"],
            source: "module.exports = require('child')",
            ..Default::default()
        },
        Package {
            spec: "child@1.0.0",
            source: "module.exports = 'child 1.0.0'",
            ..Default::default()
        },
        Package {
            spec: "leftover@1.0.0",
            source: "module.exports = 'leftover'",
            ..Default::default()
        },
    ]);
    let manifest = json!({
        "name": "app", "version": "1.0.0", "private": true,
        "dependencies": ranges(&["parent@1.0.0"]),
    });
    let project = registry.yarn_project(manifest, &["parent@1.0.0", "leftover@1.0.0"]);
    let scanned = project.dir.join("scanned.txt");
    project.write(
        "scanner.mjs",
        &format!(
            "import {{ writeFileSync }} from 'node:fs';\n\
             export const scanner = {{ version: '1', async scan({{ packages }}) {{\n\
             \x20 writeFileSync({}, packages.map((p) => p.name).sort().join(' '));\n\
             \x20 return packages.filter((p) => p.name === 'leftover')\n\
             \x20   .map((p) => ({{ level: 'fatal', package: p.name, description: 'flagged by the test' }}));\n\
             }} }};\n",
            json!(scanned.display().to_string()),
        ),
    );
    let npmrc = std::fs::read_to_string(project.dir.join(".npmrc")).unwrap();
    let scanner = project.dir.join("scanner.mjs");
    project.write(
        ".npmrc",
        &format!("{npmrc}securityScanner={}\n", scanner.display()),
    );
    project.nub(&["install", "--frozen-lockfile"]);
    assert_eq!(std::fs::read_to_string(&scanned).unwrap(), "child parent");
    assert_eq!(project.load("parent"), "child 1.0.0");
}

/// The Yarn 1 fill's scanner sees the graph the install links, peers bound:
/// a yarn.lock records no peers, so the provider of one is reached only once
/// the packages' manifests are read.
#[test]
fn a_yarn_1_fill_vets_the_peer_its_install_binds() {
    let registry = Registry::start(&[
        Package {
            spec: "parent@1.0.0",
            dependencies: &["child@1.0.0"],
            peers: &["provider@1.0.0"],
            source: "module.exports = require('provider')",
            ..Default::default()
        },
        Package {
            spec: "child@1.0.0",
            ..Default::default()
        },
        Package {
            spec: "provider@1.0.0",
            source: "module.exports = 'provider'",
            ..Default::default()
        },
    ]);
    let manifest = json!({
        "name": "app", "version": "1.0.0", "private": true,
        "dependencies": ranges(&["parent@1.0.0"]),
    });
    let project = registry.yarn_project(manifest, &["parent@1.0.0", "provider@1.0.0"]);
    let scanned = project.dir.join("scanned.txt");
    project.write(
        "scanner.mjs",
        &format!(
            "import {{ writeFileSync }} from 'node:fs';\n\
             export const scanner = {{ version: '1', async scan({{ packages }}) {{\n\
             \x20 writeFileSync({}, packages.map((p) => p.name).sort().join(' '));\n\
             \x20 return [];\n\
             }} }};\n",
            json!(scanned.display().to_string()),
        ),
    );
    let npmrc = std::fs::read_to_string(project.dir.join(".npmrc")).unwrap();
    let scanner = project.dir.join("scanner.mjs");
    project.write(
        ".npmrc",
        &format!("{npmrc}securityScanner={}\n", scanner.display()),
    );
    project.nub(&["install", "--frozen-lockfile"]);
    assert_eq!(project.load("parent"), "provider");
    let scanned = std::fs::read_to_string(&scanned).unwrap();
    assert_eq!(scanned, "child parent provider");
}

/// Yarn 1 and pnpm install nothing for a lockfile entry no importer reaches,
/// and so run no build of it, however its build is allowed.
#[test]
fn an_entry_no_importer_reaches_is_neither_installed_nor_built() {
    fn holds(dir: &Path, name: &str) -> bool {
        std::fs::read_dir(dir)
            .into_iter()
            .flatten()
            .flatten()
            .any(|entry| {
                let file = entry.file_name().into_string().unwrap();
                file == name
                    || file.starts_with(&format!("{name}@"))
                    || (entry.file_type().unwrap().is_dir() && holds(&entry.path(), name))
            })
    }
    let registry = Registry::start(&[
        Package {
            spec: "parent@1.0.0",
            source: "module.exports = 'parent'",
            ..Default::default()
        },
        Package {
            spec: "leftover@1.0.0",
            postinstall: "require('fs').appendFileSync(process.env.BUILDS, 'leftover ')",
            ..Default::default()
        },
    ]);
    let log = registry.root.join("builds.log");
    let specs = ["parent@1.0.0", "leftover@1.0.0"];
    for (kind, file) in [
        (LockfileKind::Yarn, "yarn.lock"),
        (LockfileKind::Pnpm, "pnpm-lock.yaml"),
    ] {
        let project = registry.project();
        project.write(
            "package.json",
            &json!({
                "name": "app", "version": "1.0.0", "private": true,
                "dependencies": ranges(&["parent@1.0.0"]),
                "allowScripts": { "leftover": true },
            })
            .to_string(),
        );
        project.write(file, &registry.lockfile(kind, &["parent@1.0.0"], &specs));
        let out = project
            .command(&["install", "--frozen-lockfile"])
            .env("CI", "true")
            .env("BUILDS", &log)
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "{file}: {stderr}");
        assert_eq!(project.load("parent"), "parent", "{file}");
        let node_modules = project.dir.join("node_modules");
        assert!(
            !holds(&node_modules, "leftover"),
            "{file}: leftover was installed"
        );
        assert_eq!(
            std::fs::read_to_string(&log).unwrap_or_default(),
            "",
            "{file}"
        );
    }
}

/// An npm workspace whose member `app`, with these dependency sections, has the
/// member `lib` in `packages/library` as a peer or gets it for one of `plugin`.
fn npm_workspace_with_a_member_as_peer(registry: &Registry, sections: &Value) -> Project {
    let project = registry.project();
    let mut app = json!({ "name": "app", "version": "1.0.0" });
    let sections = sections.as_object().unwrap().clone();
    app.as_object_mut().unwrap().extend(sections);
    project.write(
        "package.json",
        &json!({
            "name": "root", "private": true, "packageManager": "npm@11.20.0",
            "workspaces": ["packages/*"],
        })
        .to_string(),
    );
    for (dir, manifest) in [
        ("app", app),
        ("library", json!({ "name": "lib", "version": "1.0.5" })),
    ] {
        std::fs::create_dir_all(project.dir.join("packages").join(dir)).unwrap();
        project.write(
            &format!("packages/{dir}/package.json"),
            &manifest.to_string(),
        );
    }
    project.write("packages/library/index.js", "module.exports = 'member'");
    project
}

/// A registry that has `lib` too, and `plugin` with it as a peer.
fn registry_with_the_name_of_a_member() -> Registry {
    Registry::start(&[
        Package {
            spec: "lib@1.0.5",
            source: "module.exports = 'registry'",
            ..Default::default()
        },
        Package {
            spec: "plugin@1.0.0",
            peers: &["lib@^1.0.0"],
            source: "module.exports = require('lib')",
            ..Default::default()
        },
    ])
}

/// npm links every workspace member, and so its lockfile has each as a link, one
/// that is a peer of another member or of a package included.
#[test]
fn an_npm_lockfile_links_a_member_that_is_a_peer() {
    let registry = registry_with_the_name_of_a_member();
    let lib = json!({ "lib": "^1.0.0" });
    for (sections, loads) in [
        (json!({ "peerDependencies": lib }), "lib"),
        (
            json!({ "peerDependencies": lib, "devDependencies": lib }),
            "lib",
        ),
        (json!({ "dependencies": { "plugin": "1.0.0" } }), "plugin"),
    ] {
        let project = npm_workspace_with_a_member_as_peer(&registry, &sections);
        let app = Project {
            dir: project.dir.join("packages/app"),
            home: project.home.clone(),
        };
        project.nub(&["install"]);
        let text = std::fs::read_to_string(project.dir.join("package-lock.json")).unwrap();
        let lockfile: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(
            lockfile["packages"]["node_modules/lib"],
            json!({ "resolved": "packages/library", "link": true }),
            "{sections}"
        );
        std::fs::remove_dir_all(project.dir.join("node_modules")).unwrap();
        project.nub(&["install", "--frozen-lockfile"]);
        assert_eq!(app.load(loads), "member", "{sections}");
    }
}

/// A package that depends on another version of a member gets the registry's, which its place
/// in the lockfile must not give to the projects that link the member.
#[test]
fn an_npm_lockfile_keeps_a_link_beside_the_registrys_copy() {
    let package = |spec, dependencies, source| Package {
        spec,
        dependencies,
        source,
        ..Default::default()
    };
    let registry = Registry::start(&[
        package("lib@2.0.0", &[], "module.exports = 'registry'"),
        package(
            "plugin@1.0.0",
            &["lib@^2.0.0"],
            "module.exports = require('lib')",
        ),
        package("other@1.0.0", &[], ""),
        // The copy with a peer that its key names.
        Package {
            peers: &["other@1.0.0"],
            ..package("lib@3.0.0", &[], "module.exports = 'registry'")
        },
        package(
            "plugin@2.0.0",
            &["lib@3.0.0"],
            "module.exports = require('lib')",
        ),
    ]);
    let install = &["install"][..];
    let add = &["add", "-W", "other@1.0.0"][..];
    for (plugin, args) in [
        ("1.0.0", install),
        ("1.0.0", add),
        ("2.0.0", install),
        ("2.0.0", add),
    ] {
        let sections = json!({ "dependencies": { "lib": "^1.0.0", "plugin": plugin } });
        let project = npm_workspace_with_a_member_as_peer(&registry, &sections);
        let app = Project {
            dir: project.dir.join("packages/app"),
            home: project.home.clone(),
        };
        project.nub(args);
        assert_eq!(app.load("lib"), "member", "{plugin}, {args:?}");
        std::fs::remove_dir_all(project.dir.join("node_modules")).unwrap();
        std::fs::remove_dir_all(app.dir.join("node_modules")).unwrap();
        project.nub(&["install", "--frozen-lockfile"]);
        assert_eq!(app.load("lib"), "member", "{plugin}, {args:?}");
        assert_eq!(app.load("plugin"), "registry", "{plugin}, {args:?}");
    }
}

/// A workspace's root can have a member as a peer. `nub.lock` has it among the root's
/// dependencies then, and the next frozen install looks for it there.
#[test]
fn a_member_that_is_a_peer_of_the_root_is_in_nubs_lockfile() {
    let registry = registry_with_the_name_of_a_member();
    let root = json!({ "peerDependencies": { "lib": "^1.0.0" } });
    let lib = json!({ "version": "1.0.5" });
    for manager in ["", "npm@11.21.3", "bun@1.5.0"] {
        let project = registry.workspace(manager, &root, &[("lib", lib.clone())]);
        project.write("packages/lib/index.js", "module.exports = 'member'");
        project.nub(&["install"]);
        if !manager.is_empty() {
            project.nub(&["pm", "use", "nub"]);
        }
        project.nub(&["install", "--frozen-lockfile"]);
        assert_eq!(project.load("lib"), "member", "{manager}");
    }
}

/// Nub 0.11.5 to 0.11.7 wrote such a member as a package without an address, and
/// installed the registry's from that. The member is linked instead: by a frozen
/// install, which leaves the lockfile, by a plain one, which corrects it, and by the
/// first over a tree with the registry's package. Each names it, once.
#[test]
fn a_member_that_an_npm_lockfile_has_as_a_package_is_linked() {
    let registry = registry_with_the_name_of_a_member();
    let sections = json!({
        "dependencies": { "plugin": "1.0.0" },
        "peerDependencies": { "lib": "^1.0.0" },
    });
    for linker in ["isolated", "hoisted"] {
        let project = npm_workspace_with_a_member_as_peer(&registry, &sections);
        let npmrc = std::fs::read_to_string(project.dir.join(".npmrc")).unwrap();
        project.write(".npmrc", &format!("{npmrc}node-linker={linker}\n"));
        let app = Project {
            dir: project.dir.join("packages/app"),
            home: project.home.clone(),
        };
        let loads = || [app.load("lib"), app.load("plugin")];
        let modules = project.dir.join("node_modules");
        let lockfile = project.dir.join("package-lock.json");
        let locked = || std::fs::read_to_string(&lockfile).unwrap();
        let frozen = || {
            let out = project.run(&["install", "--frozen-lockfile"]);
            let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
            assert!(out.status.success(), "{linker}: {stderr}");
            stderr
        };
        let warns = |stderr: &str, place: &str| {
            let named = format!(
                "lib@1.0.5 is the workspace member packages/library, but {place} had a registry's package for it"
            );
            let codes = stderr
                .matches("WARN_NUB_PACKAGE_FROM_WRONG_REGISTRY")
                .count();
            assert_eq!(codes, 1, "{linker}: {stderr}");
            assert!(stderr.contains(&named), "{linker}: {stderr}");
        };
        let quiet = |stderr: &str| {
            assert!(!stderr.contains("WARN_NUB"), "{linker}: {stderr}");
        };

        project.nub(&["install"]);
        let right = locked();
        let with_entry = |entry: Value| {
            let mut json: Value = serde_json::from_str(&right).unwrap();
            json["packages"]["node_modules/lib"] = entry;
            json.to_string()
        };

        let older = with_entry(json!({ "version": "1.0.5" }));
        std::fs::write(&lockfile, &older).unwrap();
        std::fs::remove_dir_all(&modules).unwrap();
        let stderr = frozen();
        warns(&stderr, "package-lock.json");
        assert!(stderr.contains("Run `nub install` to correct"), "{stderr}");
        assert_eq!(loads(), ["member"; 2], "{linker}");
        assert_eq!(locked(), older, "{linker}");

        warns(&project.nub_outside_ci(&["install"]), "package-lock.json");
        assert_eq!(locked(), right, "{linker}");
        assert_eq!(loads(), ["member"; 2], "{linker}");
        quiet(&project.nub_outside_ci(&["install"]));

        let linked_by_the_older_version = || project.linked_by_an_older_nub("package-lock.json", 4);

        // Its first install linked the member and wrote the entry.
        std::fs::write(&lockfile, &older).unwrap();
        linked_by_the_older_version();
        warns(&project.nub_outside_ci(&["install"]), "package-lock.json");
        assert_eq!(locked(), right, "{linker}");
        quiet(&project.nub_outside_ci(&["install"]));

        // Its next one installed the registry's package, and the lockfile has been
        // corrected since.
        let address = format!("{}lib/-/lib-1.0.5.tgz", registry.url);
        let integrity = &registry.integrity["lib@1.0.5"];
        std::fs::write(
            &lockfile,
            with_entry(json!({ "version": "1.0.5", "resolved": address, "integrity": integrity })),
        )
        .unwrap();
        std::fs::remove_dir_all(&modules).unwrap();
        quiet(&frozen());
        assert_eq!(loads(), ["registry"; 2], "{linker}");
        std::fs::write(&lockfile, &right).unwrap();
        linked_by_the_older_version();
        warns(&project.nub_outside_ci(&["install"]), "node_modules");
        assert_eq!(loads(), ["member"; 2], "{linker}");
        assert_eq!(locked(), right, "{linker}");
        quiet(&project.nub_outside_ci(&["install"]));
    }
}

/// `words` requires another `base` than the root has. `tool` brings both.
fn registry_with_a_peer_the_root_has_no_place_for() -> Registry {
    let package = |spec| Package {
        spec,
        ..Default::default()
    };
    Registry::start(&[
        package("base@1.0.0"),
        package("base@1.1.0"),
        package("base@2.0.0"),
        Package {
            spec: "words@1.0.0",
            peers: &["base@^1.0.0"],
            source: "module.exports = require('base/package.json').version;",
            ..Default::default()
        },
        Package {
            spec: "tool@1.0.0",
            dependencies: &["base@^1.0.0", "words@^1.0.0"],
            source: "module.exports = require('words');",
            ..Default::default()
        },
    ])
}

/// npm finds no peer below the package that requires it, so `npm ci` refuses most lockfiles
/// that have one there. A plain install corrects such a file with the versions it has, and
/// so does `dedupe`, which ends with one. A frozen install takes the file as it is.
#[test]
fn a_plain_install_corrects_a_required_peer_below_its_package() {
    let registry = registry_with_a_peer_the_root_has_no_place_for();
    let file = "package-lock.json";
    let project = registry.project();
    let manifest = json!({ "name": "app", "version": "1.0.0", "packageManager": "npm@11.21.3",
        "dependencies": { "base": "^2.0.0", "tool": "1.0.0" } });
    project.write("package.json", &manifest.to_string());
    let right = registry.lock_behind(&project, file);
    let mut older: Value = serde_json::from_str(&right).unwrap();
    let packages = older["packages"].as_object_mut().unwrap();
    let words = packages.remove("node_modules/tool/node_modules/words");
    let base = packages["node_modules/tool/node_modules/base"].clone();
    packages.insert("node_modules/words".into(), words.expect(&right));
    packages.insert("node_modules/words/node_modules/base".into(), base);
    let older = serde_json::to_string_pretty(&older).unwrap() + "\n";

    for corrects in [&["install", "--offline"][..], &["dedupe"]] {
        // The home that wrote it knows every release. This one has the packages alone.
        let project = Project {
            dir: project.dir.clone(),
            home: registry.root.join(format!("home of {}", corrects[0])),
        };
        project.write(file, &older);
        for leaves in [
            &["install", "--frozen-lockfile"][..],
            &["dedupe", "--check"],
        ] {
            project.nub(leaves);
            assert_eq!(project.read(file), older, "{leaves:?}");
        }
        assert_eq!(project.load("tool"), "1.0.0", "{corrects:?}");
        project.nub_outside_ci(corrects);
        assert_eq!(project.read(file), right, "{corrects:?}");
        assert_eq!(project.load("tool"), "1.0.0", "{corrects:?}");

        // Then there's nothing left to resolve.
        std::fs::remove_dir_all(project.dir.join("node_modules")).unwrap();
        registry.asked.lock().unwrap().clear();
        project.nub_outside_ci(&["install"]);
        assert_eq!(registry.asked(), [""; 0], "{corrects:?}");
        assert_eq!(project.read(file), right, "{corrects:?}");
    }
}

/// A peer that fits nowhere else stays below its package, as `npm install --force` leaves
/// it. The lockfile is up to date then, or every install would resolve it again.
#[test]
fn a_required_peer_without_another_place_leaves_the_lockfile_up_to_date() {
    let registry = registry_with_a_peer_the_root_has_no_place_for();
    let file = "package-lock.json";
    let project = registry.project();
    let manifest = json!({ "name": "app", "version": "1.0.0", "packageManager": "npm@11.21.3",
        "dependencies": { "base": "^2.0.0", "tool": "1.0.0", "words": "1.0.0" } });
    project.write("package.json", &manifest.to_string());
    let mut lock: Value = serde_json::from_str(&registry.lock_behind(&project, file)).unwrap();
    let packages = lock["packages"].as_object_mut().unwrap();
    let base = packages["node_modules/tool/node_modules/base"].clone();
    packages.insert("node_modules/words/node_modules/base".into(), base);
    let lock = serde_json::to_string_pretty(&lock).unwrap() + "\n";
    project.write(file, &lock);

    let resolves = project
        .command(&["install", "--lockfile-only"])
        .env("CI", "false")
        .output();
    let said = String::from_utf8(resolves.unwrap().stderr).unwrap();
    assert!(said.contains("resolution step is skipped"), "{said}");
    for first in [&["install", "--frozen-lockfile"][..], &["install"]] {
        let _ = std::fs::remove_dir_all(project.dir.join("node_modules"));
        project.nub_outside_ci(first);
        let said = project.nub_outside_ci(&["install"]);
        assert!(said.contains("Already up to date"), "{first:?}: {said}");
        assert_eq!(project.read(file), lock, "{first:?}");
        assert_eq!(project.load("words"), "1.0.0", "{first:?}");
    }
}

/// npm's and Bun's lockfiles link every member, and their frozen installs refuse one that has
/// the registry's package for it. Nub before 0.11.9 could write such a lockfile. A plain
/// install corrects it, also where the tree was linked from it.
#[test]
fn a_lockfile_that_has_a_registrys_package_for_a_member_is_outdated() {
    let package = |spec, source| Package {
        spec,
        source,
        ..Default::default()
    };
    let registry = Registry::start(&[
        package("lib@1.5.0", "module.exports = 'registry';"),
        package("other@1.0.0", ""),
        package("other@1.1.0", ""),
        Package {
            dependencies: &["lib@1.5.0"],
            ..package("plugin@1.0.0", "")
        },
    ]);
    let npm_link = "\"node_modules/lib\": {\n      \"resolved\": \"packages/lib\"";
    for (manager, file, link) in [
        ("npm@11.21.3", "package-lock.json", npm_link),
        (
            "bun@1.5.0",
            "bun.lock",
            r#""lib": ["lib@workspace:packages/lib"]"#,
        ),
    ] {
        let root = json!({ "dependencies": { "other": "^1.0.0", "plugin": "1.0.0" } });
        let app = json!({ "dependencies": { "lib": "^1.0.0", "other": "^1.0.0" } });
        let lib = json!({ "dependencies": { "other": "^1.0.0" } });
        // npm and Bun install the `devDependencies` of a member.
        let two = json!({
            "dependencies": { "lib": "^1.0.0" }, "devDependencies": { "lib": "1.5.0" },
        });
        let members = [("app", app), ("lib", lib), ("two", two)];
        let project = registry.workspace(manager, &root, &members);
        project.write("packages/lib/index.js", "module.exports = 'member';");
        let app = project.member("app");
        project.nub(&["install"]);
        project.nub(&["install", "--frozen-lockfile"]);
        assert_eq!(project.member("two").load("lib"), "registry");
        let right = project.read(file);
        assert!(right.contains(link), "{right}");
        let integrity = &registry.integrity["lib@1.5.0"];
        let address = format!("{}{}", registry.url, archive_path("lib", "1.5.0"));
        let damaged = if file == "bun.lock" {
            let entry = format!(r#""lib": ["lib@1.5.0", "{address}", {{}}, "{integrity}"]"#);
            right.replace(link, &entry)
        } else {
            let mut json: Value = serde_json::from_str(&right).unwrap();
            json["packages"]["node_modules/lib"] =
                json!({ "version": "1.5.0", "resolved": address, "integrity": integrity });
            json.to_string()
        };
        let found = format!(
            "{file} {{}} lib@1.5.0 from the registry where the project uses its own package in packages/lib"
        );

        project.write(file, &damaged);
        // Another format would hide it.
        let by_it: [&[&str]; 3] = [
            &["install", "--frozen-lockfile"],
            &["import"],
            &["pm", "use", "nub"],
        ];
        for args in by_it {
            let refused = one_line(&project.nub_fails(args));
            let says =
                found.replace("{}", "has") + " help: run `nub install` and commit the lockfile";
            assert!(refused.contains(&says), "{args:?}: {refused}");
            assert_eq!(project.read(file), damaged, "{args:?}");
        }

        let commands = [
            (&project, &["install"][..]),
            (&project, &["install", "--lockfile-only"]),
            (&project, &["update", "other"]),
            (&app, &["update", "other"]),
            (&project, &["remove", "other"]),
        ];
        for linked_from_it in [false, true] {
            for (dir, args) in commands {
                let at = format!("{file}, {args:?}, linked from it: {linked_from_it}");
                let manifest = dir.read("package.json");
                if linked_from_it {
                    project.write(file, &right);
                    project.nub_outside_ci(&["install"]);
                }
                project.write(file, &damaged);
                if linked_from_it {
                    project.linked_by_an_older_nub(file, 5);
                }
                let stderr = dir.nub_outside_ci(args);
                let says = found.replace("{}", "had");
                assert!(one_line(&stderr).contains(&says), "{at}: {stderr}");
                let written = project.read(file);
                match args[0] {
                    "install" => assert_eq!(written, right, "{at}"),
                    _ => assert!(written.contains(link), "{at}: {written}"),
                }
                let stderr = project.nub_outside_ci(&["install"]);
                assert!(!one_line(&stderr).contains(&says), "{at}, again: {stderr}");
                project.nub(&["install", "--frozen-lockfile"]);
                assert_eq!(app.load("lib"), "member", "{at}");
                dir.write("package.json", &manifest);
            }
        }
    }
}

/// A release moves a member into a range that had the registry's package. The lockfile keeps
/// that one until an update, but in Bun, whose frozen install refuses it.
#[test]
fn a_lockfile_keeps_a_registrys_package_when_a_release_of_the_member_fits() {
    let release = |spec| Package {
        spec,
        source: "module.exports = 'registry';",
        ..Default::default()
    };
    let registry = Registry::start(&[release("lib@1.5.0"), release("lib@2.0.0")]);
    for (file, manager) in FORMATS {
        let app = json!({ "dependencies": { "lib": "^2.0.0" } });
        let user = json!({ "peerDependencies": { "lib": "^1.0.0" } });
        let members = [("app", app), ("lib", json!({})), ("user", user)];
        let project = registry.workspace(manager, &json!({}), &members);
        project.nub(&["install"]);
        let locked = project.read(file);
        project.nub(&["install", "--frozen-lockfile"]);

        let released = project
            .read("packages/lib/package.json")
            .replace("1.0.0", "2.1.0");
        project.write("packages/lib/package.json", &released);
        project.write("packages/lib/index.js", "module.exports = 'member';");
        let loads = if file == "bun.lock" {
            project.nub_fails(&["install", "--frozen-lockfile"]);
            project.nub_outside_ci(&["install"]);
            "member"
        } else {
            project.nub(&["install", "--frozen-lockfile"]);
            assert_eq!(project.read(file), locked);
            "registry"
        };
        assert_eq!(project.member("app").load("lib"), loads, "{file}");
    }
}

/// Yarn installs none of a workspace member's own peers, but it links every
/// workspace and hoists packages to the root, so the member reaches a peer that
/// a workspace or the lockfile provides. The install links those into the
/// member, and leaves one nothing provides unmet instead of calling yarn.lock
/// out of date.
#[test]
fn a_yarn_workspace_member_reaches_the_peers_its_workspace_provides() {
    let registry = Registry::start(&[
        Package {
            spec: "parent@1.0.0",
            dependencies: &["leaf@1.0.0"],
            source: "module.exports = 'parent'",
            ..Default::default()
        },
        Package {
            spec: "leaf@1.0.0",
            source: "module.exports = 'leaf 1.0.0'",
            ..Default::default()
        },
    ]);
    let manifest = json!({
        "name": "root", "version": "1.0.0", "private": true, "workspaces": ["a", "b"],
        "dependencies": ranges(&["parent@1.0.0"]),
    });
    let project = registry.yarn_project(manifest, &["parent@1.0.0", "leaf@1.0.0"]);
    for (dir, manifest) in [
        (
            "a",
            json!({ "name": "a", "version": "1.0.0",
                "peerDependencies": { "b": "^1.0.0", "leaf": "^1.0.0", "absent": "^1.0.0" } }),
        ),
        ("b", json!({ "name": "b", "version": "1.0.0" })),
    ] {
        std::fs::create_dir_all(project.dir.join(dir)).unwrap();
        project.write(&format!("{dir}/package.json"), &manifest.to_string());
    }
    project.write("b/index.js", "module.exports = 'b'");
    project.nub(&["install", "--frozen-lockfile"]);
    let member = Project {
        dir: project.dir.join("a"),
        home: project.home.clone(),
    };
    assert_eq!(member.load("b"), "b");
    assert_eq!(member.load("leaf"), "leaf 1.0.0");
}

/// The root has a version of a member's peer that its range excludes, and the graph
/// has one in range. Each member loads what the package manager that wrote the
/// lockfile loads, and a resolve with no lockfile agrees. npm nests the version in
/// range; Bun and Yarn leave the root's.
#[test]
fn a_member_loads_the_copy_of_a_peer_that_the_projects_package_manager_loads() {
    macro_rules! fixture {
        ($name:literal) => {
            include_str!(concat!(
                "../../../tests/fixtures/member-peer-lockfiles/",
                $name
            ))
        };
    }
    let packages = [
        Package {
            spec: "backend@1.0.0",
            source: "module.exports = '1.0.0'",
            ..Default::default()
        },
        Package {
            spec: "backend@2.0.0",
            source: "module.exports = '2.0.0'",
            ..Default::default()
        },
        Package {
            spec: "needs@1.0.0",
            peers: &["backend@2.0.0"],
            source: "module.exports = require('backend')",
            ..Default::default()
        },
        Package {
            spec: "wants@1.0.0",
            peers: &["backend@2.0.0"],
            meta_peers: &["backend"],
            source: "module.exports = require('backend')",
            ..Default::default()
        },
        Package {
            spec: "tool@1.0.0",
            dependencies: &["backend@2.0.0"],
            ..Default::default()
        },
    ];
    let registry = Registry::start(&packages);
    // yarn.lock doesn't say which copy Yarn hoists. For a required peer, `needs`
    // here, the install takes the one in range, and Yarn loads the root's.
    let (npm, bun) = (fixture!("package-lock.json"), fixture!("bun.lock"));
    let (classic, berry) = (fixture!("yarn-classic.lock"), fixture!("yarn-berry.lock"));
    for (manager, file, lockfile, needs, wants) in [
        (
            "npm@11.0.0",
            "package-lock.json",
            npm,
            Some("2.0.0"),
            "2.0.0",
        ),
        ("bun@1.5.0", "bun.lock", bun, Some("1.0.0"), "1.0.0"),
        ("yarn@1.22.22", "yarn.lock", classic, None, "1.0.0"),
        ("yarn@4.19.0", "yarn.lock", berry, None, "1.0.0"),
    ] {
        let mut lockfile = lockfile.replace("https://registry.npmjs.org/", &registry.url);
        for pkg in &packages {
            let integrity = &registry.integrity[pkg.spec];
            lockfile = lockfile.replace(&format!("<{}>", pkg.spec), integrity);
        }
        let project = registry.project();
        let members = ["a", "b"].map(|member| Project {
            dir: project.dir.join(member),
            home: project.home.clone(),
        });
        let root = json!({
            "name": "root", "version": "1.0.0", "private": true, "packageManager": manager,
            "workspaces": ["a", "b"], "dependencies": ranges(&["backend@1.0.0"]),
        });
        project.write("package.json", &root.to_string());
        for (member, name, specs) in [
            (&members[0], "member-a", &["needs@1.0.0"][..]),
            (&members[1], "member-b", &["tool@1.0.0", "wants@1.0.0"][..]),
        ] {
            std::fs::create_dir_all(&member.dir).unwrap();
            let manifest = json!({
                "name": name, "version": "1.0.0", "private": true, "dependencies": ranges(specs),
            });
            member.write("package.json", &manifest.to_string());
        }
        project.write(".yarnrc.yml", "nodeLinker: node-modules\n");
        project.write(file, &lockfile);
        let check = |what: &str| {
            if let Some(needs) = needs {
                assert_eq!(members[0].load("needs"), needs, "{manager}, {what}");
            }
            assert_eq!(members[1].load("wants"), wants, "{manager}, {what}");
        };

        project.nub(&["install", "--frozen-lockfile"]);
        check("from its lockfile");

        // A Yarn project needs its lockfile, which Nub only reads.
        if file != "yarn.lock" {
            for dir in [&project, &members[0], &members[1]] {
                let _ = std::fs::remove_dir_all(dir.dir.join("node_modules"));
            }
            std::fs::remove_file(project.dir.join(file)).unwrap();
            project.nub(&["install"]);
            check("without a lockfile");
        }
    }
}

/// Yarn 1 keeps a dependency declared in two sections once, in
/// `dependencies` over `devDependencies`, and locks only that one; the other
/// range is not drift.
#[test]
fn a_yarn_1_dependency_repeated_as_a_dev_dependency_installs_as_yarn_1_reads_it() {
    let registry = Registry::start(&[Package {
        spec: "parent@1.0.0",
        source: "module.exports = 'parent'",
        ..Default::default()
    }]);
    let manifest = json!({
        "name": "root", "version": "1.0.0", "private": true, "workspaces": ["a", "b"],
        "dependencies": ranges(&["parent@1.0.0"]),
    });
    let project = registry.yarn_project(manifest, &["parent@1.0.0"]);
    for (dir, manifest) in [
        (
            "a",
            json!({ "name": "a", "version": "1.0.0",
                "dependencies": { "b": "1.0.0" }, "devDependencies": { "b": "0.9.0" } }),
        ),
        ("b", json!({ "name": "b", "version": "1.0.0" })),
    ] {
        std::fs::create_dir_all(project.dir.join(dir)).unwrap();
        project.write(&format!("{dir}/package.json"), &manifest.to_string());
    }
    project.write("b/index.js", "module.exports = 'b 1.0.0'");
    project.nub(&["install", "--frozen-lockfile"]);
    let member = Project {
        dir: project.dir.join("a"),
        home: project.home.clone(),
    };
    assert_eq!(member.load("b"), "b 1.0.0");
}

/// Yarn 2 and later install a name declared in two sections under its
/// `devDependencies` range, still as a production dependency, and lock only
/// that range; the other is not drift.
#[test]
fn a_yarn_berry_dependency_repeated_as_a_dev_dependency_installs_under_the_dev_range() {
    let registry = Registry::start(&[
        Package {
            spec: "child@1.0.0",
            source: "module.exports = 'child 1.0.0'",
            ..Default::default()
        },
        Package {
            spec: "child@2.0.0",
            source: "module.exports = 'child 2.0.0'",
            ..Default::default()
        },
    ]);
    let project = registry.project();
    let manifest = json!({
        "name": "app", "version": "1.0.0", "private": true,
        "dependencies": { "child": "2.0.0" }, "devDependencies": { "child": "1.0.0" },
    });
    project.write("package.json", &manifest.to_string());
    let lockfile = registry.lockfile(LockfileKind::YarnBerry, &["child@1.0.0"], &["child@1.0.0"]);
    project.write("yarn.lock", &lockfile);
    project.write(".yarnrc.yml", "nodeLinker: node-modules\n");
    project.nub(&["install", "--frozen-lockfile"]);
    assert_eq!(project.load("child"), "child 1.0.0");
}

/// `yarn.lock` says nothing about `packageExtensions`, so the next install has to see
/// for itself that they changed.
#[test]
fn a_package_extension_added_to_a_yarn_project_reaches_node_modules() {
    let specs = ["extra@1.0.0", "lib@1.0.0"];
    let registry = Registry::start(&specs.map(|spec| Package {
        spec,
        ..Default::default()
    }));
    let project = registry.project();
    let manifest = json!({
        "name": "app", "version": "1.0.0", "private": true, "dependencies": ranges(&specs),
    });
    project.write("package.json", &manifest.to_string());
    let lockfile = registry.lockfile(LockfileKind::YarnBerry, &specs, &specs);
    project.write("yarn.lock", &lockfile);
    let settings = "nodeLinker: node-modules\n";
    project.write(".yarnrc.yml", settings);
    project.nub(&["install"]);
    let linked = project.entry("lib@1.0.0/node_modules/extra/package.json");
    assert!(!linked.exists());
    let extended = "packageExtensions:\n  \"lib@*\":\n    dependencies:\n      extra: 1.0.0\n";
    project.write(".yarnrc.yml", &format!("{settings}{extended}"));
    project.nub(&["install"]);
    assert!(linked.exists(), "{:?}", project.tree());
}

/// Yarn 2 and later lock a package that the project patched with the whole resolution of
/// what it patched, which says where the package comes from. The registry's package of the
/// same name and version is somebody else's.
#[test]
fn a_package_patched_in_a_yarn_project_comes_from_its_own_source() {
    let own = "const isPatched = require('fs').existsSync(__dirname + '/patched');\n\
               module.exports = isPatched ? 'own, patched' : 'own';\n";
    let theirs = |spec| Package {
        spec,
        source: "module.exports = 'somebody else\\'s'",
        ..Default::default()
    };
    let registry = Registry::start(&[
        theirs("cloned@1.0.0"),
        theirs("renamed@1.0.0"),
        theirs("vendored@1.0.0"),
        Package {
            spec: "real@1.0.0",
            source: own,
            ..Default::default()
        },
    ]);
    let project = registry.project();
    let served = registry.root.join("repositories");
    let repo = served.join("cloned.git");
    let vendored = project.dir.join("vendor/package");
    for (dir, name) in [(&repo, "cloned"), (&vendored, "vendored")] {
        std::fs::create_dir_all(dir).unwrap();
        let manifest = json!({ "name": name, "version": "1.0.0" });
        std::fs::write(dir.join("package.json"), manifest.to_string()).unwrap();
        std::fs::write(dir.join("index.js"), own).unwrap();
    }
    let status = scratch::command("tar")
        .args(["-czf", "vendored.tgz", "package"])
        .current_dir(project.dir.join("vendor"))
        .status()
        .expect("spawn tar");
    assert!(status.success());
    let served = served.to_string_lossy().replace('\\', "/");
    let gitconfig = project.home.join(".gitconfig");
    std::fs::create_dir_all(&project.home).unwrap();
    let settings = format!(
        "[user]\n name = t\n email = t@example.com\n\
         [url \"file:///{}/\"]\n insteadOf = https://git.example.com/\n",
        served.trim_start_matches('/')
    );
    std::fs::write(&gitconfig, settings).unwrap();
    for args in ["init -q", "add -A", "commit -qm init"] {
        git(&repo, &gitconfig, args);
    }
    let commit = git(&repo, &gitconfig, "rev-parse HEAD");

    let patch = "diff --git a/patched b/patched\nnew file mode 100644\n--- /dev/null\n\
                 +++ b/patched\n@@ -0,0 +1 @@\n+yes\n";
    project.write(".yarn/patches/fix.patch", patch);
    project.write(".yarnrc.yml", "nodeLinker: node-modules\n");
    let patched = |source: &str| format!("patch:{source}#~/.yarn/patches/fix.patch");
    let archive = "file:./vendor/vendored.tgz";
    let address = format!("https://git.example.com/cloned.git#commit={commit}");
    let ranges = [
        (
            "cloned",
            patched(&format!(
                "cloned@{}",
                address.replace(':', "%3A").replace('#', "%23")
            )),
        ),
        ("renamed", patched("renamed@npm%3Areal@1.0.0")),
        (
            "vendored",
            patched(
                "vendored@file%3A./vendor/vendored.tgz%23./vendor/vendored.tgz\
                 %3A%3Ahash=1a2b3c&locator=app%2540workspace%253A.",
            ),
        ),
    ];
    let manifest = json!({
        "name": "app", "version": "1.0.0", "private": true, "packageManager": "yarn@4.19.0",
        "dependencies": ranges.iter().cloned().collect::<BTreeMap<_, _>>(),
    });
    project.write("package.json", &manifest.to_string());
    let entry = |key: &str, resolution: &str| {
        format!(
            "\n\"{key}\":\n  version: 1.0.0\n  resolution: \"{resolution}\"\n  \
             languageName: node\n  linkType: hard\n"
        )
    };
    let lockfile = |resolution: &dyn Fn(&str, &str) -> String| {
        let unpatched = [
            entry(&format!("cloned@{address}"), &format!("cloned@{address}")),
            entry("real@npm:1.0.0", "real@npm:1.0.0"),
            entry(
                &format!("vendored@{archive}::locator=app%40workspace%3A."),
                &format!(
                    "vendored@{archive}#./vendor/vendored.tgz::hash=1a2b3c&locator=app%40workspace%3A."
                ),
            ),
        ];
        let patched = ranges
            .iter()
            .map(|(name, range)| entry(&format!("{name}@{range}"), &resolution(name, range)));
        let declared: String = ranges
            .iter()
            .map(|(name, range)| format!("    {name}: \"{range}\"\n"))
            .collect();
        format!(
            "__metadata:\n  version: 8\n  cacheKey: 10c0\n{}\n\"app@workspace:.\":\n  \
             version: 0.0.0-use.local\n  resolution: \"app@workspace:.\"\n  \
             dependencies:\n{declared}  languageName: unknown\n  linkType: soft\n",
            unpatched.into_iter().chain(patched).collect::<String>(),
        )
    };
    let by_yarn = lockfile(&|name, range| {
        let range = range.replace("renamed@npm%3Areal@", "real@npm%3A");
        format!("{name}@{range}::version=1.0.0&hash=4d5e6f")
    });
    let names = ["cloned", "renamed", "vendored"];
    let has_its_own = |case: &str| {
        for name in names {
            assert_eq!(project.load(name), "own, patched", "{name} {case}");
        }
        let asked = registry.asked();
        let is_real = |path: &String| path.starts_with("/real");
        assert!(asked.iter().all(is_real), "{case}: {asked:?}");
    };
    let clean = || {
        let _ = std::fs::remove_dir_all(project.dir.join("node_modules"));
    };

    project.write("yarn.lock", &by_yarn);
    for command in ["ci", "install"] {
        clean();
        project.nub(&[command]);
        has_its_own(command);
        assert_eq!(project.read("yarn.lock"), by_yarn, "{command}");
    }

    // A tree that an older version linked has the registry's.
    clean();
    project.write(
        "yarn.lock",
        &lockfile(&|name, _| format!("{name}@npm:1.0.0")),
    );
    project.nub(&["install"]);
    assert_eq!(project.load("vendored"), "somebody else's");
    project.write("yarn.lock", &by_yarn);
    project.linked_by_an_older_nub("yarn.lock", 7);
    registry.asked();
    project.nub(&["install"]);
    has_its_own("where an older version installed them");
}

/// pnpm puts every manifest through the project's `packageExtensions` and the pnpmfile's
/// `readPackage`, whether it is a published package's, a folder's, an archive's, or a
/// project's own. Its lockfile holds what comes out, and its frozen install compares that.
/// A linked folder is the one exception.
#[test]
fn what_rewrites_a_manifest_reaches_every_package_and_project() {
    const LOADS: &str =
        "module.exports = ['leaf', 'maybe', 'peer'].map((name) => require(name)).join();";
    const PACKAGES: [&str; 4] = ["published", "archive", "address", "folder"];
    let loads = |spec| Package {
        spec,
        source: LOADS,
        ..Default::default()
    };
    let plain = |spec, source| Package {
        spec,
        source,
        ..Default::default()
    };
    let registry = Registry::start(&[
        loads("published@1.0.0"),
        loads("archive@1.0.0"),
        loads("address@1.0.0"),
        plain("leaf@1.0.0", "module.exports = 'leaf';"),
        plain("maybe@1.0.0", "module.exports = 'maybe';"),
        plain("peer@1.0.0", "module.exports = 'peer';"),
    ]);
    let added = "dependencies: { leaf: 1.0.0 }, optionalDependencies: { maybe: 1.0.0 }, \
                 peerDependencies: { peer: 1.0.0 }";
    let extensions = PACKAGES
        .iter()
        .chain(&["one"])
        .fold("packageExtensions:\n".to_string(), |text, name| {
            format!("{text}  {name}: {{ {added} }}\n")
        });
    let hook = "module.exports = { hooks: { readPackage(pkg) {
        require('fs').appendFileSync(`${__dirname}/seen`, `${pkg.name}\\n`);
        if (['published', 'archive', 'address', 'folder', 'one'].includes(pkg.name)) {
            pkg.dependencies.leaf = pkg.optionalDependencies.maybe = '1.0.0';
            pkg.peerDependencies.peer = '1.0.0';
        }
        return pkg;
    } } };";
    for manager in ["pnpm@10.34.10", "pnpm@11.29.1", "pnpm@12.30.1"] {
        for (settings, hook) in [(extensions.as_str(), None), ("", Some(hook))] {
            let case = format!("{manager}, {}", hook.map_or("extensions", |_| "hook"));
            let dependencies = json!({
                "published": "1.0.0",
                "archive": "file:archive.tgz",
                "address": format!("{}{}", registry.url, archive_path("address", "1.0.0")),
                "folder": "file:./folder",
                "linked": "link:./linked",
            });
            let root = json!({ "dependencies": dependencies });
            let project = registry.workspace(manager, &root, &[("one", json!({}))]);
            let archive = registry.root.join("src/archive@1.0.0/package.tgz");
            std::fs::copy(archive, project.dir.join("archive.tgz")).unwrap();
            for name in ["folder", "linked"] {
                let manifest = json!({ "name": name, "version": "1.0.0" });
                project.write(&format!("{name}/package.json"), &manifest.to_string());
                project.write(&format!("{name}/index.js"), LOADS);
            }
            let settings = format!("packages: ['packages/*']\n{settings}");
            project.write("pnpm-workspace.yaml", &settings);
            if let Some(hook) = hook {
                project.write(".pnpmfile.cjs", hook);
            }

            project.nub(&["install"]);
            let lockfile = project.read("pnpm-lock.yaml");
            for args in [&["install", "--frozen-lockfile"][..], &["install"]] {
                std::fs::remove_dir_all(project.dir.join("node_modules")).unwrap();
                project.nub_outside_ci(args);
                assert_eq!(project.read("pnpm-lock.yaml"), lockfile, "{case}, {args:?}");
                for name in PACKAGES {
                    let loaded = project.load(name);
                    assert_eq!(loaded, "leaf,maybe,peer", "{case}, {name}:\n{lockfile}");
                }
                for name in ["leaf", "maybe", "peer"] {
                    let loaded = project.member("one").load(name);
                    assert_eq!(loaded, name, "{case}, one:\n{lockfile}");
                }
            }
            if hook.is_some() {
                let seen = project.read("seen");
                let seen: BTreeSet<&str> = seen.lines().collect();
                assert!(seen.contains("folder"), "{case}: {seen:?}");
                assert!(!seen.contains("linked"), "{case}: {seen:?}");
            }
        }
    }
}

/// Versions up to 0.11.9 took only an extension's `dependencies` to a folder and nothing
/// to a project. Such a lockfile still installs what it has for the folder, and the next
/// plain install completes it. For a project it is refused, as pnpm refuses it.
#[test]
fn a_lockfile_that_lacks_a_part_of_an_extension_is_completed() {
    let registry =
        Registry::start(
            &["leaf@1.0.0", "maybe@1.0.0", "peer@1.0.0"].map(|spec| Package {
                spec,
                ..Default::default()
            }),
        );
    let checksum = |lockfile: &str| {
        let line = lockfile.lines().find(|it| it.starts_with("packageExt"));
        line.unwrap_or_else(|| panic!("no checksum:\n{lockfile}"))
            .to_string()
    };
    let part = "dependencies: { leaf: 1.0.0 }";
    let whole = format!(
        "{part}, optionalDependencies: {{ maybe: 1.0.0 }}, peerDependencies: {{ peer: 1.0.0 }}"
    );
    for manager in ["pnpm@10.34.10", "pnpm@11.29.1", "pnpm@12.30.1"] {
        for (extended, before, installs) in [("folder", part, true), ("one", "", false)] {
            let case = format!("{manager}, {extended}");
            let root = json!({ "dependencies": { "folder": "file:./folder" } });
            let project = registry.workspace(manager, &root, &[("one", json!({}))]);
            project.write("folder/package.json", r#"{ "name": "folder" }"#);
            let extend = |fields: &str| {
                let extensions = format!("packageExtensions:\n  {extended}: {{ {fields} }}\n");
                let settings = format!("packages: ['packages/*']\n{extensions}");
                project.write("pnpm-workspace.yaml", &settings);
                project.nub_outside_ci(&["install"]);
                project.read("pnpm-lock.yaml")
            };
            let older = extend(before);
            let complete = extend(&whole);
            assert_ne!(older.len(), complete.len(), "{case}:\n{complete}");
            let older = older.replace(&checksum(&older), &checksum(&complete));
            project.write("pnpm-lock.yaml", &older);

            std::fs::remove_dir_all(project.dir.join("node_modules")).unwrap();
            match installs {
                true => drop(project.nub(&["install", "--frozen-lockfile"])),
                false => {
                    let stderr = project.nub_fails(&["install", "--frozen-lockfile"]);
                    assert!(stderr.contains("leaf"), "{case}: {stderr}");
                }
            }
            assert_eq!(project.read("pnpm-lock.yaml"), older, "{case}");
            project.nub_outside_ci(&["install"]);
            assert_eq!(project.read("pnpm-lock.yaml"), complete, "{case}");
        }
    }
}

/// pnpm 12's `addMissingPeerTypes` gives a package an optional peer on the types of each
/// of its peers. pnpm 12 refuses a lockfile written under another value of it, and pnpm
/// 11 has no such setting.
#[test]
fn a_pnpm_12_lockfile_has_a_peer_on_the_types_of_each_peer() {
    let registry = Registry::start(&[
        Package {
            spec: "published@1.0.0",
            peers: &["ui@1.0.0"],
            ..Default::default()
        },
        Package {
            spec: "ui@1.0.0",
            ..Default::default()
        },
    ]);
    let install = |project: &Project, setting: &str| {
        project.write("pnpm-workspace.yaml", setting);
        project.nub_outside_ci(&["install"]);
        project.read("pnpm-lock.yaml")
    };
    for (manager, recorded) in [("pnpm@11.29.1", 0), ("pnpm@12.30.1", 2)] {
        let project = registry.project();
        let manifest = json!({
            "name": "app", "version": "1.0.0", "packageManager": manager,
            "dependencies": { "published": "1.0.0", "folder": "file:./folder", "ui": "1.0.0" },
        });
        project.write("package.json", &manifest.to_string());
        let folder = json!({ "name": "folder", "peerDependencies": { "ui": "1.0.0" } });
        project.write("folder/package.json", &folder.to_string());

        let with = install(&project, "addMissingPeerTypes: true\n");
        let count = |text: &str| with.matches(text).count();
        assert_eq!(count("      '@types/ui': '*'\n"), recorded, "{with}");
        let optional = "      '@types/ui':\n        optional: true\n";
        assert_eq!(count(optional), recorded, "{with}");
        let header = with.contains("\n  addMissingPeerTypes: true\n");
        assert_eq!(header, recorded > 0, "{with}");

        std::fs::remove_dir_all(project.dir.join("node_modules")).unwrap();
        project.nub(&["install", "--frozen-lockfile"]);
        let without = install(&project, "addMissingPeerTypes: false\n");
        assert!(!without.contains("ypes"), "{without}");
        let again = install(&project, "addMissingPeerTypes: true\n");
        assert_eq!(again, with, "{manager}");
    }
}

/// Yarn 4 extends its projects as well. A project's block in `yarn.lock` doesn't list what
/// that adds, only an entry of its own does.
#[test]
fn a_yarn_project_gets_what_an_extension_of_its_own_name_adds() {
    let specs = ["extra@1.0.0", "lib@1.0.0"];
    let registry = Registry::start(&specs.map(|spec| Package {
        spec,
        source: "module.exports = 'loaded';",
        ..Default::default()
    }));
    let direct = ["lib@1.0.0"];
    let project = registry.project();
    // Yarn takes the missing version to be 0.0.0.
    let manifest = json!({ "name": "app", "private": true, "dependencies": ranges(&direct) });
    project.write("package.json", &manifest.to_string());
    let lockfile = registry.lockfile(LockfileKind::YarnBerry, &direct, &specs);
    project.write("yarn.lock", &lockfile);
    project.write(
        ".yarnrc.yml",
        "nodeLinker: node-modules\npackageExtensions:\n  app@*:\n    dependencies:\n      extra: 1.0.0\n",
    );
    project.nub(&["install"]);
    assert_eq!(project.load("extra"), "loaded");
    assert_eq!(project.read("yarn.lock"), lockfile);

    let lockfile = registry.lockfile(LockfileKind::YarnBerry, &direct, &direct);
    project.write("yarn.lock", &lockfile);
    let stderr = project.nub_fails(&["install"]);
    assert!(stderr.contains("extra@1.0.0 is not satisfied"), "{stderr}");
}

/// What two extensions of one package need: `mqtt`, which the compatibility database of pnpm
/// and Yarn gives a dependency on `duplexify@^4.1.1`, and `host`, which it doesn't know.
fn registry_of_extended_packages() -> Registry {
    let package = |spec, source| Package {
        spec,
        source,
        ..Default::default()
    };
    Registry::start(&[
        package("mqtt@4.2.6", "module.exports = require('duplexify');"),
        package("duplexify@4.1.1", "module.exports = '4.1.1';"),
        package("duplexify@4.1.3", "module.exports = '4.1.3';"),
        package("host@1.0.0", "module.exports = require('leaf');"),
        Package {
            dependencies: &["twig@^1.0.0"],
            ..package("needs@1.0.0", "module.exports = require('twig');")
        },
        Package {
            dependencies: &["twig@^1.0.0"],
            ..package("asks@1.0.0", "module.exports = require('twig');")
        },
        package("twig@1.0.0", "module.exports = '1.0.0';"),
        package("twig@1.1.0", "module.exports = '1.1.0';"),
        package("leaf@1.0.0", "module.exports = '1.0.0';"),
        package("leaf@1.1.0", "module.exports = '1.1.0';"),
    ])
}

/// Two extensions can name the same dependency of a package, and the first one wins. The
/// project's count in the order they are written in. The compatibility database comes before
/// them in pnpm, and after them in a project of Nub's own. A dependency that the package has
/// keeps its range, also where an extension or a hook makes it optional.
#[test]
fn the_first_extension_that_names_a_dependency_wins() {
    let registry = registry_of_extended_packages();
    let extensions = r#"{
        "mqtt": { "dependencies": { "duplexify": "4.1.1" } },
        "host@1.0.0": { "dependencies": { "leaf": "1.0.0" } },
        "host": { "dependencies": { "leaf": "1.1.0" } },
        "needs": { "optionalDependencies": { "twig": "1.0.0" } }
    }"#;
    for manager in ["", "pnpm@10.34.10", "pnpm@11.29.1", "pnpm@12.30.1"] {
        let project = registry.project();
        let direct = Value::from(ranges(&[
            "asks@1.0.0",
            "host@1.0.0",
            "mqtt@4.2.6",
            "needs@1.0.0",
        ]));
        let mut fields = format!(r#""dependencies": {direct}"#);
        if manager.is_empty() {
            fields += &format!(r#", "packageExtensions": {extensions}"#);
        } else {
            fields += &format!(r#", "packageManager": "{manager}""#);
            let settings = format!("packageExtensions: {extensions}\n");
            project.write("pnpm-workspace.yaml", &settings);
            let hook = "module.exports = { hooks: { readPackage(pkg) {
                if (pkg.name === 'asks') pkg.optionalDependencies = { twig: '1.0.0' };
                return pkg;
            } } };";
            project.write(".pnpmfile.cjs", hook);
        }
        let manifest = format!(r#"{{ "name": "app", "version": "1.0.0", {fields} }}"#);
        project.write("package.json", &manifest);
        for args in [&["install"][..], &["install", "--frozen-lockfile"]] {
            project.nub(args);
            let database = project.load("mqtt");
            let expected = if manager.is_empty() { "4.1.1" } else { "4.1.3" };
            assert_eq!(database, expected, "{manager:?}, {args:?}");
            assert_eq!(project.load("host"), "1.0.0", "{manager:?}, {args:?}");
            assert_eq!(project.load("needs"), "1.1.0", "{manager:?}, {args:?}");
            assert_eq!(project.load("asks"), "1.1.0", "{manager:?}, {args:?}");
            let lockfile = project.read(match manager {
                "" => "nub.lock",
                _ => "pnpm-lock.yaml",
            });
            let optional = "needs@1.0.0:\n    optionalDependencies:\n      twig: 1.1.0\n";
            assert!(lockfile.contains(optional), "{lockfile}");
            std::fs::remove_dir_all(project.dir.join("node_modules")).unwrap();
        }
    }
}

/// Yarn 4 does the same with what it reads from `yarn.lock`, whose blocks have the packages
/// as published. So what an extension adds shows only in the entry it locks.
#[test]
fn a_yarn_project_gets_what_the_first_extension_adds() {
    let registry = registry_of_extended_packages();
    let direct = ["host@1.0.0", "mqtt@4.2.6"];
    let project = registry.project();
    let manifest = json!({ "name": "app", "version": "1.0.0", "dependencies": ranges(&direct) });
    project.write("package.json", &manifest.to_string());
    let settings = "nodeLinker: node-modules\npackageExtensions:\n";
    let host = "  host@^1.0.0:\n    dependencies:\n      leaf: 1.0.0\n  host@*:\n    dependencies:\n      leaf: 1.1.0\n";
    let mqtt = "  mqtt@*:\n    dependencies:\n      duplexify: 4.1.1\n";
    let locked = ["duplexify@4.1.3", "host@1.0.0", "leaf@1.0.0", "mqtt@4.2.6"];
    let lockfile = registry
        .lockfile(LockfileKind::YarnBerry, &direct, &locked)
        .replace(r#""duplexify@npm:4.1.3":"#, r#""duplexify@npm:^4.1.1":"#);
    project.write("yarn.lock", &lockfile);
    for own in [host.to_string(), format!("{host}{mqtt}")] {
        project.write(".yarnrc.yml", &format!("{settings}{own}"));
        project.nub(&["install"]);
        assert_eq!(project.load("mqtt"), "4.1.3", "{own}");
        assert_eq!(project.load("host"), "1.0.0", "{own}");
        std::fs::remove_dir_all(project.dir.join("node_modules")).unwrap();
    }

    // The database of an older Yarn can lack the entry, and then its lockfile does as well.
    let locked = ["host@1.0.0", "leaf@1.0.0", "mqtt@4.2.6"];
    let lockfile = registry.lockfile(LockfileKind::YarnBerry, &direct, &locked);
    project.write("yarn.lock", &lockfile);
    project.write(".yarnrc.yml", &format!("{settings}{host}"));
    project.nub(&["install"]);
    assert_eq!(project.load("host"), "1.0.0");
}

/// npm 12 and Bun 1.4.4 apply the `packageExtensions` of `package.json` and record in the
/// lockfile what that did, so a frozen install refuses one written with other rules.
/// Older versions ignore the field, and so did Nub up to 0.11.9: their lockfile installs
/// as it is wherever no newer version is declared, and the next plain install extends it.
#[test]
fn an_npm_or_bun_lockfile_records_what_the_projects_extensions_did() {
    let registry = Registry::start(&[
        Package {
            spec: "lib@1.0.0",
            source: "module.exports = ['one', 'two'].filter((name) => {
                try { return require(name); } catch { return false; }
            }).join();",
            ..Default::default()
        },
        Package {
            spec: "one@1.0.0",
            ..Default::default()
        },
        Package {
            spec: "two@1.0.0",
            ..Default::default()
        },
    ]);
    let adds = |name: &str| json!({ "lib@^1.0.0": { "dependencies": { name: "^1.0.0" } } });
    for (file, older, newer, record) in [
        (
            "package-lock.json",
            "npm@11.21.3",
            "npm@12.2.3",
            "packageExtensionsHash",
        ),
        ("bun.lock", "bun@1.4.3", "bun@1.4.4", "packageExtensions"),
    ] {
        let project = registry.project();
        let declare = |manager: &str, extensions: Value| {
            let mut manifest = json!({ "name": "app", "dependencies": { "lib": "1.0.0" } });
            for (field, value) in [
                ("packageManager", manager.into()),
                ("packageExtensions", extensions),
            ] {
                if value != "" {
                    manifest[field] = value;
                }
            }
            project.write("package.json", &manifest.to_string());
        };
        let install = |args: &[&str]| {
            let _ = std::fs::remove_dir_all(project.dir.join("node_modules"));
            let stderr = project.nub_outside_ci(args);
            (project.load("lib"), stderr)
        };
        let frozen = ["install", "--frozen-lockfile"];

        declare(older, adds("one"));
        let (loaded, stderr) = install(&["install"]);
        assert_eq!(loaded, "", "{older}");
        assert!(stderr.contains("`packageExtensions` ignored"), "{stderr}");
        let without = project.read(file);
        assert!(!without.contains(record), "{older}: {without}");

        declare("", adds("one"));
        assert_eq!(install(&frozen).0, "", "{file}");
        assert_eq!(project.read(file), without);
        project.nub_outside_ci(&["install"]);
        let with_one = project.read(file);
        assert!(with_one.contains(record), "{with_one}");

        declare(newer, adds("one"));
        let (loaded, stderr) = install(&frozen);
        assert_eq!(loaded, "one", "{newer}: {with_one}");
        assert!(!stderr.contains("ignored"), "{stderr}");
        for (extensions, expected) in [(adds("two"), "two"), ("".into(), ""), (adds("one"), "one")]
        {
            declare(newer, extensions);
            let stderr = project.nub_fails(&frozen);
            assert!(stderr.contains("packageExtensions"), "{newer}: {stderr}");
            assert_eq!(install(&["install"]).0, expected, "{newer}");
            assert_eq!(install(&frozen).0, expected, "{newer}");
        }
        assert_eq!(project.read(file), with_one, "{newer}");

        // npm's hash covers a rule for a package that isn't there.
        let mut extensions = adds("one");
        extensions["none"] = json!({ "dependencies": { "two": "^1.0.0" } });
        declare(newer, extensions);
        assert_eq!(install(&["install"]).0, "one", "{newer}");
        assert_eq!(install(&frozen).0, "one", "{newer}");
    }
}

/// `wrap` declares no peers, and `lib` below it renders with the `react` of whoever
/// installs `wrap`. Earlier releases wrote one `wrap` for both members, bound to the
/// first one's `react`. Such a lockfile installs as written, and the next resolve gives
/// each member its own copy.
#[test]
fn a_lockfile_with_one_copy_for_two_members_installs_and_a_resolve_splits_it() {
    let registry = Registry::start(&[
        Package {
            spec: "react@1.0.0",
            source: "module.exports = '1.0.0'",
            ..Default::default()
        },
        Package {
            spec: "react@2.0.0",
            source: "module.exports = '2.0.0'",
            ..Default::default()
        },
        Package {
            spec: "lib@1.0.0",
            peers: &["react@*"],
            source: "module.exports = require('react')",
            ..Default::default()
        },
        Package {
            spec: "wrap@1.0.0",
            dependencies: &["lib@1.0.0"],
            source: "module.exports = require('lib')",
            ..Default::default()
        },
        Package {
            spec: "extra@1.0.0",
            ..Default::default()
        },
    ]);
    let importer = |member: &str, react: &str| {
        format!(
            "  {member}:
    dependencies:
      react:
        specifier: {react}
        version: {react}
      wrap:
        specifier: 1.0.0
        version: 1.0.0(react@1.0.0)

"
        )
    };
    let package = |spec: &str, rest: &str| {
        let integrity = &registry.integrity[spec];
        format!("  {spec}:\n    resolution: {{integrity: {integrity}}}\n{rest}\n")
    };
    let lockfile = [
        "lockfileVersion: '9.0'

settings:
  autoInstallPeers: true
  excludeLinksFromLockfile: false

importers:

  .: {}

",
        &importer("a", "1.0.0"),
        &importer("b", "2.0.0"),
        "packages:\n\n",
        &package("lib@1.0.0", "    peerDependencies:\n      react: '*'\n"),
        &package("react@1.0.0", ""),
        &package("react@2.0.0", ""),
        &package("wrap@1.0.0", ""),
        "snapshots:

  lib@1.0.0(react@1.0.0):
    dependencies:
      react: 1.0.0

  react@1.0.0: {}

  react@2.0.0: {}

  wrap@1.0.0(react@1.0.0):
    dependencies:
      lib: 1.0.0(react@1.0.0)
    transitivePeerDependencies:
      - react
",
    ]
    .concat();

    for file in ["pnpm-lock.yaml", "nub.lock"] {
        let project = registry.project();
        let mut root = json!({ "name": "root", "version": "1.0.0", "private": true });
        if file == "pnpm-lock.yaml" {
            project.write("pnpm-workspace.yaml", "packages:\n  - a\n  - b\n");
        } else {
            root["workspaces"] = json!(["a", "b"]);
        }
        project.write("package.json", &root.to_string());
        let [a, b] = [("a", "react@1.0.0"), ("b", "react@2.0.0")].map(|(member, react)| {
            let member = Project {
                dir: project.dir.join(member),
                home: project.home.clone(),
            };
            std::fs::create_dir_all(&member.dir).unwrap();
            let manifest = json!({
                "name": member.dir.file_name().unwrap().to_str(), "version": "1.0.0",
                "dependencies": ranges(&[react, "wrap@1.0.0"]),
            });
            member.write("package.json", &manifest.to_string());
            member
        });
        project.write(file, &lockfile);

        project.nub(&["install", "--frozen-lockfile"]);
        assert_eq!(a.load("wrap"), "1.0.0", "{file}");
        assert_eq!(b.load("wrap"), "1.0.0", "{file}");
        let written = std::fs::read_to_string(project.dir.join(file)).unwrap();
        assert_eq!(written, lockfile, "{file}");

        a.nub(&["add", "extra@1.0.0"]);
        assert_eq!(a.load("wrap"), "1.0.0", "{file}");
        assert_eq!(b.load("wrap"), "2.0.0", "{file}");
    }
}

/// Bun installs a repeated name under its `devDependencies` range too. In the
/// root an `optionalDependencies` declaration first replaces one of the others, so
/// a name in those two gets the optional range there and the dev range in a
/// member. `nub update` rewrites the range that counts.
#[test]
fn a_bun_dependency_repeated_in_another_section_installs_under_buns_range() {
    let package = |spec, source| Package {
        spec,
        source,
        ..Default::default()
    };
    let registry = Registry::start(&[
        package("child@1.0.0", "module.exports = 'child 1.0.0'"),
        package("child@2.0.0", "module.exports = 'child 2.0.0'"),
        package("child@3.0.0", "module.exports = 'child 3.0.0'"),
        package("maybe@1.0.0", "module.exports = 'maybe 1.0.0'"),
        package("maybe@2.0.0", "module.exports = 'maybe 2.0.0'"),
    ]);
    let project = registry.project();
    let member = Project {
        dir: project.dir.join("a"),
        home: project.home.clone(),
    };
    std::fs::create_dir_all(&member.dir).unwrap();
    let mut manifest = json!({
        "name": "a", "version": "1.0.0", "private": true,
        "dependencies": { "child": "2.0.0" },
        "devDependencies": { "child": "1.0.0", "maybe": "1.0.0" },
        "optionalDependencies": { "maybe": "2.0.0" },
    });
    member.write("package.json", &manifest.to_string());
    manifest["name"] = "root".into();
    manifest["workspaces"] = json!(["a"]);
    manifest["packageManager"] = "bun@1.5.0".into();
    project.write("package.json", &manifest.to_string());

    project.nub(&["install"]);
    project.nub(&["install", "--frozen-lockfile"]);
    for (at, maybe) in [(&project, "maybe 2.0.0"), (&member, "maybe 1.0.0")] {
        assert_eq!(at.load("child"), "child 1.0.0");
        assert_eq!(at.load("maybe"), maybe);
    }

    for at in [&project, &member] {
        at.nub(&["update", "--latest", "child"]);
        let updated = std::fs::read(at.dir.join("package.json")).unwrap();
        let updated: Value = serde_json::from_slice(&updated).unwrap();
        assert_eq!(updated["dependencies"]["child"], "2.0.0");
        assert_eq!(updated["devDependencies"]["child"], "3.0.0");
        assert_eq!(at.load("child"), "child 3.0.0");
    }
    project.nub(&["install", "--frozen-lockfile"]);
}

/// Bun 1.4 and later apply an override to the dependencies of one parent, or to
/// one range, and nest it in `bun.lock`. An older one applies it to nothing and
/// fails on a nested lockfile. Both record the catalogs and an override's reference
/// to one as `package.json` has them, and a command that changes nothing leaves the
/// file alone.
#[test]
fn a_bun_override_with_a_parent_or_a_range_applies_and_is_recorded_as_buns() {
    let child = |spec| Package {
        spec,
        source: "module.exports = require('./package.json').version",
        ..Default::default()
    };
    let parent = |spec| Package {
        spec,
        dependencies: &["child@1.0.0"],
        source: "module.exports = require('child')",
        ..Default::default()
    };
    let registry = Registry::start(&[
        child("child@1.0.0"),
        child("child@2.0.0"),
        child("child@3.0.0"),
        parent("one@1.0.0"),
        parent("two@1.0.0"),
    ]);
    let catalogs = r#"  "catalog": {
    "child": "3.0.0",
  },
  "catalogs": {
    "default": {
      "unused": "1.0.0",
    },
  },
"#;
    let nested = r#"  "overrides": {
    "child@1.0.0": {
      ".": "catalog:",
    },
    "one": {
      "child": "2.0.0",
    },
  },
"#;
    let flat = r#"  "overrides": {
    "child@1.0.0": "catalog:",
  },
"#;
    for (manager, recorded, loaded) in [
        ("bun@1.5.0", nested, ["2.0.0", "3.0.0", "2.0.0"]),
        ("bun@1.3.14", flat, ["1.0.0", "1.0.0", "1.0.0"]),
    ] {
        let project = registry.project();
        let mut dependencies = ranges(&["one@1.0.0", "two@1.0.0"]);
        // An override goes by the parent's own name.
        dependencies.insert("renamed".into(), "npm:one@1.0.0".into());
        let manifest = json!({
            "name": "app", "version": "1.0.0", "private": true, "packageManager": manager,
            "dependencies": dependencies,
            "workspaces": {
                "packages": [],
                "catalog": { "child": "3.0.0" },
                "catalogs": { "default": { "unused": "1.0.0" } },
            },
            "overrides": { "one": { "child": "2.0.0" }, "child@1.0.0": "catalog:" },
        });
        project.write("package.json", &manifest.to_string());
        let out = project.run(&["install"]);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "{manager}:\n{stderr}");
        let warned = stderr.contains(r#"`overrides["one"]["child"]` ignored"#);
        assert_eq!(warned, manager == "bun@1.3.14", "{manager}:\n{stderr}");

        let lock = std::fs::read_to_string(project.dir.join("bun.lock")).unwrap();
        let recorded = format!("{recorded}{catalogs}");
        assert!(lock.contains(&recorded), "{manager}:\n{lock}");
        std::fs::remove_dir_all(project.dir.join("node_modules")).unwrap();
        project.nub(&["install", "--frozen-lockfile"]);
        assert_eq!(
            ["one", "two", "renamed"].map(|name| project.load(name)),
            loaded
        );

        let marked = format!("{lock}\n");
        project.write("bun.lock", &marked);
        project.nub(&["update"]);
        let read = || std::fs::read_to_string(project.dir.join("bun.lock")).unwrap();
        assert_eq!(read(), marked, "{manager}");

        // As Nub wrote them before it knew Bun's groups.
        let older = r#"  "overrides": {
    "child@1.0.0": "catalog:",
    "one>child": "2.0.0",
  },
"#;
        let older = lock.replace(nested, older);
        let older = older.replace("\"lockfileVersion\": 3", "\"lockfileVersion\": 1");
        assert_eq!(older == lock, manager == "bun@1.3.14", "{lock}");
        project.write("bun.lock", &older);
        project.nub(&["install", "--no-frozen-lockfile"]);
        assert_eq!(read(), lock, "{manager}");
    }
}

/// An override with a parent goes by the parent's own name when a package is taken
/// from the lockfile too.
#[test]
fn an_override_added_or_removed_later_reaches_a_parent_under_an_alias() {
    let child = |spec| Package {
        spec,
        source: "module.exports = require('./package.json').version",
        ..Default::default()
    };
    let registry = Registry::start(&[
        child("child@1.0.0"),
        child("child@2.0.0"),
        Package {
            spec: "one@1.0.0",
            dependencies: &["child@1.0.0"],
            source: "module.exports = require('child')",
            ..Default::default()
        },
    ]);
    for (manager, field, added) in [
        (
            "bun@1.5.0",
            "overrides",
            json!({ "one": { "child": "2.0.0" } }),
        ),
        (
            "pnpm@10.34.9",
            "pnpm",
            json!({ "overrides": { "one>child": "2.0.0" } }),
        ),
    ] {
        let project = registry.project();
        for (overrides, installed) in [(json!({}), "1.0.0"), (added, "2.0.0"), (json!({}), "1.0.0")]
        {
            let manifest = json!({
                "name": "app", "version": "1.0.0", "private": true, "packageManager": manager,
                "dependencies": { "renamed": "npm:one@1.0.0" },
                field: overrides,
            });
            project.write("package.json", &manifest.to_string());
            project.nub(&["install", "--prefer-frozen-lockfile"]);
            assert_eq!(
                project.load("renamed"),
                installed,
                "{manager} with {manifest}"
            );
        }
    }
}

/// Bun installs the peers a project requires in production too, `devDependencies`
/// giving them a version or not. Other package managers go by the section alone.
#[test]
fn a_production_install_has_the_peers_a_bun_project_requires() {
    let package = |spec| Package {
        spec,
        source: "module.exports = require('./package.json').version",
        ..Default::default()
    };
    let registry = Registry::start(&[
        Package {
            dependencies: &["child@1.0.0"],
            source: "module.exports = require('child')",
            ..package("host@1.0.0")
        },
        package("host@2.0.0"),
        package("child@1.0.0"),
        package("maybe@1.0.0"),
        package("tool@1.0.0"),
    ]);
    for (manager, installed) in [("bun@1.5.0", true), ("pnpm@11.29.1", false)] {
        let project = registry.project();
        let member = Project {
            dir: project.dir.join("a"),
            home: project.home.clone(),
        };
        std::fs::create_dir_all(&member.dir).unwrap();
        let mut manifest = json!({
            "name": "a", "version": "1.0.0", "private": true,
            "devDependencies": ranges(&["host@1.0.0", "maybe@1.0.0", "tool@1.0.0"]),
            "peerDependencies": { "host": ">=1.0.0", "maybe": ">=1.0.0" },
            "peerDependenciesMeta": { "maybe": { "optional": true } },
        });
        member.write("package.json", &manifest.to_string());
        manifest["name"] = "root".into();
        manifest["workspaces"] = json!(["a"]);
        manifest["packageManager"] = manager.into();
        project.write("package.json", &manifest.to_string());
        if manager.starts_with("pnpm") {
            project.write("pnpm-workspace.yaml", "packages: [a]\n");
        }

        for args in [
            &["install", "--prod"][..],
            &["install", "--prod", "--frozen-lockfile"],
            &["prune", "--prod"],
        ] {
            for at in [&project, &member] {
                let _ = std::fs::remove_dir_all(at.dir.join("node_modules"));
            }
            if args[0] == "prune" {
                project.nub(&["install"]);
                assert_eq!(member.load("tool"), "1.0.0");
            }
            project.nub(args);
            for at in [&project, &member] {
                let has = |name| at.dir.join("node_modules").join(name).exists();
                let expected = [installed, false, false];
                assert_eq!(
                    ["host", "maybe", "tool"].map(has),
                    expected,
                    "{manager}, {args:?}"
                );
                assert_eq!(at.load("host") == "1.0.0", installed, "{manager}, {args:?}");
            }
        }
        for args in [
            &["list", "--prod"][..],
            &["licenses", "--prod"],
            &["outdated", "--prod", "host"],
        ] {
            for at in [&project, &member] {
                let out = at.run(args);
                let listed = String::from_utf8_lossy(&out.stdout);
                assert_eq!(
                    listed.contains("host"),
                    installed,
                    "{manager}, {args:?}:\n{listed}"
                );
            }
        }
    }
}

/// A peer that is a dev dependency as well has a version in `bun.lock` whatever the
/// project says of it, so a frozen install accepts a change, as Bun does. It installs what
/// `package.json` asks for, `nub prune` keeps the same, and the next plain install records
/// the change.
#[test]
fn a_frozen_install_goes_by_the_peers_in_the_package_json_of_a_bun_project() {
    let registry = Registry::start(&["host@1.0.0", "tool@1.0.0"].map(|spec| Package {
        spec,
        ..Default::default()
    }));
    let project = registry.project();
    let mut manifest = json!({
        "name": "root", "private": true, "workspaces": ["a"], "packageManager": "bun@1.5.0",
    });
    project.write("package.json", &manifest.to_string());
    std::fs::create_dir_all(project.dir.join("a")).unwrap();
    manifest = json!({
        "name": "a", "devDependencies": ranges(&["host@1.0.0", "tool@1.0.0"]),
        "peerDependencies": { "host": "1" },
    });
    project.write("a/package.json", &manifest.to_string());
    project.nub(&["install"]);

    let optional = json!({ "tool": { "optional": true } });
    for (peers, meta, required) in [
        (json!({ "host": ">=1" }), json!({}), [true, false]),
        (
            json!({ "host": ">=1", "tool": "1" }),
            optional,
            [true, false],
        ),
        (
            json!({ "host": ">=1", "tool": "1" }),
            json!({}),
            [true, true],
        ),
        (json!({ "tool": "1" }), json!({}), [false, true]),
        (json!({}), json!({}), [false, false]),
    ] {
        manifest["peerDependencies"] = peers.clone();
        manifest["peerDependenciesMeta"] = meta.clone();
        project.write("a/package.json", &manifest.to_string());
        let before = std::fs::read_to_string(project.dir.join("bun.lock")).unwrap();
        let installed =
            || ["host", "tool"].map(|name| project.dir.join("a/node_modules").join(name).exists());
        project.nub(&["install", "--prod", "--frozen-lockfile"]);
        assert_eq!(installed(), required, "{peers}");
        project.nub(&["install", "--frozen-lockfile"]);
        assert_eq!(installed(), [true, true], "{peers}");
        project.nub(&["prune", "--prod"]);
        assert_eq!(installed(), required, "{peers}, pruned");
        let lock = || std::fs::read_to_string(project.dir.join("bun.lock")).unwrap();
        assert_eq!(lock(), before, "{peers}");

        project.nub(&["install", "--prefer-frozen-lockfile"]);
        let lock = lock();
        for (name, range) in [("host", "\"host\": \">=1\""), ("tool", "\"tool\": \"1\"")] {
            let recorded = lock.contains(range);
            assert_eq!(recorded, peers.get(name).is_some(), "{peers}:\n{lock}");
        }
        assert_eq!(lock.contains("optionalPeers"), meta != json!({}), "{lock}");
    }
}

/// Bun 1.3 keeps a project's own optional peer in `bun.lock` once the dependency that
/// brought it is gone, whatever range the project has for it or none, and goes on
/// installing that version where it runs, for a member as for the root. So do an install,
/// `--prod` included, and an `add` that resolves the project again.
#[test]
fn a_bun_project_keeps_the_optional_peers_its_lockfile_has() {
    let package = |spec| Package {
        spec,
        ..Default::default()
    };
    let manager = |spec| Package {
        runs: true,
        ..package(spec)
    };
    let registry = Registry::start(&[
        Package {
            dependencies: &["peer@1.0.0"],
            optional: &["foreign@1.0.0"],
            ..package("bringer@1.0.0")
        },
        package("peer@1.0.0"),
        package("peer@2.0.0"),
        Package {
            os: &["aix"],
            ..package("foreign@1.0.0")
        },
        package("other@1.0.0"),
        manager("npm@11.21.3"),
        manager("pnpm@11.29.1"),
    ]);
    let ranges = [Some("^1.0.0"), Some("^2.0.0"), None];
    for (importer, range) in ["", "a/"]
        .iter()
        .flat_map(|it| ranges.map(|range| (it, range)))
    {
        let case = format!("{importer:?}, {range:?}");
        let project = registry.project();
        let member = project.dir.join(importer);
        std::fs::create_dir_all(&member).unwrap();
        if !importer.is_empty() {
            let root = r#"{ "name": "root", "workspaces": ["a"], "packageManager": "bun@1.3.14" }"#;
            project.write("package.json", root);
        }
        let mut manifest = json!({
            "name": "app", "packageManager": "bun@1.3.14",
            "dependencies": { "bringer": "1.0.0" },
            "peerDependenciesMeta": {
                "foreign": { "optional": true }, "peer": { "optional": true },
            },
        });
        if let Some(range) = range {
            manifest["peerDependencies"] = json!({ "foreign": "1", "peer": range });
        }
        let declared = format!("{importer}package.json");
        project.write(&declared, &manifest.to_string());
        project.nub(&["install"]);
        let lock = project.read("bun.lock");
        let without = lock.lines().filter(|line| !line.contains(r#""bringer":"#));
        let without = without.collect::<Vec<_>>().join("\n") + "\n";
        project.write("bun.lock", &without);
        manifest["dependencies"] = json!({});
        project.write(&declared, &manifest.to_string());

        let installed = || {
            let has = |name| member.join("node_modules").join(name).exists();
            ["peer", "foreign", "other"].map(has)
        };
        for args in [
            &["--frozen-lockfile"][..],
            &["--frozen-lockfile", "--prod"],
            &[],
        ] {
            let _ = std::fs::remove_dir_all(project.dir.join("node_modules"));
            let _ = std::fs::remove_dir_all(member.join("node_modules"));
            project.nub_outside_ci(&[&["install"], args].concat());
            assert_eq!(installed(), [true, false, false], "{case}, {args:?}");
            assert_eq!(project.read("bun.lock"), without, "{case}, {args:?}");
        }
        project.nub(&["-C", member.to_str().unwrap(), "add", "other"]);
        assert_eq!(installed(), [true, false, true], "{case}");
        let lock = project.read("bun.lock");
        let packages = |lock: &str| -> Vec<String> {
            let entry = |line: &&str| line.contains("@1.0.0\"") || line.contains("@2.0.0\"");
            let entries = lock.lines().filter(entry);
            entries
                .filter(|it| !it.contains("other@"))
                .map(str::to_string)
                .collect()
        };
        assert_eq!(packages(&lock).len(), 2, "{case}:\n{lock}");
        assert_eq!(packages(&lock), packages(&without), "{case}");
        assert!(lock.contains(r#"["other@1.0.0""#), "{case}:\n{lock}");

        // Of the others, only pnpm installs a project's optional peer, and one that has a
        // range, wherever it runs.
        let files = ["package.json", &declared].map(|file| (file, project.read(file)));
        let asks = range.is_some();
        for (to, installs) in [
            ("npm@11.21.3", false),
            ("pnpm@11.29.1", asks),
            ("nub", false),
        ] {
            for (file, text) in &files {
                project.write(file, text);
            }
            project.write("bun.lock", &lock);
            project.nub(&["pm", "use", to]);
            let _ = std::fs::remove_dir_all(project.dir.join("node_modules"));
            let _ = std::fs::remove_dir_all(member.join("node_modules"));
            project.nub(&["install", "--frozen-lockfile"]);
            assert_eq!(installed(), [installs, installs, true], "{case}, {to}");
            if installs {
                // pnpm's frozen install refuses a version outside the range.
                let fits = range.unwrap().replace('^', "");
                assert_eq!(version_at(&found_from(&member, "peer")), fits, "{case}");
            }
            for written in ["package-lock.json", "pnpm-lock.yaml", "pnpm-workspace.yaml"] {
                let _ = std::fs::remove_file(project.dir.join(written));
            }
        }
    }
}

/// Yarn installs none of a project's own peers, npm and Bun the required ones, and pnpm all
/// of them. A switch adds what the new one installs, or its frozen install would refuse the
/// lockfile.
#[test]
fn a_switch_adds_the_own_peers_that_the_new_package_manager_installs() {
    let package = |spec| Package {
        spec,
        ..Default::default()
    };
    let manager = |spec| Package {
        runs: true,
        ..package(spec)
    };
    let registry = Registry::start(&[
        package("host@1.0.0"),
        package("needed@1.0.0"),
        package("tested@1.0.0"),
        package("tested@2.0.0"),
        Package {
            peers: &["host@1.0.0"],
            ..package("extra@1.0.0")
        },
        manager("npm@11.21.3"),
        manager("pnpm@11.29.1"),
        manager("yarn@1.22.22"),
        manager("bun@1.5.0"),
    ]);
    let all = [true; 2];
    let required = [true, false];
    let targets = [
        ("pnpm@11.29.1", "pnpm-lock.yaml", all),
        ("npm@11.21.3", "package-lock.json", required),
        ("bun@1.5.0", "bun.lock", required),
        ("nub", "nub.lock", required),
        ("yarn@1.22.22", "yarn.lock", [false; 2]),
    ];
    for (from, importer) in [
        ("yarn@1.22.22", ""),
        ("npm@11.21.3", ""),
        ("npm@11.21.3", "packages/a"),
        ("bun@1.5.0", ""),
        ("bun@1.5.0", "packages/a"),
    ] {
        for (to, lockfile, installs) in targets.into_iter().filter(|it| it.0 != from) {
            let case = format!("{from} to {to}, {importer:?}");
            let own = json!({
                "dependencies": { "host": "1.0.0" },
                "devDependencies": { "tested": "1.0.0" },
                "peerDependencies": { "needed": "^1.0.0", "extra": "^1.0.0", "tested": "2" },
                "peerDependenciesMeta": {
                    "extra": { "optional": true }, "tested": { "optional": true },
                },
            });
            let project = if importer.is_empty() {
                registry.workspace(from, &own, &[])
            } else {
                registry.workspace(from, &json!({}), &[("a", own)])
            };
            if from.starts_with("yarn") {
                let locked = &["host@1.0.0", "tested@1.0.0"];
                let lock = registry.lockfile(LockfileKind::Yarn, locked, locked);
                project.write("yarn.lock", &lock);
            } else {
                project.nub(&["install"]);
            }
            project.nub(&["pm", "use", to]);
            let switched = project.read(lockfile);
            if to.starts_with("yarn") {
                assert!(!switched.contains("needed"), "{case}:\n{switched}");
            }

            for args in [&["install", "--frozen-lockfile"][..], &["install"]] {
                for dir in ["", importer] {
                    let modules = project.dir.join(dir).join("node_modules");
                    let _ = std::fs::remove_dir_all(modules);
                }
                project.nub(args);
                let from = project.dir.join(importer);
                let has = |name| {
                    let mut dirs = from.ancestors().take(3);
                    dirs.any(|dir| dir.join("node_modules").join(name).exists())
                };
                let installed = ["needed", "extra"].map(has);
                assert_eq!(installed, installs, "{case}, {args:?}:\n{switched}");
                let tested = version_at(&found_from(&from, "tested"));
                assert_eq!(tested, "1.0.0", "{case}: the project's devDependency");
                assert_eq!(project.read(lockfile), switched, "{case}, {args:?}");
            }
        }
    }

    // Without one that can't be resolved the lockfile is what it was.
    let own = json!({ "dependencies": { "host": "1.0.0" },
        "peerDependencies": { "absent": "1" },
        "peerDependenciesMeta": { "absent": { "optional": true } } });
    let project = registry.workspace("npm@11.21.3", &own, &[]);
    project.nub(&["install"]);
    let switched = project.run(&["pm", "use", "pnpm@11.29.1"]);
    let said = String::from_utf8_lossy(&switched.stderr);
    assert!(switched.status.success(), "{said}");
    let warned = said.contains("the lockfile lacks peerDependencies");
    assert!(warned, "{said}");
    assert!(project.read("pnpm-lock.yaml").contains("host@1.0.0"));
}

/// A kept peer can be a folder or an archive in the project. The registry's package of that
/// name is another one. A member's archive isn't written again: Bun 1.3 reads its path from
/// the member's folder and Bun 1.5 from the root.
#[test]
fn a_bun_project_keeps_an_optional_peer_from_a_folder_or_an_archive() {
    let package = |spec| Package {
        spec,
        ..Default::default()
    };
    let registry = Registry::start(&[package("peer@2.0.0"), package("other@1.0.0")]);
    for (importer, source, keeps) in [
        ("", "./peer.tgz", true),
        ("", "./peer", true),
        ("a/", "../peer", true),
        ("a/", "../peer.tgz", false),
    ] {
        let case = format!("{importer:?}, {source}");
        let project = registry.project();
        // Each project sees only what it has a row for.
        let npmrc = std::fs::read_to_string(project.dir.join(".npmrc")).unwrap();
        project.write(".npmrc", &format!("{npmrc}node-linker=isolated\n"));
        project.write(
            "peer/package.json",
            r#"{ "name": "peer", "version": "1.0.0" }"#,
        );
        let tar = scratch::command("tar")
            .args(["-czf", "peer.tgz", "peer"])
            .current_dir(&project.dir)
            .status();
        assert!(tar.expect("spawn tar").success());
        let root = r#"{ "name": "root", "workspaces": ["a"], "packageManager": "bun@1.3.14" }"#;
        project.write("package.json", root);
        let mut manifest = json!({
            "name": "app", "packageManager": "bun@1.3.14",
            "devDependencies": { "peer": format!("file:{source}") },
            "peerDependenciesMeta": { "peer": { "optional": true } },
        });
        let declared = format!("{importer}package.json");
        project.write(&declared, &manifest.to_string());
        project.nub(&["install"]);

        // What Bun writes once the dependency that brought the peer is gone.
        let lock = project.read("bun.lock");
        let without = lock
            .lines()
            .filter(|line| !line.contains(r#""peer": "file:"#));
        let without = without.collect::<Vec<_>>().join("\n") + "\n";
        project.write("bun.lock", &without);
        manifest["devDependencies"] = json!({});
        project.write(&declared, &manifest.to_string());
        let asking = project.dir.join(importer);
        let peer = asking.join("node_modules/peer");
        std::fs::remove_dir_all(project.dir.join("node_modules")).unwrap();
        let _ = std::fs::remove_dir_all(asking.join("node_modules"));
        project.nub(&["install", "--frozen-lockfile"]);
        assert_eq!(version_at(&peer), "1.0.0", "{case}");

        project.nub(&["-C", asking.to_str().unwrap(), "add", "other"]);
        let entry = |lock: &str| {
            let mut lines = lock.lines();
            lines
                .find(|it| it.contains(r#"["peer@"#))
                .map(str::to_string)
        };
        let kept = entry(&without).filter(|_| keeps);
        let lock = project.read("bun.lock");
        assert_eq!(entry(&lock), kept, "{case}:\n{lock}");
        assert_eq!(peer.exists(), keeps, "{case}");
    }
}

/// Bun leaves out what is made for another system although it is required, and what only
/// that needs. The lockfile keeps it for the systems it runs on, and `check` doesn't miss
/// it. Bun doesn't know where a folder runs, and installs it.
#[test]
fn a_bun_project_leaves_out_a_required_package_that_does_not_run_here() {
    let package = |spec| Package {
        spec,
        ..Default::default()
    };
    let registry = Registry::start(&[
        Package {
            os: &["aix"],
            dependencies: &["under@1.0.0"],
            runs: true,
            ..package("foreign@1.0.0")
        },
        package("under@1.0.0"),
        Package {
            dependencies: &["foreign@1.0.0", "plain@1.0.0"],
            ..package("holder@1.0.0")
        },
        package("plain@1.0.0"),
        package("other@1.0.0"),
    ]);
    let without_foreign = |project: &Project, case: &str| {
        let installed = ["holder", "plain", "other", "foreign", "under"]
            .map(|name| project.entry(&format!("{name}@1.0.0")).exists());
        assert_eq!(installed[..2], [true, true], "{case}");
        assert_eq!(installed[3..], [false, false], "{case}");
        for dir in ["node_modules/foreign", "a/node_modules/foreign"] {
            assert!(
                std::fs::symlink_metadata(project.dir.join(dir)).is_err(),
                "{case}"
            );
        }
        assert_eq!(project.commands(), Vec::<String>::new(), "{case}");
        project.nub(&["check"]);
        installed[2]
    };
    for section in ["dependencies", "devDependencies", "peerDependencies"] {
        let project = registry.project();
        for (file, name) in [("package.json", "app"), ("a/package.json", "a")] {
            let mut manifest = json!({
                "name": name, "version": "1.0.0", "dependencies": ranges(&["holder@1.0.0"]),
            });
            manifest[section]["foreign"] = "1.0.0".into();
            if name == "app" {
                manifest["dependencies"]["folder"] = "file:folder".into();
                manifest["packageManager"] = "bun@1.3.14".into();
                manifest["workspaces"] = json!(["a"]);
            }
            project.write(file, &manifest.to_string());
        }
        let folder = r#"{ "name": "folder", "version": "1.0.0", "os": ["aix"] }"#;
        project.write("folder/package.json", folder);
        project.nub(&["install"]);
        let lock = project.read("bun.lock");
        assert!(lock.contains(r#"["folder@file:folder", {}]"#), "{lock}");
        for spec in ["foreign@1.0.0", "under@1.0.0"] {
            assert!(lock.contains(&format!("[\"{spec}\"")), "{section}:\n{lock}");
        }
        without_foreign(&project, section);
        for args in [&["install", "--frozen-lockfile"][..], &["install"]] {
            for dir in ["node_modules", "a/node_modules"] {
                let _ = std::fs::remove_dir_all(project.dir.join(dir));
            }
            project.nub_outside_ci(args);
            assert_eq!(project.read("bun.lock"), lock, "{section}, {args:?}");
            without_foreign(&project, &format!("{section}, {args:?}"));
            assert!(
                project
                    .dir
                    .join("node_modules/folder/package.json")
                    .exists()
            );
        }
        project.nub(&["add", "-W", "other"]);
        assert!(
            without_foreign(&project, section),
            "{section}: `other` is added"
        );
        assert!(
            project.read("bun.lock").contains("[\"foreign@1.0.0\""),
            "{section}"
        );
    }
}

/// Yarn 2 and later leave out what is made for another system although it is required.
/// Their `pnpm` linker keeps it.
#[test]
fn a_yarn_project_leaves_out_a_required_package_as_its_linker_does() {
    let package = |spec, dependencies| Package {
        spec,
        dependencies,
        ..Default::default()
    };
    let registry = Registry::start(&[
        Package {
            os: &["aix"],
            ..package("foreign@1.0.0", &["under@1.0.0"])
        },
        package("holder@1.0.0", &["foreign@1.0.0", "plain@1.0.0"]),
        package("plain@1.0.0", &[]),
        package("under@1.0.0", &[]),
    ]);
    let direct = ["foreign@1.0.0", "holder@1.0.0"];
    let locked = [
        "foreign@1.0.0",
        "holder@1.0.0",
        "plain@1.0.0",
        "under@1.0.0",
    ];
    for (linker, kept) in [("node-modules", false), ("pnpm", true)] {
        let project = registry.project();
        let manifest = json!({
            "name": "app", "version": "1.0.0", "packageManager": "yarn@4.12.0",
            "dependencies": ranges(&direct),
        });
        project.write("package.json", &manifest.to_string());
        project.write(".yarnrc.yml", &format!("nodeLinker: {linker}\n"));
        let lock = registry.lockfile(LockfileKind::YarnBerry, &direct, &locked);
        project.write("yarn.lock", &lock);
        project.nub(&["install", "--frozen-lockfile"]);
        let installed = locked.map(|spec| project.entry(spec).exists());
        assert_eq!(installed, [kept, true, true, kept], "{linker}");
        let link = project.dir.join("node_modules/foreign");
        assert_eq!(std::fs::symlink_metadata(link).is_ok(), kept, "{linker}");
        project.nub(&["check"]);
    }
}

/// Yarn 1 records a dependency that `resolutions` sends to a local folder
/// under the dependency's own pattern, with no tarball. The install links the
/// folder instead of fetching version 0.0.0 from the registry.
#[test]
fn a_yarn_1_resolution_to_a_local_folder_installs_the_folder() {
    let registry = Registry::start(&[Package {
        spec: "parent@1.0.0",
        dependencies: &["plat@1.3.55"],
        source: "module.exports = require('plat')",
        ..Default::default()
    }]);
    let manifest = json!({
        "name": "app", "version": "1.0.0", "private": true,
        "dependencies": ranges(&["parent@1.0.0"]),
        "resolutions": { "plat": "link:./dummy" },
    });
    let project = registry.yarn_project(manifest, &["parent@1.0.0"]);
    let lock = std::fs::read_to_string(project.dir.join("yarn.lock")).unwrap();
    project.write(
        "yarn.lock",
        &format!(
            "{lock}\nplat@1.3.55:\n  version \"0.0.0\"\n  uid \"\"\n\n\"plat@link:./dummy\":\n  version \"0.0.0\"\n  uid \"\"\n"
        ),
    );
    std::fs::create_dir_all(project.dir.join("dummy")).unwrap();
    project.write("dummy/package.json", r#"{"name":"plat","version":"0.0.0"}"#);
    project.write("dummy/index.js", "module.exports = 'dummy'");
    project.nub(&["install", "--frozen-lockfile"]);
    assert_eq!(project.load("parent"), "dummy");
}

/// A Yarn 1 workspace may set only `nohoist` in its own `workspaces`. It is
/// still a member, and its siblings link to it.
#[test]
fn a_yarn_1_member_that_sets_only_nohoist_is_still_a_member() {
    let registry = Registry::start(&[Package {
        spec: "parent@1.0.0",
        source: "module.exports = 'parent'",
        ..Default::default()
    }]);
    let manifest = json!({
        "name": "root", "version": "1.0.0", "private": true,
        "workspaces": { "packages": ["a", "b"], "nohoist": ["**/parent"] },
        "dependencies": ranges(&["parent@1.0.0"]),
    });
    let project = registry.yarn_project(manifest, &["parent@1.0.0"]);
    for (dir, manifest) in [
        (
            "a",
            json!({ "name": "a", "version": "1.0.0", "dependencies": { "b": "1.0.0" } }),
        ),
        (
            "b",
            json!({ "name": "b", "version": "1.0.0", "private": true,
                "workspaces": { "nohoist": ["x", "x/**"] } }),
        ),
    ] {
        std::fs::create_dir_all(project.dir.join(dir)).unwrap();
        project.write(&format!("{dir}/package.json"), &manifest.to_string());
    }
    project.write("b/index.js", "module.exports = 'b'");
    project.nub(&["install", "--frozen-lockfile"]);
    let member = Project {
        dir: project.dir.join("a"),
        home: project.home.clone(),
    };
    assert_eq!(member.load("b"), "b");
}

/// pnpm's lockfile names a package's dependency like any of its peers when it is
/// both, and holds no declared range. npm and Yarn take a package's dependencies
/// from their lockfile, so the converted one follows each package's own manifest,
/// except where an override picked a version the range excludes.
#[test]
fn a_lockfile_converted_from_pnpm_lists_what_each_package_declares() {
    let registry = Registry::start(&[
        Package {
            spec: "tool@1.0.0",
            dependencies: &["engine@1.0.0", "leaf@1.0.0"],
            peers: &["engine@1.0.0", "host@1.0.0"],
            ..Package::default()
        },
        Package {
            spec: "engine@1.0.0",
            ..Package::default()
        },
        Package {
            spec: "host@1.0.0",
            ..Package::default()
        },
        Package {
            spec: "leaf@1.0.0",
            ..Package::default()
        },
        Package {
            spec: "leaf@2.0.0",
            ..Package::default()
        },
        Package {
            spec: "yarn@1.22.22",
            runs: true,
            ..Package::default()
        },
        Package {
            spec: "npm@11.21.3",
            runs: true,
            ..Package::default()
        },
    ]);
    for (target, lockfile) in [
        ("yarn@1.22.22", "yarn.lock"),
        ("npm@11.21.3", "package-lock.json"),
    ] {
        let project = registry.project();
        project.write(
            "package.json",
            &json!({
                "name": "app", "packageManager": "pnpm@11.29.1",
                "dependencies": { "host": "1.0.0", "tool": "1.0.0" },
            })
            .to_string(),
        );
        project.write("pnpm-workspace.yaml", "overrides:\n  leaf: 2.0.0\n");
        project.nub(&["install", "--lockfile-only"]);
        project.nub(&["pm", "use", target]);
        let converted = std::fs::read_to_string(project.dir.join(lockfile)).unwrap();
        let asks: BTreeMap<String, String> = match target {
            "npm@11.21.3" => {
                let lock: Value = serde_json::from_str(&converted).unwrap();
                let tool = &lock["packages"]["node_modules/tool"]["dependencies"];
                serde_json::from_value(tool.clone()).unwrap()
            }
            _ => {
                let (_, tool) = converted.split_once("\ntool@1.0.0:\n").unwrap();
                let (_, tool) = tool.split_once("  dependencies:\n").unwrap();
                tool.lines()
                    .map_while(|line| line.strip_prefix("    ")?.split_once(' '))
                    .map(|(name, range)| (name.into(), range.trim_matches('"').into()))
                    .collect()
            }
        };
        let expected = [("engine", "1.0.0"), ("leaf", "2.0.0")];
        let expected = expected.map(|(name, range)| (name.to_string(), range.to_string()));
        assert_eq!(asks, BTreeMap::from(expected), "{target}:\n{converted}");
    }
}

/// A workspace the new package manager can't install is refused before anything is
/// written, a project that has no lockfile yet included.
#[test]
fn a_switch_that_could_not_be_installed_changes_nothing() {
    let package = |spec| Package {
        spec,
        runs: true,
        ..Package::default()
    };
    let registry = Registry::start(&[package("npm@11.21.3"), package("yarn@1.22.22")]);
    for (target, list, private, range, told) in [
        (
            "npm@11.21.3",
            "'packages/*'",
            true,
            "workspace:*",
            "dependencies.b (workspace:*)",
        ),
        (
            "yarn@1.22.22",
            "'packages/*'",
            false,
            "1.0.0",
            "\"private\": true",
        ),
        (
            "yarn@1.22.22",
            "'packages/*', '!packages/c'",
            true,
            "1.0.0",
            "too: packages/c.",
        ),
    ] {
        let members = [
            ("a", json!({ "dependencies": { "b": range } })),
            ("b", json!({})),
            ("c", json!({})),
        ];
        let project = registry.workspace("pnpm@11.29.1", &json!({ "private": private }), &members);
        project.write("pnpm-workspace.yaml", &format!("packages: [{list}]\n"));
        let files = || {
            let mut names: Vec<_> = std::fs::read_dir(&project.dir)
                .unwrap()
                .map(|entry| entry.unwrap().file_name())
                .collect();
            names.sort();
            let written = ["package.json", "pnpm-workspace.yaml"].map(|name| project.read(name));
            (names, written)
        };
        let before = files();
        let said = project.nub_fails(&["pm", "use", target]);
        assert!(said.contains(told), "{target}: {said}");
        assert_eq!(files(), before, "{target}: {told}");
    }
}

/// With `sharedWorkspaceLockfile: false` pnpm keeps a lockfile per project, and the
/// root's lists the root alone. npm and Yarn have one for all of them, and find them
/// in `package.json`, where pnpm looks for none.
#[test]
fn a_switch_takes_the_lockfile_of_every_project_along() {
    let leaf = |spec, source| Package {
        spec,
        source,
        ..Package::default()
    };
    let manager = |spec| Package {
        spec,
        runs: true,
        ..Package::default()
    };
    let registry = Registry::start(&[
        leaf("leaf@1.0.0", "module.exports = 'root'"),
        leaf("leaf@2.0.0", "module.exports = 'a'"),
        leaf("leaf@3.0.0", "module.exports = 'b'"),
        manager("yarn@1.22.22"),
        manager("npm@11.21.3"),
    ]);
    for target in ["yarn@1.22.22", "npm@11.21.3"] {
        let root = registry.project();
        let project = |name: &str| Project {
            dir: root.dir.join(name),
            home: root.home.clone(),
        };
        let projects = [
            ("root", "leaf@1.0.0", project("")),
            ("a", "leaf@2.0.0", project("a")),
            ("b", "leaf@3.0.0", project("b")),
        ];
        for (name, spec, project) in &projects {
            std::fs::create_dir_all(&project.dir).unwrap();
            let mut manifest = json!({ "name": name, "dependencies": ranges(&[spec]) });
            if *name == "root" {
                manifest["packageManager"] = "pnpm@11.29.1".into();
                manifest["private"] = true.into();
            }
            project.write("package.json", &manifest.to_string());
            let lockfile = registry.lockfile(LockfileKind::Pnpm, &[spec], &[spec]);
            project.write("pnpm-lock.yaml", &lockfile);
        }
        root.write(
            "pnpm-workspace.yaml",
            "packages: [a, b]\nsharedWorkspaceLockfile: false\n",
        );
        // One that fails at `b`, when the root and `a` have their new lockfile, puts
        // those of both back.
        let files = || {
            projects.each_ref().map(|(_, _, project)| {
                let new = project.dir.join("nub.lock").is_file();
                let old = ["package.json", "pnpm-lock.yaml"].map(|file| project.read(file));
                (new, old)
            })
        };
        let before = files();
        project("b").write("nub.lock/in-the-way", "");
        let failed = root.nub_fails(&["pm", "use", "nub"]);
        assert!(failed.contains("renaming "), "{failed}");
        assert_eq!(files(), before);
        std::fs::remove_dir_all(root.dir.join("b/nub.lock")).unwrap();

        root.nub(&["pm", "use", target]);
        if target.starts_with("npm") {
            let lockfile = std::fs::read(root.dir.join("package-lock.json")).unwrap();
            let lockfile: serde_json::Value = serde_json::from_slice(&lockfile).unwrap();
            let listed = &lockfile["packages"][""]["workspaces"];
            assert_eq!(
                *listed,
                json!(["a", "b"]),
                "npm reads the projects here too"
            );
        }
        root.nub(&["install", "--frozen-lockfile"]);
        for (name, _, project) in &projects {
            assert_eq!(project.load("leaf"), *name, "{target}");
            assert!(!project.dir.join("pnpm-lock.yaml").exists(), "{target}");
        }
    }
}

/// A converted lockfile records the overrides the new package manager reads, and has
/// what that one writes for a direct dependency: pnpm the override's value, the others
/// the range in `package.json`.
#[test]
fn a_switch_records_the_overrides_the_new_package_manager_reads() {
    let leaf = |spec| Package {
        spec,
        source: "module.exports = require('./package.json').version",
        ..Package::default()
    };
    let manager = |spec| Package {
        spec,
        runs: true,
        ..Package::default()
    };
    let registry = Registry::start(&[
        Package {
            spec: "parent@1.0.0",
            dependencies: &["leaf@1.0.0"],
            source: "module.exports = require('leaf')",
            ..Package::default()
        },
        leaf("leaf@1.0.0"),
        leaf("leaf@2.0.0"),
        leaf("leaf@3.0.0"),
        manager("npm@11.21.3"),
        manager("pnpm@10.34.4"),
        manager("pnpm@11.29.1"),
        manager("yarn@1.22.22"),
        manager("bun@1.5.0"),
    ]);
    let flat = json!({ "leaf": "2.0.0" });
    let switch = |from: &str, manifest: Value, yaml: Value, to: &str, lockfile: &str| {
        let root = registry.project();
        let member = Project {
            dir: root.dir.join("a"),
            home: root.home.clone(),
        };
        let mut manifest = manifest;
        manifest["private"] = true.into();
        if from != "nub" {
            manifest["packageManager"] = from.into();
        }
        manifest["dependencies"] = json!({ "parent": "1.0.0" });
        if yaml.is_null() {
            manifest["workspaces"] = json!(["a"]);
        } else {
            root.write("pnpm-workspace.yaml", &yaml.to_string());
        }
        root.write("package.json", &manifest.to_string());
        std::fs::create_dir_all(&member.dir).unwrap();
        member.write(
            "package.json",
            r#"{"name": "a", "version": "1.0.0", "dependencies": {"leaf": ">=1.0.0"}}"#,
        );
        root.nub(&["install", "--lockfile-only"]);
        let said = root.run(&["pm", "use", to]);
        let said = [said.stdout, said.stderr].concat();
        let said = String::from_utf8(said).unwrap();
        let written = std::fs::read_to_string(root.dir.join(lockfile)).expect(&said);
        (root, member, said, written)
    };

    let yaml = json!({ "packages": ["a"], "overrides": flat });
    let nested = json!({ "parent": { "leaf": "2.0.0" } });
    for (from, manifest, yaml, to, lockfile, records, member_has) in [
        (
            "npm@11.21.3",
            json!({ "overrides": flat }),
            Value::Null,
            "bun@1.5.0",
            "bun.lock",
            &["\"overrides\": {\n    \"leaf\": \"2.0.0\""][..],
            "2.0.0",
        ),
        (
            "bun@1.5.0",
            json!({ "overrides": flat }),
            Value::Null,
            "pnpm@10.34.4",
            "pnpm-lock.yaml",
            &["\noverrides:\n  leaf: 2.0.0\n", "specifier: 2.0.0\n"][..],
            "2.0.0",
        ),
        (
            "npm@11.21.3",
            json!({ "overrides": nested }),
            Value::Null,
            "pnpm@10.34.4",
            "pnpm-lock.yaml",
            &["\noverrides:\n  parent>leaf: 2.0.0\n"][..],
            "3.0.0",
        ),
        (
            "bun@1.5.0",
            json!({ "resolutions": flat }),
            Value::Null,
            "yarn@1.22.22",
            "yarn.lock",
            &["leaf@1.0.0, leaf@2.0.0"][..],
            "2.0.0",
        ),
        (
            "pnpm@10.34.4",
            json!({}),
            yaml.clone(),
            "bun@1.5.0",
            "bun.lock",
            &[][..],
            "2.0.0",
        ),
        (
            "pnpm@10.34.4",
            json!({}),
            yaml.clone(),
            "npm@11.21.3",
            "package-lock.json",
            &[][..],
            "2.0.0",
        ),
        (
            "nub",
            json!({ "resolutions": flat }),
            Value::Null,
            "pnpm@11.29.1",
            "pnpm-lock.yaml",
            &["specifier: '>=1.0.0'\n"][..],
            "2.0.0",
        ),
        (
            "nub",
            json!({ "overrides": nested }),
            Value::Null,
            "pnpm@11.29.1",
            "pnpm-lock.yaml",
            &["\noverrides:\n  parent>leaf: 2.0.0\n"][..],
            "3.0.0",
        ),
        // The same overrides, but `nub.lock` spells an alias in its own way.
        (
            "nub",
            json!({ "overrides": flat, "devDependencies": { "renamed": "npm:leaf@2.0.0" } }),
            Value::Null,
            "pnpm@11.29.1",
            "pnpm-lock.yaml",
            &[
                "\noverrides:\n  leaf: 2.0.0\n",
                "        version: leaf@2.0.0\n",
            ][..],
            "2.0.0",
        ),
    ] {
        let (root, member, said, written) = switch(from, manifest, yaml, to, lockfile);
        let row = format!("{from} to {to}:\n{said}\n{written}");
        for text in records {
            assert!(written.contains(text), "{row}");
        }
        let has_overrides = records.iter().any(|text| text.contains("overrides"));
        assert_eq!(written.contains("overrides"), has_overrides, "{row}");
        root.nub(&["install", "--frozen-lockfile"]);
        assert_eq!(root.load("parent"), "2.0.0", "{row}");
        assert_eq!(member.load("leaf"), member_has, "{row}");
    }

    // pnpm doesn't read these fields, so what the others override isn't locked yet.
    for (from, field, to, lockfile) in [
        ("pnpm@10.34.4", "overrides", "bun@1.5.0", "bun.lock"),
        ("pnpm@11.29.1", "resolutions", "nub", "nub.lock"),
    ] {
        let unread = json!({ field: { "leaf": "3.0.0" } });
        let yaml = json!({ "packages": ["a"] });
        let (root, _, said, written) = switch(from, unread, yaml, to, lockfile);
        assert!(!written.contains("overrides"), "{written}");
        assert!(
            said.contains("other versions than these overrides ask for: leaf"),
            "{from} to {to}:\n{said}"
        );
        root.nub_fails(&["install", "--frozen-lockfile"]);
        root.nub(&["install", "--no-frozen-lockfile"]);
        assert_eq!(root.load("parent"), "3.0.0", "{from} to {to}");
    }
}

/// A setting that no pnpm has counts in the `.npmrc` of a pnpm 11 project, whose list of
/// what counts there is for pnpm's own settings. `default-trust=false` turns off the floor
/// that builds `esbuild` without an approval.
#[test]
fn a_setting_no_pnpm_has_counts_in_a_pnpm_11_npmrc() {
    let registry = Registry::start(&[Package {
        spec: "esbuild@1.0.0",
        builds: true,
        ..Package::default()
    }]);
    for (line, builds) in [("", true), ("default-trust=false\n", false)] {
        let project = registry.project();
        let manifest = json!({ "name": "app", "version": "1.0.0", "packageManager": "pnpm@11.29.1",
            "dependencies": { "esbuild": "1.0.0" } });
        project.write("package.json", &manifest.to_string());
        project.write("pnpm-workspace.yaml", "minimumReleaseAge: 1440\n");
        let npmrc = project.read(".npmrc");
        project.write(".npmrc", &format!("{npmrc}{line}"));
        let out = project.run(&["install"]);
        let built = project.dir.join("node_modules/esbuild/built").exists();
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(built, builds, "{line:?}: {stderr}");
    }
}

/// A setting in `pnpm-workspace.yaml` counts where the project's pnpm takes it from there.
/// The others are named, unless the file that pnpm takes them from has them. Turning a
/// build down counts under every pnpm.
#[test]
fn a_setting_in_the_workspace_file_counts_where_the_projects_pnpm_takes_it() {
    let package = |spec| Package {
        spec,
        source: "module.exports = require('./package.json').version",
        ..Package::default()
    };
    let registry = Registry::start(&[
        package("dep@1.0.0"),
        package("dep@2.0.0"),
        Package {
            spec: "esbuild@1.0.0",
            builds: true,
            ..Package::default()
        },
    ]);
    let overrides = "nub: `pnpm-workspace.yaml#overrides` ignored — this project uses pnpm 9.15.9, which doesn't apply it. move it to `pnpm.overrides` in `package.json`, or pin pnpm 10.5.1 or later.";
    let peers = "nub: `pnpm-workspace.yaml#autoInstallPeers` ignored — this project uses pnpm 9.15.9, which doesn't apply it. move it to `auto-install-peers` in `.npmrc`, or pin pnpm 10.6.0 or later.";
    let install = |version: &str, pnpm: Value, npmrc: &str| {
        let project = registry.project();
        let manifest = json!({ "name": "app", "version": "1.0.0", "pnpm": pnpm,
            "devEngines": { "packageManager": { "name": "pnpm", "version": version } },
            "dependencies": { "dep": "1.0.0", "esbuild": "1.0.0" } });
        project.write("package.json", &manifest.to_string());
        let yaml = "packages: [.]\noverrides: { dep: 2.0.0 }\nautoInstallPeers: false\n\
            neverBuiltDependencies: [esbuild]\n";
        project.write("pnpm-workspace.yaml", yaml);
        let registry = project.read(".npmrc");
        project.write(".npmrc", &format!("{registry}{npmrc}"));
        let out = project.run(&["install"]);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "{version}: {stderr}");
        let named = stderr
            .lines()
            .filter(|it| it.contains("pnpm-workspace.yaml#"));
        let mut named = named.map(str::to_string).collect::<Vec<_>>();
        named.sort();
        assert!(!project.dir.join("node_modules/esbuild/built").exists());
        project.nub(&["ci"]);
        (project.load("dep"), project.read("pnpm-lock.yaml"), named)
    };

    let (dep, lockfile, named) = install("9.15.9", json!({}), "");
    assert_eq!(
        (dep.as_str(), named),
        ("1.0.0", vec![peers.into(), overrides.into()])
    );
    assert!(lockfile.contains("autoInstallPeers: true"), "{lockfile}");
    assert!(!lockfile.contains("overrides:"), "{lockfile}");

    let given = json!({ "overrides": { "dep": "2.0.0" } });
    let (dep, _, named) = install("9.15.9", given, "auto-install-peers=false\n");
    assert_eq!((dep.as_str(), named), ("2.0.0", vec![]));

    let (dep, lockfile, named) = install("10.5.2", json!({}), "");
    assert_eq!((dep.as_str(), named.len()), ("2.0.0", 1), "{named:?}");
    assert!(lockfile.contains("autoInstallPeers: true"), "{lockfile}");

    for version in ["10.6.0", ">=9"] {
        let (dep, lockfile, named) = install(version, json!({}), "");
        assert_eq!((dep.as_str(), named), ("2.0.0", vec![]), "{version}");
        assert!(
            lockfile.contains("autoInstallPeers: false"),
            "{version}: {lockfile}"
        );
    }

    let given = json!({ "overrides": { "dep": "1.0.0" } });
    for (version, wins) in [("10.6.0", "1.0.0"), ("11.0.0", "2.0.0")] {
        let (dep, _, named) = install(version, given.clone(), "");
        assert_eq!((dep.as_str(), named), (wins, vec![]), "{version}");
    }
}

/// An approval takes the package name as written, as pnpm, npm 12 and Bun do, and npm 12
/// reads `name@*` in `allowScripts` as the name. A denial keeps its `*`, over allowing
/// every build.
#[test]
fn an_approval_takes_the_name_as_written() {
    let registry = Registry::start(&[Package {
        spec: "buildy@1.0.0",
        builds: true,
        ..Package::default()
    }]);
    let project = |scripts: Value, allow_all: bool| {
        let project = registry.project();
        let manifest = json!({ "name": "app", "version": "1.0.0", "packageManager": "npm@12.2.1",
            "dependencies": { "buildy": "1.0.0" }, "allowScripts": scripts });
        project.write("package.json", &manifest.to_string());
        if allow_all {
            let npmrc = project.read(".npmrc");
            project.write(
                ".npmrc",
                &format!("{npmrc}dangerouslyAllowAllBuilds=true\n"),
            );
        }
        project
    };
    let built = |project: &Project| project.dir.join("node_modules/buildy/built").exists();

    let pattern = project(json!({ "build*": true }), false);
    let stderr = pattern.nub_fails(&["install"]);
    assert!(stderr.contains("`build*` approves no build"), "{stderr}");
    assert!(!built(&pattern));

    let any_version = project(json!({ "buildy@*": true }), false);
    any_version.nub(&["install"]);
    assert!(built(&any_version));

    for (denial, runs) in [("build*", false), ("other*", true)] {
        let project = project(json!({ denial: false }), true);
        project.nub(&["install"]);
        assert_eq!(built(&project), runs, "{denial}");
    }
}

/// `ignoredOptionalDependencies` is a list of patterns to pnpm: ignores alone take every
/// other name, and a mixed list takes some out of others.
#[test]
fn ignored_optional_dependencies_are_patterns() {
    let package = |spec| Package {
        spec,
        ..Package::default()
    };
    let registry = Registry::start(&[
        Package {
            spec: "parent@1.0.0",
            optional: &["opt-a@1.0.0", "keep@1.0.0"],
            ..Package::default()
        },
        package("opt-a@1.0.0"),
        package("keep@1.0.0"),
    ]);
    for list in ["['opt-*']", "['!keep']", "['*', '!keep']"] {
        let project = registry.project();
        let manifest = json!({ "name": "app", "packageManager": "pnpm@11.29.1",
            "dependencies": { "parent": "1.0.0" } });
        project.write("package.json", &manifest.to_string());
        let yaml = format!("ignoredOptionalDependencies: {list}\n");
        project.write("pnpm-workspace.yaml", &yaml);
        project.nub(&["install", "--lockfile-only"]);
        let lockfile = project.read("pnpm-lock.yaml");
        assert!(!lockfile.contains("opt-a@1.0.0"), "{list}:\n{lockfile}");
        assert!(lockfile.contains("keep@1.0.0"), "{list}:\n{lockfile}");
    }
}

/// pnpm 11 began to read `?` in a name pattern as one character, where pnpm 10 takes it
/// as itself.
#[test]
fn a_question_mark_in_a_hoist_pattern_follows_the_pnpm_release() {
    let registry = Registry::start(&[
        Package {
            spec: "parent@1.0.0",
            dependencies: &["ms@1.0.0"],
            ..Package::default()
        },
        Package {
            spec: "ms@1.0.0",
            ..Package::default()
        },
    ]);
    for (pnpm, hoisted) in [("10.34.4", false), ("11.29.1", true)] {
        let project = registry.project();
        let npmrc = format!("{}public-hoist-pattern[]=m?\n", project.read(".npmrc"));
        project.write(".npmrc", &npmrc);
        let manifest = json!({ "name": "app", "packageManager": format!("pnpm@{pnpm}"),
            "dependencies": { "parent": "1.0.0" } });
        project.write("package.json", &manifest.to_string());
        project.nub(&["install"]);
        assert_eq!(
            project.dir.join("node_modules/ms").exists(),
            hoisted,
            "{pnpm}"
        );
    }
}

/// On a branch that `mergeGitBranchLockfilesBranchPattern` names, as pnpm reads the list,
/// an install merges the branch lockfiles of the lockfile it reads, and leaves another
/// tool's.
#[test]
fn an_install_merges_the_branch_lockfiles_of_pnpms_lockfile() {
    let registry = Registry::start(&[Package {
        spec: "leaf@1.0.0",
        ..Package::default()
    }]);
    let project = registry.project();
    let gitconfig = registry.root.join("gitconfig");
    let identity = "[user]\n\tname = t\n\temail = t@example.com\n[commit]\n\tgpgsign = false\n";
    std::fs::write(&gitconfig, identity).unwrap();
    git(&project.dir, &gitconfig, "init -q -b main --template=");
    git(&project.dir, &gitconfig, "commit -q --allow-empty -m init");
    let manifest = json!({ "name": "app", "version": "1.0.0", "packageManager": "pnpm@11.29.1",
        "dependencies": { "leaf": "1.0.0" } });
    project.write("package.json", &manifest.to_string());
    // Ignores alone: every other branch, `main` among them.
    let pattern = "mergeGitBranchLockfilesBranchPattern: ['!feature/*']\n";
    project.write("pnpm-workspace.yaml", pattern);
    project.nub(&["install"]);
    let lockfile = project.read("pnpm-lock.yaml");
    for name in ["pnpm-lock.feature.yaml", "nub.feature.lock"] {
        project.write(name, &lockfile);
    }
    // `node_modules` is current, and the branch lockfile still makes it out of date.
    project.nub(&["install"]);
    assert!(!project.dir.join("pnpm-lock.feature.yaml").exists());
    assert!(project.dir.join("nub.feature.lock").exists());
}

/// `mergeGitBranchLockfiles` decides over the pattern, as pnpm's
/// `shouldMergeGitBranchLockfiles` reads them.
#[test]
fn merge_git_branch_lockfiles_decides_over_the_pattern() {
    let registry = Registry::start(&[Package {
        spec: "leaf@1.0.0",
        ..Package::default()
    }]);
    let gitconfig = registry.root.join("gitconfig");
    let identity = "[user]\n\tname = t\n\temail = t@example.com\n[commit]\n\tgpgsign = false\n";
    std::fs::write(&gitconfig, identity).unwrap();
    for (settings, merged) in [
        ("mergeGitBranchLockfiles: true\n", true),
        (
            "mergeGitBranchLockfiles: false\nmergeGitBranchLockfilesBranchPattern: ['main']\n",
            false,
        ),
    ] {
        let project = registry.project();
        git(&project.dir, &gitconfig, "init -q -b main --template=");
        git(&project.dir, &gitconfig, "commit -q --allow-empty -m init");
        let manifest = json!({ "name": "app", "packageManager": "pnpm@11.29.1",
            "dependencies": { "leaf": "1.0.0" } });
        project.write("package.json", &manifest.to_string());
        project.write("pnpm-workspace.yaml", settings);
        project.nub(&["install"]);
        let lockfile = project.read("pnpm-lock.yaml");
        project.write("pnpm-lock.feature.yaml", &lockfile);
        project.nub(&["install"]);
        let left = project.dir.join("pnpm-lock.feature.yaml").exists();
        assert_eq!(left, !merged, "{settings}");
    }
}

/// A merge writes back what a branch lockfile records, so a package of a named registry
/// still comes from it: by its key from pnpm 11.20 on, and by its address before.
#[test]
fn a_merge_keeps_a_package_of_a_named_registry() {
    let package = |spec, source| Package {
        spec,
        source,
        ..Package::default()
    };
    let public = Registry::start(&[package("tool@1.0.0", "module.exports = 'public';")]);
    let own = Registry::start(&[package("tool@1.0.0", "module.exports = 'own';")]);
    let gitconfig = public.root.join("gitconfig");
    let identity = "[user]\n\tname = t\n\temail = t@example.com\n[commit]\n\tgpgsign = false\n";
    std::fs::write(&gitconfig, identity).unwrap();
    for manager in ["pnpm@11.15.0", "pnpm@11.29.1"] {
        let project = public.project();
        git(&project.dir, &gitconfig, "init -q -b main --template=");
        git(&project.dir, &gitconfig, "commit -q --allow-empty -m init");
        let manifest = json!({ "name": "app", "packageManager": manager,
            "dependencies": { "tool": "work:^1.0.0" } });
        project.write("package.json", &manifest.to_string());
        let yaml = format!(
            "namedRegistries:\n  work: {}\nmergeGitBranchLockfilesBranchPattern: ['main']\n",
            own.url
        );
        project.write("pnpm-workspace.yaml", &yaml);
        project.nub(&["install", "--lockfile-only"]);
        let lockfile = project.read("pnpm-lock.yaml");
        project.write("pnpm-lock.feature.yaml", &lockfile);
        project.nub(&["install", "--frozen-lockfile"]);
        assert!(
            !project.dir.join("pnpm-lock.feature.yaml").exists(),
            "{manager}"
        );
        assert_eq!(project.read("pnpm-lock.yaml"), lockfile, "{manager}");
        assert_eq!(project.load("./node_modules/tool"), "own", "{manager}");
    }
}

/// pnpm 11 reads its settings from `pnpm-workspace.yaml` alone, so the switch takes those
/// that Nub keeps in `.npmrc` there.
#[test]
fn a_switch_to_pnpm_11_keeps_a_lockfile_for_each_project() {
    let registry = Registry::start(&[
        Package {
            spec: "leaf@1.0.0",
            ..Package::default()
        },
        Package {
            spec: "pnpm@11.29.1",
            runs: true,
            ..Package::default()
        },
    ]);
    let root = registry.project();
    let npmrc = root.read(".npmrc");
    root.write(
        ".npmrc",
        &format!("{npmrc}shared-workspace-lockfile=false\n"),
    );
    root.write(
        "package.json",
        r#"{"private": true, "workspaces": ["packages/*"]}"#,
    );
    let member = root.member("a");
    member.write(
        "package.json",
        r#"{"name": "a", "version": "1.0.0", "dependencies": {"leaf": "1.0.0"}}"#,
    );
    root.nub(&["pm", "use", "nub"]);
    root.nub(&["install"]);
    root.nub(&["pm", "use", "pnpm@11.29.1"]);
    let yaml = root.read("pnpm-workspace.yaml");
    assert!(yaml.contains("sharedWorkspaceLockfile: false"), "{yaml}");
    let npmrc = root.read(".npmrc");
    assert!(!npmrc.contains("shared-workspace-lockfile"), "{npmrc}");
    assert!(npmrc.starts_with("registry="), "{npmrc}");
    root.nub(&["install", "--frozen-lockfile"]);
    assert_eq!(member.installed("leaf"), "1.0.0");
    assert!(member.dir.join("pnpm-lock.yaml").exists());
}

/// With a lockfile per project each has the root's overrides, spelled as the new package
/// manager does.
#[test]
fn a_switch_records_the_overrides_in_the_lockfile_of_every_project() {
    let leaf = |spec| Package {
        spec,
        source: "module.exports = require('./package.json').version",
        ..Package::default()
    };
    let registry = Registry::start(&[
        Package {
            spec: "parent@1.0.0",
            dependencies: &["leaf@1.0.0"],
            source: "module.exports = require('leaf')",
            ..Package::default()
        },
        leaf("leaf@1.0.0"),
        leaf("leaf@2.0.0"),
        Package {
            spec: "pnpm@10.34.4",
            runs: true,
            ..Package::default()
        },
    ]);
    let root = registry.project();
    let npmrc = root.read(".npmrc");
    root.write(
        ".npmrc",
        &format!("{npmrc}shared-workspace-lockfile=false\n"),
    );
    root.write(
        "package.json",
        r#"{
          "private": true,
          "workspaces": ["packages/*"],
          "overrides": { "parent": { "leaf": "2.0.0" } }
        }"#,
    );
    let member = root.member("a");
    member.write(
        "package.json",
        r#"{"name": "a", "version": "1.0.0", "dependencies": {"parent": "1.0.0", "leaf": "1.0.0"}}"#,
    );
    root.nub(&["install", "--lockfile-only"]);
    root.nub(&["pm", "use", "pnpm@10.34.4"]);
    let written = member.read("pnpm-lock.yaml");
    let recorded = "\noverrides:\n  parent>leaf: 2.0.0\n";
    assert!(written.contains(recorded), "{written}");
    root.nub(&["install", "--frozen-lockfile"]);
    assert_eq!(member.load("parent"), "2.0.0");
    assert_eq!(member.load("leaf"), "1.0.0");
}

/// npm gives a package what is in the folder, an alias of another package included. A nested
/// override that reaches the alias on a second path doesn't turn it into the package it is
/// named after, whether that has the version or not.
#[test]
fn an_alias_stays_its_package_where_a_nested_override_reaches_it() {
    let exports = |spec, dependencies, source| Package {
        spec,
        dependencies,
        source,
        ..Package::default()
    };
    let registry = Registry::start(&[
        exports("core@1.0.0", &[], "module.exports = 'core 1.0.0';"),
        exports("core@1.1.0", &[], "module.exports = 'core 1.1.0';"),
        exports(
            "fork@1.0.0",
            &["low@1.0.0"],
            "module.exports = 'fork 1.0.0';",
        ),
        exports(
            "fork@1.2.0",
            &["low@1.0.0"],
            "module.exports = 'fork 1.2.0';",
        ),
        exports("low@1.0.0", &[], ""),
        exports(
            "user@1.0.0",
            &["core@^1.0.0"],
            "module.exports = require('core');",
        ),
        exports(
            "wrap@1.0.0",
            &["user@1.0.0"],
            "module.exports = require('user');",
        ),
        exports(
            "alias@1.0.0",
            &["core@npm:fork@^1.0.0"],
            "module.exports = require('core');",
        ),
        exports(
            "deep@1.0.0",
            &["alias@1.0.0"],
            "module.exports = require('alias');",
        ),
    ]);
    for (core, other, expected) in [
        ("npm:fork@1.2.0", "wrap", "fork 1.2.0"),
        ("npm:fork@1.0.0", "wrap", "fork 1.0.0"),
        ("1.1.0", "deep", "core 1.1.0"),
    ] {
        let project = registry.project();
        let mut manifest = json!({
            "name": "app", "version": "1.0.0", "packageManager": "npm@12.2.0",
            "dependencies": { "core": core, other: "1.0.0" },
        });
        manifest["overrides"][other] = json!({ "low": "1.0.0" });
        project.write("package.json", &manifest.to_string());
        for command in ["install", "ci"] {
            project.nub(&[command]);
            for name in ["core", other] {
                assert_eq!(project.load(name), expected, "{core}: {name}, {command}");
            }
        }
    }
}

/// Yarn 4's lockfile names no resolution, and has `npm:` before every range. A switch
/// that fails leaves the project on Yarn, with the catalogs that reading it takes.
#[test]
fn a_switch_from_yarn_4_records_its_resolutions_and_ranges() {
    let leaf = |spec| Package {
        spec,
        source: "module.exports = require('./package.json').version",
        ..Package::default()
    };
    let manager = |spec| Package {
        spec,
        runs: true,
        ..Package::default()
    };
    let registry = Registry::start(&[
        Package {
            spec: "parent@1.0.0",
            dependencies: &["leaf@^1.0.0"],
            source: "module.exports = require('leaf')",
            ..Package::default()
        },
        leaf("leaf@1.0.0"),
        leaf("leaf@2.0.0"),
        manager("bun@1.5.0"),
        manager("pnpm@10.34.4"),
    ]);
    let manifest = json!({
        "name": "app", "version": "1.0.0", "private": true, "packageManager": "yarn@4.10.0",
        "dependencies": { "parent": "catalog:", "leaf": "^1.0.0" },
        "resolutions": { "leaf": "2.0.0" },
    });
    let yarnrc = "nodeLinker: node-modules\ncatalog:\n  parent: 1.0.0\n";
    let yaml = [
        "\noverrides:\n  leaf: 2.0.0\n",
        "        specifier: 2.0.0\n",
    ];
    let locked = ["parent@1.0.0", "leaf@2.0.0"];
    for (to, lockfile, records) in [
        (
            "bun@1.5.0",
            "bun.lock",
            &[
                "\"overrides\": {\n    \"leaf\": \"2.0.0\"",
                "\"dependencies\": { \"leaf\": \"^1.0.0\" }",
            ][..],
        ),
        ("pnpm@10.34.4", "pnpm-lock.yaml", &yaml[..]),
        ("nub", "nub.lock", &yaml[..]),
    ] {
        let project = registry.project();
        let read = |file: &str| std::fs::read_to_string(project.dir.join(file)).unwrap();
        project.write("package.json", &manifest.to_string());
        project.write(".yarnrc.yml", yarnrc);
        let lock = |specs| registry.lockfile(LockfileKind::YarnBerry, &locked, specs);
        project.write("yarn.lock", &lock(&locked[..1]));
        let refused = project.nub_fails(&["pm", "use", to]);
        assert!(refused.contains("yarn.lock is broken"), "{to}: {refused}");
        assert_eq!(read(".yarnrc.yml"), yarnrc, "{to}");
        assert_eq!(read("package.json"), manifest.to_string(), "{to}");

        project.write("yarn.lock", &lock(&locked));
        project.nub(&["pm", "use", to]);
        assert!(!read(".yarnrc.yml").contains("catalog"), "{to}");
        let written = read(lockfile);
        for text in records {
            assert!(written.contains(text), "{to}: no {text} in:\n{written}");
        }
        project.nub(&["install", "--frozen-lockfile"]);
        assert_eq!(["parent", "leaf"].map(|it| project.load(it)), ["2.0.0"; 2]);
    }
}

/// Yarn 2 and later put `npm:` before a range, and `yarn set resolution` writes it into
/// `package.json`. Bun and pnpm read that by now. pnpm 10 takes what follows for the name
/// of a package, so a switch to pnpm leaves the `npm:` out.
#[test]
fn a_range_behind_npm_is_one_of_the_dependency_itself() {
    let leaf = |spec| Package {
        spec,
        source: "module.exports = require('./package.json').version",
        ..Package::default()
    };
    let manager = |spec| Package {
        spec,
        runs: true,
        ..Package::default()
    };
    let registry = Registry::start(&[
        Package {
            spec: "parent@1.0.0",
            dependencies: &["leaf@^1.0.0"],
            source: "module.exports = require('leaf')",
            ..Package::default()
        },
        leaf("leaf@1.0.0"),
        leaf("leaf@2.0.0"),
        leaf("other@1.0.0"),
        leaf("other@1.1.0"),
        manager("bun@1.5.0"),
        manager("pnpm@10.34.4"),
    ]);
    let manifest_of = |project: &Project| -> Value {
        let text = std::fs::read_to_string(project.dir.join("package.json")).unwrap();
        serde_json::from_str(&text).unwrap()
    };
    let settled = |project: &Project, lockfile: &str, about: &str| {
        let read = || std::fs::read_to_string(project.dir.join(lockfile)).unwrap();
        let written = read();
        project.nub(&["install", "--frozen-lockfile"]);
        project.nub(&["install", "--no-frozen-lockfile"]);
        assert_eq!(read(), written, "{about}");
        assert_eq!(project.load("parent"), "2.0.0", "{about}:\n{written}");
    };

    for (manager, lockfile) in [
        (None, "nub.lock"),
        (Some("bun@1.5.0"), "bun.lock"),
        (Some("npm@11.21.3"), "package-lock.json"),
        (Some("pnpm@11.29.1"), "pnpm-lock.yaml"),
    ] {
        let project = registry.project();
        let mut manifest = json!({
            "name": "app", "version": "1.0.0", "private": true,
            "dependencies": { "parent": "1.0.0", "other": "npm:~1.0.0" },
            "overrides": { "leaf": "npm:2.0.0" },
        });
        if let Some(manager) = manager {
            manifest["packageManager"] = manager.into();
        }
        project.write("package.json", &manifest.to_string());
        if lockfile == "pnpm-lock.yaml" {
            project.write("pnpm-workspace.yaml", "overrides:\n  leaf: npm:2.0.0\n");
        }
        project.nub(&["install", "--no-frozen-lockfile"]);
        settled(&project, lockfile, lockfile);
        assert_eq!(project.load("other"), "1.0.0", "{lockfile}");

        project.nub(&["add", "other@npm:^1.1.0"]);
        assert_eq!(project.load("other"), "1.1.0", "{lockfile}");
        assert_eq!(manifest_of(&project)["dependencies"]["other"], "^1.1.0");
    }

    let locked = ["parent@1.0.0", "leaf@2.0.0"];
    for (to, lockfile, selector, version) in [
        ("bun@1.5.0", "bun.lock", "leaf@npm:^1.0.0", "npm:2.0.0"),
        ("nub", "nub.lock", "leaf@npm:^1.0.0", "npm:2.0.0"),
        ("pnpm@10.34.4", "pnpm-lock.yaml", "leaf@^1.0.0", "2.0.0"),
    ] {
        let project = registry.project();
        let manifest = json!({
            "name": "app", "version": "1.0.0", "private": true,
            "packageManager": "yarn@4.10.0",
            "dependencies": { "parent": "1.0.0" },
            "resolutions": { "leaf@npm:^1.0.0": "npm:2.0.0" },
        });
        project.write("package.json", &manifest.to_string());
        project.write(".yarnrc.yml", "nodeLinker: node-modules\n");
        let lock = registry.lockfile(LockfileKind::YarnBerry, &locked[..1], &locked);
        project.write("yarn.lock", &lock);
        project.nub(&["pm", "use", to]);
        let resolutions = json!({ selector: version });
        assert_eq!(manifest_of(&project)["resolutions"], resolutions, "{to}");
        settled(&project, lockfile, to);
    }

    // A lockfile from before the override doesn't follow it, and npm's can't say so. After
    // a switch, a frozen install does.
    let project = registry.project();
    let mut manifest = json!({
        "name": "app", "version": "1.0.0", "private": true,
        "packageManager": "npm@11.21.3", "dependencies": { "parent": "1.0.0" },
    });
    project.write("package.json", &manifest.to_string());
    project.nub(&["install", "--no-frozen-lockfile"]);
    manifest["overrides"] = json!({ "leaf@npm:^1.0.0": "2.0.0" });
    project.write("package.json", &manifest.to_string());
    project.nub(&["pm", "use", "nub"]);
    let frozen = project.run(&["install", "--frozen-lockfile"]);
    assert!(!frozen.status.success());
    project.nub(&["install", "--no-frozen-lockfile"]);
    settled(&project, "nub.lock", "nub, from npm");
}

/// The `pnpm-lock.yaml` an import writes records what pnpm reads. Nub reads the project
/// as pnpm does from then on, even one that declares no package manager.
#[test]
fn an_import_records_the_overrides_pnpm_reads() {
    let leaf = |spec| Package {
        spec,
        source: "module.exports = require('./package.json').version",
        ..Package::default()
    };
    let registry = Registry::start(&[
        Package {
            spec: "parent@1.0.0",
            dependencies: &["leaf@1.0.0"],
            source: "module.exports = require('leaf')",
            ..Package::default()
        },
        leaf("leaf@1.0.0"),
        leaf("leaf@2.0.0"),
    ]);
    let overrides = json!({ "leaf": "2.0.0" });
    for yaml in [Value::Null, json!({ "overrides": overrides })] {
        let project = registry.project();
        let mut manifest = json!({
            "private": true,
            "packageManager": "npm@11.21.3",
            "dependencies": { "parent": "1.0.0" },
            "overrides": overrides,
        });
        project.write("package.json", &manifest.to_string());
        project.nub(&["install", "--lockfile-only"]);

        manifest.as_object_mut().unwrap().remove("packageManager");
        project.write("package.json", &manifest.to_string());
        if !yaml.is_null() {
            project.write("pnpm-workspace.yaml", &yaml.to_string());
        }
        project.nub(&["import"]);
        std::fs::remove_file(project.dir.join("package-lock.json")).unwrap();
        let lock = std::fs::read_to_string(project.dir.join("pnpm-lock.yaml")).unwrap();
        assert_eq!(
            lock.contains("\noverrides:\n  leaf: 2.0.0\n"),
            !yaml.is_null(),
            "{yaml}:\n{lock}"
        );
        project.nub(&["install", "--frozen-lockfile"]);
        assert_eq!(project.load("parent"), "2.0.0", "{yaml}");
    }
}

/// Yarn 1 reads no exclusion among a workspace's patterns, so the folder is a project
/// in `yarn.lock`.
#[test]
fn yarn_1_has_a_project_where_a_pattern_excludes_it() {
    let leaf = |spec, source| Package {
        spec,
        source,
        ..Package::default()
    };
    let registry = Registry::start(&[
        leaf("leaf@1.0.0", "module.exports = 'a'"),
        leaf("leaf@2.0.0", "module.exports = 'b'"),
    ]);
    let root = registry.project();
    root.write(
        "package.json",
        r#"{"private": true, "packageManager": "yarn@1.22.22", "workspaces": ["packages/*", "!packages/b"]}"#,
    );
    let locked = ["leaf@1.0.0", "leaf@2.0.0"];
    root.write(
        "yarn.lock",
        &registry.lockfile(LockfileKind::Yarn, &[], &locked),
    );
    let projects = ["a", "b"].map(|name| Project {
        dir: root.dir.join("packages").join(name),
        home: root.home.clone(),
    });
    for (project, spec) in projects.iter().zip(locked) {
        std::fs::create_dir_all(&project.dir).unwrap();
        let manifest = json!({ "dependencies": ranges(&[spec]) });
        project.write("package.json", &manifest.to_string());
    }
    root.nub(&["install", "--frozen-lockfile"]);
    assert_eq!(projects.map(|project| project.load("leaf")), ["a", "b"]);
}

/// The Node a project pins, as pnpm records it, with NODE for a version.
const LOCKED_NODE: &str = "      node:
        specifier: runtime:^NODE
        version: runtime:NODE
";
const LOCKED_NODE_PACKAGE: &str = "  node@runtime:NODE:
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

";

#[test]
fn audit_covers_every_project_of_a_shared_lockfile() {
    let mut packages = [
        "root-dep@1.0.0",
        "dev-dep@1.0.0",
        "shared@1.0.0",
        "b@1.0.0",
        "root-dep@1.1.0",
        "dev-dep@1.1.0",
        "shared@1.1.0",
    ]
    .map(|spec| Package {
        spec,
        ..Default::default()
    });
    for pkg in &mut packages[..4] {
        pkg.vulnerable = "<1.1.0";
    }
    let registry = Registry::start(&packages);
    // A workspace of `root`, `a` and `b`, locked to the vulnerable versions.
    let workspace = |root: Value, shared: &str| {
        let project = registry.project();
        for dir in ["packages/a", "packages/b"] {
            std::fs::create_dir_all(project.dir.join(dir)).unwrap();
        }
        project.write("package.json", &root.to_string());
        let a =
            json!({ "name": "a", "version": "1.0.0", "devDependencies": { "dev-dep": "1.0.0" } });
        project.write("packages/a/package.json", &a.to_string());
        let b = json!({ "name": "b", "version": "1.0.0", "dependencies": { "shared": shared } });
        project.write("packages/b/package.json", &b.to_string());
        let member = Project {
            dir: project.dir.join("packages/a"),
            home: project.home.clone(),
        };
        (project, member)
    };
    let audit = |project: &Project, args: &[&str]| {
        let out = project.run(&[&["audit"], args].concat());
        let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(1), "{args:?}:\n{stdout}{stderr}");
        stdout
    };

    let root = json!({ "name": "root", "version": "1.0.0", "packageManager": "pnpm@11.0.0",
        "dependencies": { "root-dep": "1.0.0" } });
    let (project, member) = workspace(root, "catalog:");
    let catalog = |range: &str| {
        let settings = format!("packages: [packages/*]\ncatalog:\n  shared: {range}\n");
        project.write("pnpm-workspace.yaml", &settings);
    };
    catalog("1.0.0");
    project.nub(&["install", "--lockfile-only"]);
    let read = |file: &str| std::fs::read_to_string(project.dir.join(file)).unwrap();
    // Both projects pin the Node running this, so that nothing is downloaded.
    let mut node = scratch::command("node");
    let node = node.args(["-p", "process.versions.node"]).output().unwrap();
    let node = String::from_utf8(node.stdout).unwrap();
    let node = node.trim();
    for (file, engines, range) in [
        ("package.json", "engines", node.to_string()),
        ("packages/a/package.json", "devEngines", format!("^{node}")),
    ] {
        let mut manifest: Value = serde_json::from_str(&read(file)).unwrap();
        manifest[engines] =
            json!({ "runtime": { "name": "node", "version": range, "onFail": "download" } });
        project.write(file, &manifest.to_string());
    }
    let mut lockfile = read("pnpm-lock.yaml");
    for (after, pin) in [
        ("  .:\n    dependencies:\n", LOCKED_NODE.replace('^', "")),
        ("  packages/a:\n    devDependencies:\n", LOCKED_NODE.into()),
        ("\npackages:\n\n", LOCKED_NODE_PACKAGE.into()),
        ("\nsnapshots:\n\n", "  node@runtime:NODE: {}\n\n".into()),
    ] {
        assert_eq!(lockfile.matches(after).count(), 1, "{after}{lockfile}");
        let pin = pin.replace("NODE", node);
        lockfile = lockfile.replace(after, &format!("{after}{pin}"));
    }
    project.write("pnpm-lock.yaml", &lockfile);
    for project in [&project, &member] {
        let names = ["root-dep", "dev-dep", "shared"];
        let all = audit(project, &[]);
        assert!(names.iter().all(|name| all.contains(name)), "{all}");
        let prod = audit(project, &["--prod"]);
        assert_eq!(names.map(|name| prod.contains(name)), [true, false, true]);
        let report: Value = serde_json::from_str(&audit(project, &["--json"])).unwrap();
        assert_eq!(report["metadata"]["dependencies"], 2, "{report}");
        assert_eq!(report["metadata"]["devDependencies"], 1, "{report}");
    }
    // With a `pnpm-workspace.yaml` a root needs no `package.json`.
    let manifest = project.dir.join("package.json");
    let hidden = project.dir.join("hidden.json");
    std::fs::rename(&manifest, &hidden).unwrap();
    for project in [&project, &member] {
        let all = audit(project, &[]);
        assert!(all.contains("dev-dep") && all.contains("shared"), "{all}");
    }
    std::fs::rename(&hidden, &manifest).unwrap();

    // An update raises the range of the project that has the package, and no
    // `catalog:`.
    catalog("^1.0.0");
    member.nub(&["audit", "--fix=update"]);
    for (dir, field, name, spec) in [
        (".", "dependencies", "root-dep", "1.1.0"),
        ("packages/a", "devDependencies", "dev-dep", "1.1.0"),
        ("packages/b", "dependencies", "shared", "catalog:"),
    ] {
        let manifest: Value = serde_json::from_str(&read(&format!("{dir}/package.json"))).unwrap();
        assert_eq!(manifest[field][name], spec, "{dir}");
    }
    let lockfile = read("pnpm-lock.yaml");
    assert!(!lockfile.contains("@1.0.0"), "{lockfile}");
    for range in [node.to_string(), format!("^{node}")] {
        let pin = format!("specifier: runtime:{range}\n");
        assert!(lockfile.contains(&pin), "{range}:\n{lockfile}");
    }
    project.nub(&["install", "--frozen-lockfile"]);
    member.nub(&["audit"]);

    // An override is a setting of the workspace. The registry isn't asked about `b`,
    // which is a project here, whatever it knows under that name.
    let root = json!({ "name": "root", "version": "1.0.0", "workspaces": ["packages/*"],
        "dependencies": { "root-dep": "1.0.0", "b": "workspace:*" } });
    let (project, member) = workspace(root, "1.0.0");
    project.nub(&["install", "--lockfile-only"]);
    let before = std::fs::read_to_string(member.dir.join("package.json")).unwrap();
    member.nub(&["audit", "--fix"]);
    let after = std::fs::read_to_string(member.dir.join("package.json")).unwrap();
    assert_eq!(before, after);
    project.nub(&["install", "--lockfile-only"]);
    project.nub(&["audit"]);
}

/// `--ignore-registry-errors` asks for success, as in pnpm. The output still tells
/// it apart from an audit that found nothing.
#[test]
fn an_audit_without_an_answer_succeeds_only_when_asked_to() {
    let registry = two_releases_of_each();
    let project = registry.project();
    project.depend("", &["left"]);
    project.nub(&["install", "--lockfile-only"]);
    let gone = ["--registry", "http://127.0.0.1:1/", "--fetch-retries", "0"];
    let audit = |args: &[&str]| {
        let out = project.run(&[&["audit"], &gone[..], args].concat());
        let text = |bytes| String::from_utf8(bytes).unwrap();
        (out.status.code(), text(out.stdout), text(out.stderr))
    };

    let (code, stdout, stderr) = audit(&[]);
    assert_eq!(code, Some(1), "{stdout}{stderr}");
    let (code, stdout, stderr) = audit(&["--ignore-registry-errors"]);
    assert_eq!(code, Some(0), "{stdout}{stderr}");
    assert!(stderr.contains("audit degraded"), "{stderr}");
    assert!(!stdout.contains("No known vulnerabilities"), "{stdout}");
    let (code, stdout, stderr) = audit(&["--ignore-registry-errors", "--json"]);
    assert_eq!(code, Some(0), "{stdout}{stderr}");
    let report: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(report["status"], "degraded", "{report}");
    assert!(stderr.contains("advisory fetch failed"), "{stderr}");
}

/// A workspace whose members `a` and `b` share a devDependency and each have one
/// of their own, `a` depending on `b` too. The root has another version of the
/// shared one.
fn filterable_workspace(registry: &Registry) -> Project {
    let project = registry.project();
    project.write(
        "package.json",
        &json!({
            "name": "root", "version": "1.0.0", "private": true, "workspaces": ["packages/*"],
            "dependencies": { "shared": "2.0.0" },
        })
        .to_string(),
    );
    for (name, deps) in [("a", json!({ "b": "workspace:*" })), ("b", json!({}))] {
        std::fs::create_dir_all(project.dir.join("packages").join(name)).unwrap();
        let own = format!("only-{name}");
        project.write(
            &format!("packages/{name}/package.json"),
            &json!({
                "name": name, "version": "1.0.0", "dependencies": deps,
                "devDependencies": { "shared": "1.0.0", own: "1.0.0" },
            })
            .to_string(),
        );
    }
    project
}

fn filterable_registry() -> Registry {
    Registry::start(
        &[
            "shared@1.0.0",
            "shared@2.0.0",
            "only-a@1.0.0",
            "only-b@1.0.0",
        ]
        .map(|spec| Package {
            spec,
            runs: true,
            ..Default::default()
        }),
    )
}

/// `--filter` limits `prune` to the projects it selects: the others keep all they
/// installed, commands included, and a package leaves the store or the shared tree
/// only when none of them depends on it.
#[test]
fn prune_trims_only_the_filtered_projects() {
    let registry = filterable_registry();
    for linker in ["isolated", "shamefully-hoist", "hoisted"] {
        let project = filterable_workspace(&registry);
        if linker == "shamefully-hoist" {
            let npmrc = std::fs::read_to_string(project.dir.join(".npmrc")).unwrap();
            project.write(".npmrc", &format!("{npmrc}shamefully-hoist=true\n"));
            project.nub(&["install"]);
        } else {
            project.nub(&["install", "--node-linker", linker]);
        }
        for dir in ["", "packages/a/", "packages/b/"] {
            let nm = project.dir.join(format!("{dir}node_modules"));
            std::fs::create_dir_all(nm.join("stray")).unwrap();
            #[cfg(unix)]
            for (target, link) in [("../gone/cli.js", ".bin/broken"), (".store/gone", "gone")] {
                std::os::unix::fs::symlink(target, nm.join(link)).unwrap();
            }
        }
        let has = |path: &str| project.dir.join(path).symlink_metadata().is_ok();

        project.nub(&["prune", "--prod", "--filter", "nobody"]);
        assert!(has("packages/a/node_modules/stray"), "{linker}");

        project.nub(&["prune", "--prod", "--filter", "a"]);
        assert!(!has("packages/a/node_modules/stray"), "{linker}");
        for kept in ["node_modules/stray", "packages/b/node_modules/stray"] {
            assert!(has(kept), "{linker}: {kept} is outside the selection");
        }
        for kept in ["node_modules/gone", "node_modules/.bin/broken"] {
            assert_eq!(has(kept), cfg!(unix), "{linker}: {kept} was broken before");
        }
        let commands = |project: &str| {
            ["broken", "only-a", "only-b"]
                .map(|name| has(&format!("packages/{project}/node_modules/.bin/{name}")))
        };
        assert_eq!(commands("a"), [false; 3], "{linker}");
        assert_eq!(commands("b"), [cfg!(unix), false, true], "{linker}");
        // A hoisted tree has the root's `shared` at the top, so each project has a copy
        // of its own.
        let (gone, kept): (&[&str], &[&str]) = match linker {
            "hoisted" => (
                &["node_modules/only-a", "packages/a/node_modules/shared"],
                &["node_modules/only-b", "packages/b/node_modules/shared"],
            ),
            _ => (
                &[
                    "packages/a/node_modules/only-a",
                    "packages/a/node_modules/shared",
                    "node_modules/.store/only-a@1.0.0",
                ],
                &[
                    "packages/b/node_modules/only-b",
                    "packages/b/node_modules/shared",
                    "node_modules/.store/shared@1.0.0",
                ],
            ),
        };
        for gone in gone {
            assert!(!has(gone), "{linker}: {gone} must be pruned");
        }
        for kept in kept {
            assert!(has(kept), "{linker}: b still needs {kept}");
        }

        project.nub(&["-r", "prune", "--prod"]);
        assert!(!has(kept[0]) && !has("node_modules/stray"), "{linker}");
    }
}

/// `unlink` undoes links in the filtered projects alone, and never the links the
/// install made between projects.
#[test]
fn unlink_undoes_only_the_filtered_projects_links() {
    let registry = filterable_registry();
    let project = filterable_workspace(&registry);
    project.nub(&["install"]);
    std::fs::create_dir(project.dir.join("ext")).unwrap();
    project.write("ext/package.json", r#"{"name":"ext","version":"1.0.0"}"#);
    let fork = project.dir.join("fork");
    std::fs::create_dir(&fork).unwrap();
    project.write(
        "fork/package.json",
        r#"{"name":"shared","version":"9.0.0"}"#,
    );
    let member = |name: &str| Project {
        dir: project.dir.join("packages").join(name),
        home: project.home.clone(),
    };
    let (a, b) = (member("a"), member("b"));
    let link = |member: &Project, name: &str| member.dir.join("node_modules").join(name);
    for member in [&a, &b] {
        member.nub(&["link", "../../ext"]);
        member.nub(&["link", "../../fork"]);
    }

    project.nub(&["unlink", "ext", "--filter", "nobody"]);
    assert!(link(&a, "ext").exists());
    project.nub(&["unlink", "ext", "--filter", "a"]);
    assert!(!link(&a, "ext").exists());
    assert!(link(&b, "ext").exists(), "b is outside the selection");
    // `a` has no such link any more, which is nothing to undo.
    project.nub(&["unlink", "ext", "--filter", "a"]);

    project.nub(&["-r", "unlink"]);
    assert!(!link(&b, "ext").exists());
    for (member, own) in [(&a, "only-a"), (&b, "only-b")] {
        assert!(
            !link(member, "shared").exists(),
            "a registry dependency linked by hand must be unlinked"
        );
        assert!(
            link(member, own).exists(),
            "the install linked {own} from the store at the workspace root"
        );
    }
    // Left from before the projects shared one, when `b` was somewhere else.
    let old = "\
lockfileVersion: '9.0'
importers:
  .:
    dependencies:
      b:
        specifier: link:../old
        version: link:../old
";
    project.write("packages/a/nub.lock", old);
    project.nub(&["-r", "unlink", "b"]);
    assert!(link(&a, "b").exists(), "the install linked b into a");
    for installed in ["only-a", "b"] {
        let refused = a.nub_fails(&["unlink", installed]);
        assert!(refused.contains("is not a linked package"), "{refused}");
    }

    // A link by hand in the place of an installed one goes, whatever its name.
    project.write("fork/package.json", r#"{"name":"b","version":"9.0.0"}"#);
    a.nub(&["link", "../../fork"]);
    a.nub(&["unlink"]);
    assert!(!link(&a, "b").exists());

    // A project beside the workspace root shares its store as well.
    let manifest = std::fs::read_to_string(project.dir.join("package.json")).unwrap();
    let mut manifest: Value = serde_json::from_str(&manifest).unwrap();
    manifest["workspaces"] = json!(["packages/*", "../outside/**"]);
    project.write("package.json", &manifest.to_string());
    let beside = Project {
        dir: project.dir.with_file_name("outside").join("beside"),
        home: project.home.clone(),
    };
    std::fs::create_dir_all(&beside.dir).unwrap();
    let manifest = r#"{"name":"beside","version":"1.0.0","dependencies":{"only-a":"1.0.0"}}"#;
    beside.write("package.json", manifest);
    project.nub(&["install", "--no-frozen-lockfile"]);
    assert!(link(&beside, "only-a").exists());
    project.nub(&["-r", "unlink"]);
    assert!(link(&beside, "only-a").exists(), "the install linked it");
    // Once each project has a lockfile, the one they shared says nothing of a link that
    // came since.
    let npmrc = std::fs::read_to_string(project.dir.join(".npmrc")).unwrap();
    project.write(".npmrc", &format!("{npmrc}sharedWorkspaceLockfile=false\n"));
    let manifest = r#"{"name":"beside","version":"1.0.0","dependencies":{"a":"workspace:*"}}"#;
    beside.write("package.json", manifest);
    project.nub(&["install", "--no-frozen-lockfile", "--filter", "beside"]);
    project.nub(&["unlink", "--filter", "beside"]);
    assert!(link(&beside, "a").exists(), "the install linked it");
}

/// A lockfile with nothing to dedupe still gets its `node_modules`, as pnpm's
/// dedupe gives it. `--check` writes nothing.
#[test]
fn dedupe_links_a_project_that_is_already_deduped() {
    let registry = filterable_registry();
    let project = registry.project();
    let manifest = json!({ "name": "app", "version": "1.0.0", "private": true,
        "dependencies": ranges(&["shared@1.0.0"]) });
    project.write("package.json", &manifest.to_string());
    project.nub(&["install"]);
    let nm = project.dir.join("node_modules");
    std::fs::remove_dir_all(&nm).unwrap();
    project.nub(&["dedupe", "--check"]);
    assert!(!nm.exists(), "--check must write nothing");
    project.nub(&["dedupe"]);
    assert!(nm.join("shared/package.json").exists());
}

/// A workspace whose projects each keep a lockfile: the root depends on `a`, `a` on
/// `b`, and `b` on the root. `a` holds both versions of `dep`, although the one it
/// pins would do for `wrap`, and `b` only the newer one.
fn per_project_workspace(registry: &Registry) -> Project {
    let project = registry.project();
    let npmrc = std::fs::read_to_string(project.dir.join(".npmrc")).unwrap();
    project.write(".npmrc", &format!("{npmrc}sharedWorkspaceLockfile=false\n"));
    let manifest = |dir: &str, name: &str, deps: Value| {
        std::fs::create_dir_all(project.dir.join(dir)).unwrap();
        let mut manifest = json!({ "name": name, "version": "1.0.0", "dependencies": deps });
        if dir == "." {
            manifest["workspaces"] = json!(["packages/*"]);
        }
        project.write(&format!("{dir}/package.json"), &manifest.to_string());
    };
    manifest(".", "root", json!({ "a": "workspace:*" }));
    manifest(
        "packages/a",
        "a",
        json!({ "b": "workspace:*", "wrap": "1.0.0" }),
    );
    manifest(
        "packages/b",
        "b",
        json!({ "root": "workspace:*", "wrap": "1.0.0" }),
    );
    project.nub(&["install", "--lockfile-only"]);
    let deps = json!({ "b": "workspace:*", "wrap": "1.0.0", "dep": "1.0.0" });
    manifest("packages/a", "a", deps);
    project.nub(&["install", "--lockfile-only"]);
    project
}

/// With `sharedWorkspaceLockfile: false` every command that writes a lockfile writes
/// that of the project it is about, and records another project as `link:`.
#[test]
fn commands_write_each_projects_own_lockfile() {
    let registry = Registry::start(&[
        Package {
            spec: "dep@1.0.0",
            ..Default::default()
        },
        Package {
            spec: "dep@1.1.0",
            ..Default::default()
        },
        Package {
            spec: "wrap@1.0.0",
            dependencies: &["dep@^1.0.0"],
            ..Default::default()
        },
        Package {
            spec: "flawed@1.0.0",
            vulnerable: "<1.1.0",
            ..Default::default()
        },
        Package {
            spec: "flawed@1.1.0",
            ..Default::default()
        },
    ]);
    let locked = |project: &Project| {
        ["", "packages/a/", "packages/b/"]
            .map(|dir| std::fs::read_to_string(project.dir.join(format!("{dir}nub.lock"))).unwrap())
    };
    let member = |project: &Project, name: &str| Project {
        dir: project.dir.join("packages").join(name),
        home: project.home.clone(),
    };
    let links = |lockfiles: &[String; 3], after: &str| {
        for (lockfile, link) in lockfiles
            .iter()
            .zip(["link:packages/a", "link:../b", "link:../.."])
        {
            let line = format!("version: {link}\n");
            assert!(lockfile.contains(&line), "after {after}:\n{lockfile}");
        }
    };

    let project = per_project_workspace(&registry);
    let before = locked(&project);
    links(&before, "install");
    assert!(before[1].contains("dep@1.1.0"), "{}", before[1]);
    let outdated = project.run(&["outdated", "-r"]);
    let table = String::from_utf8_lossy(&outdated.stdout);
    assert!(table.contains("dep      1.0.0    1.0.0   1.1.0"), "{table}");

    // Without a lockfile of its own the root hides no other project's.
    std::fs::remove_file(project.dir.join("nub.lock")).unwrap();
    let why = project.nub(&["why", "dep"]);
    assert!(why.contains("1.1.0"), "{why}");
    project.write("nub.lock", &before[0]);

    // Only `a` has a duplicate, and `b` keeps the version that `a` drops.
    let report = project.nub_fails(&["dedupe", "--check"]);
    let named = ["packages/a:", "packages/b:", ".:"].map(|it| report.lines().any(|l| l == it));
    assert_eq!(named, [true, false, false], "{report}");
    assert_eq!(locked(&project), before, "--check must write nothing");
    project.nub(&["dedupe"]);
    let after = locked(&project);
    assert!(!after[1].contains("dep@1.1.0"), "{}", after[1]);
    assert_eq!([&after[0], &after[2]], [&before[0], &before[2]]);
    links(&after, "dedupe");
    project.nub(&["dedupe", "--check"]);

    project.nub(&["update"]);
    for name in ["a", "b"] {
        member(&project, name).nub(&["update"]);
    }
    links(&locked(&project), "update");

    // The store has none of what the other projects need.
    let project = per_project_workspace(&registry);
    member(&project, "a").nub(&["remove", "wrap"]);
    links(&locked(&project), "remove");

    let manifest = json!({ "name": "a", "version": "1.0.0",
        "dependencies": { "b": "workspace:*", "dep": "1.0.0", "flawed": "1.0.0" } });
    project.write("packages/a/package.json", &manifest.to_string());
    let manifest = json!({ "name": "root", "version": "1.0.0", "workspaces": ["packages/*"],
        "dependencies": { "a": "workspace:*", "dep": "1.0.0" },
        "overrides": { "dep": "1.1.0" } });
    project.write("package.json", &manifest.to_string());
    project.nub(&["install", "--lockfile-only"]);
    // Overrides are the root's, also for a command that runs in a project.
    for args in [&["install"][..], &["update"], &["audit", "--fix=update"]] {
        member(&project, "a").nub(args);
        let after = locked(&project);
        let command = args.join(" ");
        links(&after, &command);
        for kept in ["overrides:\n  dep: 1.1.0", "dep:\n        specifier: 1.1.0"] {
            assert!(
                after[1].contains(kept),
                "{kept} after {command}:\n{}",
                after[1]
            );
        }
    }
    let after = locked(&project);
    assert!(after[1].contains("flawed@1.1.0"), "{}", after[1]);
}

#[test]
fn a_project_reads_the_lockfile_it_shares() {
    let registry = Registry::start(&[
        Package {
            spec: "needs-peer@1.0.0",
            peers: &["peer@2.0.0"],
            ..Default::default()
        },
        Package {
            spec: "peer@1.0.0",
            ..Default::default()
        },
        Package {
            spec: "tool@1.0.0",
            ..Default::default()
        },
        Package {
            spec: "tool@1.1.0",
            ..Default::default()
        },
    ]);
    let project = registry.project();
    let write = |dir: &str, manifest: Value| {
        std::fs::create_dir_all(project.dir.join(dir)).unwrap();
        project.write(&format!("{dir}/package.json"), &manifest.to_string());
    };
    write(
        ".",
        json!({ "name": "root", "version": "1.0.0", "workspaces": ["packages/*"] }),
    );
    write(
        "packages/a",
        json!({ "name": "a", "version": "1.0.0", "devDependencies": { "tool": "1.0.0" } }),
    );
    write(
        "packages/b",
        json!({ "name": "b", "version": "1.0.0",
            "dependencies": { "needs-peer": "1.0.0", "peer": "1.0.0" } }),
    );
    project.nub(&["install"]);
    let member = Project {
        dir: project.dir.join("packages/a"),
        home: project.home.clone(),
    };
    // Left from before the projects shared one.
    let old = "lockfileVersion: '9.0'\n\nimporters:\n\n  .: {}\n";
    project.write("packages/a/nub.lock", old);
    for project in [&project, &member] {
        let out = project.run(&["peers", "check"]);
        let issues = String::from_utf8_lossy(&out.stdout);
        assert!(issues.contains("unmet peer peer@2.0.0"), "{issues}");
        let out = project.run(&["fetch", "--prod"]);
        let fetched = String::from_utf8_lossy(&out.stderr);
        assert!(fetched.contains("Fetching 2 of 3 packages"), "{fetched}");
        let out = project.run(&["deprecations"]);
        let checked = String::from_utf8_lossy(&out.stderr);
        assert!(checked.contains("No deprecated"), "{checked}");
    }
    let licenses = member.nub(&["licenses"]);
    assert!(
        licenses.contains("tool@1.0.0") && !licenses.contains("peer"),
        "{licenses}"
    );
    let outdated = member.run(&["outdated"]);
    let table = String::from_utf8_lossy(&outdated.stdout);
    let row = "tool     1.0.0    1.0.0   1.1.0";
    assert!(table.contains(row) && !table.contains("peer"), "{table}");
    assert_eq!(outdated.status.code(), Some(1), "{table}");

    // Pruning in a project prunes the install it is part of.
    let installed = |dir: &str| project.dir.join(dir).exists();
    member.nub(&["prune", "--prod"]);
    assert!(!installed("packages/a/node_modules/tool"));
    assert!(installed("packages/b/node_modules/peer"));
}

/// An installed project with files of its own where `patch` could write.
fn patchable_project(registry: &Registry) -> Project {
    let project = registry.project();
    project.write(
        "package.json",
        r#"{ "name": "app", "version": "1.0.0", "dependencies": { "x": "1.0.0" } }"#,
    );
    for dir in ["src", "work/user", "work/source"] {
        std::fs::create_dir_all(project.dir.join(dir)).unwrap();
        project.write(&format!("{dir}/mine.txt"), "mine");
    }
    project.nub_outside_ci(&["install"]);
    project
}

/// Every file under `dir` and its text, without `node_modules`.
fn files_of(dir: &Path) -> BTreeMap<PathBuf, String> {
    let mut files = BTreeMap::new();
    for entry in std::fs::read_dir(dir).unwrap().flatten() {
        let path = entry.path();
        if path.is_dir() {
            if entry.file_name() != "node_modules" {
                files.extend(files_of(&path));
            }
        } else {
            let text = std::fs::read(&path).unwrap();
            files.insert(path, String::from_utf8_lossy(&text).into_owned());
        }
    }
    files
}

/// `--edit-dir` names a directory of the user's. One with files in it is refused,
/// and none of them is touched.
#[test]
fn patch_refuses_an_edit_dir_that_has_files() {
    let registry = Registry::start(&[Package {
        spec: "x@1.0.0",
        ..Default::default()
    }]);
    let project = patchable_project(&registry);
    let before = files_of(&project.dir);
    let absolute = project.dir.join("work");
    for dir in [".", "work", "work/user", absolute.to_str().unwrap()] {
        let error = project.nub_fails(&["patch", "x@1.0.0", "--edit-dir", dir]);
        assert!(error.contains("ERR_NUB_PATCH_FAILED"), "{error}");
        assert_eq!(files_of(&project.dir), before, "patch --edit-dir {dir}");
    }
}

/// The package's files go into the directory itself, and `patch-commit` leaves
/// it and everything beside it in place.
#[test]
fn a_patch_is_edited_in_the_directory_the_user_names() {
    let registry = Registry::start(&[Package {
        spec: "x@1.0.0",
        source: "module.exports = 'original';",
        ..Default::default()
    }]);
    let project = patchable_project(&registry);
    let read = |file: &str| std::fs::read_to_string(project.dir.join(file)).unwrap();
    let missing = |before: &BTreeMap<PathBuf, String>| {
        let after = files_of(&project.dir);
        let gone = before.keys().filter(|file| !after.contains_key(*file));
        gone.cloned().collect::<Vec<_>>()
    };

    let before = files_of(&project.dir);
    let out = project.nub(&["patch", "x@1.0.0", "--edit-dir", "work/x"]);
    let named = format!("work{}x", std::path::MAIN_SEPARATOR);
    assert!(out.contains(&named), "{out}");
    assert!(read("work/x/index.js").contains("original"));
    assert_eq!(missing(&before), Vec::<PathBuf>::new(), "after the patch");

    // An install between the two keeps what `patch-commit` compares with.
    project.write("work/x/index.js", "module.exports = 'patched';");
    project.nub_outside_ci(&["install"]);
    let before = files_of(&project.dir);
    project.nub_outside_ci(&["patch-commit", "work/x"]);
    assert_eq!(project.load("x"), "patched");
    assert_eq!(missing(&before), Vec::<PathBuf>::new(), "after the commit");

    // The next one starts from the patch, in a directory that is there already.
    std::fs::create_dir_all(project.dir.join("next")).unwrap();
    project.nub(&["patch", "x@1.0.0", "--edit-dir", "next"]);
    assert!(read("next/index.js").contains("patched"));
}

/// `patch-commit` is often run where the edits are made. The nearest `package.json`
/// there is the package's own, so the project is the one that `patch` was run in, with
/// its own settings. A clean install between the two deletes nothing the commit needs.
#[test]
fn a_patch_is_committed_from_inside_its_edit_directory() {
    let registry = Registry::start(&[Package {
        spec: "x@1.0.0",
        source: "module.exports = 'original';",
        ..Default::default()
    }]);
    for (manager, settings) in [
        ("", "package.json"),
        ("pnpm@11.29.1", "pnpm-workspace.yaml"),
    ] {
        let project = registry.project();
        project.depend(manager, &["x"]);
        project.nub_outside_ci(&["install"]);
        project.nub(&["patch", "x@1.0.0", "--edit-dir", "work/x"]);
        project.write("work/x/index.js", "module.exports = 'patched';");
        project.nub(&["ci"]);
        let edits = Project {
            dir: project.dir.join("work/x"),
            home: project.home.clone(),
        };
        edits.nub_outside_ci(&["patch-commit", "."]);
        assert_eq!(project.load("x"), "patched", "{manager}");
        let settings = project.read(settings);
        assert!(
            settings.contains("patches/x@1.0.0.patch"),
            "{manager}: {settings}"
        );
    }
}

/// Nub 0.11.8 and earlier kept everything in the directory the user names, as
/// `<dir>/user`, `<dir>/source` and a state file. Such a patch can still be
/// committed, and nothing in the directory is deleted.
#[test]
fn a_patch_from_an_earlier_version_is_committed_in_place() {
    let registry = Registry::start(&[Package {
        spec: "x@1.0.0",
        source: "module.exports = 'original';",
        ..Default::default()
    }]);
    let project = patchable_project(&registry);
    let state = json!({ "name": "x", "version": "1.0.0", "project": project.dir,
        "replaces_patch": true });
    project.write("work/.nub_patch_state.json", &state.to_string());
    for (dir, code) in [("source", "original"), ("user", "patched")] {
        let code = format!("module.exports = '{code}';");
        project.write(&format!("work/{dir}/index.js"), &code);
    }
    let work = project.dir.join("work");
    let before = files_of(&work);

    let error = project.nub_fails(&["patch", "x@1.0.0", "--edit-dir", "work"]);
    let edits = format!("work{}user", std::path::MAIN_SEPARATOR);
    assert!(error.contains("nub patch-commit"), "{error}");
    assert!(error.contains(&edits), "{error}");

    project.nub_outside_ci(&["patch-commit", "work/user"]);
    assert_eq!(project.load("x"), "patched");
    assert_eq!(files_of(&work), before);
}

/// An install and `prune` delete what they don't know in `modulesDir` and
/// `virtualStoreDir`. The user's files stay if a setting names a directory that
/// holds them, and an empty setting is none.
#[test]
fn a_folder_setting_that_holds_the_project_deletes_nothing() {
    let registry = Registry::start(&[Package {
        spec: "x@1.0.0",
        ..Default::default()
    }]);
    let prepare = |setting: &str| {
        let project = registry.project();
        for dir in ["app/src", "beside"] {
            std::fs::create_dir_all(project.dir.join(dir)).unwrap();
            project.write(&format!("{dir}/mine.txt"), "mine");
        }
        project.write(
            "app/package.json",
            r#"{ "name": "app", "version": "1.0.0", "dependencies": { "x": "1.0.0" } }"#,
        );
        let app = Project {
            dir: project.dir.join("app"),
            home: project.home,
        };
        let npmrc = format!("registry={}\nfetch-retries=0\n", registry.url);
        app.write(".npmrc", &npmrc);
        app.nub_shared_store(&["install"]);
        app.write(".npmrc", &format!("{npmrc}{setting}\n"));
        (app, project.dir)
    };
    for setting in [
        "modules-dir=.",
        "modules-dir=..",
        "modules-dir=../beside",
        "modules-dir=none/../src/..",
        "virtual-store-dir=.",
        "virtual-store-dir=..",
    ] {
        let (app, root) = prepare(setting);
        let before = files_of(&root);
        let remedy = match setting.starts_with("modules-dir") {
            true => "Remove `modulesDir`",
            false => "Remove `virtualStoreDir`",
        };
        for command in ["prune", "ci", "install"] {
            let error = app.nub_fails(&[command]);
            let words = error.split_whitespace().collect::<Vec<_>>().join(" ");
            for expected in ["ERR_NUB_UNSAFE_MODULES_DIR", remedy] {
                assert!(words.contains(expected), "{setting}, {command}:\n{error}");
            }
            assert_eq!(files_of(&root), before, "{setting}, {command}");
        }
    }
    for setting in ["modules-dir=", "virtual-store-dir="] {
        let (app, root) = prepare(setting);
        let before = files_of(&root);
        for command in ["prune", "ci", "install"] {
            app.nub_shared_store(&[command]);
            assert_eq!(files_of(&root), before, "{setting}, {command}");
            assert!(app.dir.join("node_modules/x/package.json").exists());
        }
    }
}

/// An `add` that skips a build nobody approved fails last, as pnpm's does: what it
/// added stays, and `approve-builds` goes on from there.
#[test]
fn an_added_package_waits_for_the_approval_of_its_build() {
    let registry = Registry::start(&["native@1.0.0"].map(|spec| Package {
        spec,
        builds: true,
        ..Default::default()
    }));
    for (dir, args) in [
        ("packages/a", &["add", "native"][..]),
        ("", &["--filter", "a", "add", "native"]),
    ] {
        let project = registry.project();
        let root = r#"{ "name": "root", "private": true, "workspaces": ["packages/*"] }"#;
        project.write("package.json", root);
        project.write("packages/a/package.json", r#"{ "name": "a" }"#);
        let from = Project {
            dir: project.dir.join(dir),
            home: project.home.clone(),
        };
        let has = || {
            ["packages/a/package.json", "nub.lock"].map(|file| {
                let text = std::fs::read_to_string(project.dir.join(file));
                text.is_ok_and(|text| text.contains("native"))
            })
        };

        let error = from.nub_fails(&[args, &["--no-save"]].concat());
        assert!(
            error.contains("ERR_NUB_IGNORED_BUILDS"),
            "{args:?}: {error}"
        );
        assert_eq!(has(), [false, false], "{args:?} --no-save");

        let error = from.nub_fails(args);
        assert!(
            error.contains("ERR_NUB_IGNORED_BUILDS"),
            "{args:?}: {error}"
        );
        assert_eq!(has(), [true, true], "{args:?}: {error}");
        from.nub(&["approve-builds", "--all"]);
        let built = "packages/a/node_modules/native/built";
        assert!(project.dir.join(built).exists(), "{args:?}");
    }
}

#[test]
fn a_project_reviews_and_reruns_the_builds_of_its_lockfile() {
    let registry = Registry::start(&["native-a@1.0.0", "native-b@1.0.0"].map(|spec| Package {
        spec,
        builds: true,
        ..Default::default()
    }));
    for shared in [true, false] {
        let project = registry.project();
        let settings = format!(
            "packages: [packages/*]\nstrictDepBuilds: false\nsharedWorkspaceLockfile: {shared}\n"
        );
        project.write("pnpm-workspace.yaml", &settings);
        project.write(
            "package.json",
            r#"{ "name": "root", "version": "1.0.0", "packageManager": "pnpm@11.0.0" }"#,
        );
        for name in ["a", "b"] {
            std::fs::create_dir_all(project.dir.join("packages").join(name)).unwrap();
            let native = format!("native-{name}");
            let manifest =
                json!({ "name": name, "version": "1.0.0", "dependencies": { native: "1.0.0" } });
            project.write(
                &format!("packages/{name}/package.json"),
                &manifest.to_string(),
            );
        }
        project.nub(&["install"]);
        let member = Project {
            dir: project.dir.join("packages/a"),
            home: project.home.clone(),
        };
        let built = |name: &str| {
            let dir = project.dir.join("packages").join(name);
            dir.join(format!("node_modules/native-{name}/built"))
        };

        let ignored = member.run(&["ignored-builds"]);
        let ignored = String::from_utf8_lossy(&ignored.stdout);
        let listed = ["a", "b"].map(|name| ignored.contains(&format!("native-{name}@1.0.0")));
        assert_eq!(listed, [true, shared], "{ignored}");

        let read = |file: &str| std::fs::read_to_string(project.dir.join(file)).unwrap();
        let manifest = read("packages/a/package.json");
        member.nub(&["approve-builds", "--all"]);
        assert_eq!(read("packages/a/package.json"), manifest);
        let settings = read("pnpm-workspace.yaml");
        let approved = ["a", "b"].map(|name| settings.contains(&format!("native-{name}: true")));
        assert_eq!(approved, [true, shared], "{settings}");
        assert_eq!(["a", "b"].map(|name| built(name).exists()), [true, shared]);
        let ignored = member.run(&["ignored-builds"]);
        let ignored = String::from_utf8_lossy(&ignored.stdout);
        assert_eq!(ignored.trim(), "No ignored builds.", "shared={shared}");
        assert_eq!(member.nub(&["approve-builds", "--all", "--silent"]), "");

        for name in ["a", "b"] {
            let _ = std::fs::remove_file(built(name));
        }
        member.nub(&["rebuild"]);
        assert_eq!(["a", "b"].map(|name| built(name).exists()), [true, false]);

        // With a `pnpm-workspace.yaml` a root needs no `package.json`.
        std::fs::remove_file(project.dir.join("package.json")).unwrap();
        for command in [
            "approve-builds --all",
            "deprecations",
            "fetch",
            "ignored-builds",
            "licenses",
            "outdated -r",
            "peers check",
            "prune",
            "rebuild",
        ] {
            project.nub(&command.split(' ').collect::<Vec<_>>());
        }
        // Nor does it need a lockfile, where each project has its own.
        if !shared {
            std::fs::remove_file(project.dir.join("pnpm-lock.yaml")).unwrap();
        }
        let table = project.nub(&["outdated", "-r", "--long"]);
        assert!(
            table.contains("native-a") && table.contains("native-b"),
            "shared={shared}: {table}"
        );
        project.nub(&["prune"]);
        let kept = |name: &str| built(name).with_file_name("package.json").exists();
        assert_eq!(["a", "b"].map(kept), [true, true], "shared={shared}");
    }
}

/// A project with a lockfile of its own takes a peer from its own packages alone, as
/// with pnpm, and never from another project or the workspace root.
#[test]
fn a_project_with_its_own_lockfile_finds_peers_in_it_alone() {
    let packages = [
        Package {
            spec: "backend@2.0.0",
            ..Default::default()
        },
        Package {
            spec: "backend@1.0.0",
            ..Default::default()
        },
        Package {
            spec: "wants@1.0.0",
            peers: &["backend@2.0.0"],
            meta_peers: &["backend"],
            ..Default::default()
        },
        Package {
            spec: "needs@1.0.0",
            peers: &["backend@>=1"],
            ..Default::default()
        },
    ];
    let registry = Registry::start(&packages);
    // An npm lockfile records no peer, so each install works them out again. The root's
    // names every project too, without its packages.
    for (manager, file) in [
        (None, "nub.lock"),
        (Some("npm@11.0.0"), "package-lock.json"),
    ] {
        let project = registry.project();
        let npmrc = std::fs::read_to_string(project.dir.join(".npmrc")).unwrap();
        let settings =
            "sharedWorkspaceLockfile=false\nnode-linker=isolated\nautoInstallPeers=false\n";
        project.write(".npmrc", &format!("{npmrc}{settings}"));
        // Projects without the peer come before and after the one that has it.
        for (dir, name, specs) in [
            (".", "root", &["backend@2.0.0"][..]),
            ("alone", "alone", &["wants@1.0.0"]),
            ("both", "both", &["wants@1.0.0", "backend@2.0.0"]),
            ("high", "high", &["needs@1.0.0", "backend@2.0.0"]),
            ("low", "low", &["needs@1.0.0", "backend@1.0.0"]),
            ("without", "without", &["wants@1.0.0", "needs@1.0.0"]),
        ] {
            std::fs::create_dir_all(project.dir.join(dir)).unwrap();
            let mut manifest = json!({ "name": name, "version": "1.0.0", "private": true,
                "dependencies": ranges(specs) });
            if dir == "." {
                manifest["workspaces"] = json!(["alone", "both", "high", "low", "without"]);
            }
            if let Some(manager) = manager {
                manifest["packageManager"] = json!(manager);
            }
            project.write(&format!("{dir}/package.json"), &manifest.to_string());
        }
        for install in [&["install"][..], &["install", "--frozen-lockfile"]] {
            for dir in [".", "alone", "both", "high", "low", "without"] {
                let _ = std::fs::remove_dir_all(project.dir.join(dir).join("node_modules"));
            }
            project.nub(install);
            for (name, version) in [("high", "2.0.0"), ("low", "1.0.0")] {
                let needs = found_from(&project.dir.join(name), "needs");
                let backend = version_at(&found_from(&needs, "backend"));
                assert_eq!(backend, version, "{file} {install:?}: {name}");
            }
            for (name, takes_it) in [("alone", false), ("both", true), ("without", false)] {
                let dir = project.dir.join(name);
                let lockfile = std::fs::read_to_string(dir.join(file)).unwrap();
                let recorded = lockfile.contains("wants@1.0.0(backend@2.0.0)");
                let records_peers = file == "nub.lock";
                assert_eq!(recorded, takes_it && records_peers, "{name}:\n{lockfile}");
                let store = std::fs::canonicalize(dir.join("node_modules/wants")).unwrap();
                let linked = store.to_string_lossy().contains("backend");
                assert_eq!(linked, takes_it, "{install:?}: {}", store.display());
            }
        }
        project.nub(&["dedupe", "--check"]);
        let why = project.nub(&["why", "-r", "--json", "backend"]);
        let why: Vec<Value> = serde_json::from_str(&why).unwrap();
        let mut from: Vec<_> = why
            .iter()
            .map(|it| it["importer"].as_str().unwrap())
            .collect();
        from.dedup();
        assert_eq!(from, [".", "both", "high", "low"], "{file}");
    }
}

/// `dedupePeers` leaves a peer's own peers out of the suffix, so what two projects bind
/// below one package looks the same in their lockfiles. Each still loads its own.
#[test]
fn shortened_peer_suffixes_keep_each_projects_own_peer() {
    let registry = Registry::start(&[
        Package {
            spec: "consumer@1.0.0",
            peers: &["dom@1.0.0"],
            ..Default::default()
        },
        Package {
            spec: "dom@1.0.0",
            peers: &["react@*"],
            ..Default::default()
        },
        Package {
            spec: "react@1.0.0",
            ..Default::default()
        },
        Package {
            spec: "react@2.0.0",
            ..Default::default()
        },
    ]);
    let project = registry.project();
    let npmrc = std::fs::read_to_string(project.dir.join(".npmrc")).unwrap();
    let settings = "sharedWorkspaceLockfile=false\ndedupePeers=true\n";
    project.write(".npmrc", &format!("{npmrc}{settings}"));
    let root = json!({ "name": "root", "version": "1.0.0", "workspaces": ["packages/*"] });
    project.write("package.json", &root.to_string());
    let projects = [("a", "1.0.0"), ("b", "2.0.0")];
    for (name, react) in projects {
        std::fs::create_dir_all(project.dir.join("packages").join(name)).unwrap();
        let react = format!("react@{react}");
        let manifest = json!({ "name": name, "version": "1.0.0",
            "dependencies": ranges(&["consumer@1.0.0", "dom@1.0.0", &react]) });
        project.write(
            &format!("packages/{name}/package.json"),
            &manifest.to_string(),
        );
    }
    for args in [
        &["install"][..],
        &["dedupe", "--check"],
        &["install", "--frozen-lockfile"],
        &["dedupe"],
    ] {
        project.nub(args);
        for (name, version) in projects {
            let dir = project.dir.join("packages").join(name);
            let lockfile = std::fs::read_to_string(dir.join("nub.lock")).unwrap();
            let key = "\n  consumer@1.0.0(dom@1.0.0):\n";
            assert!(lockfile.contains(key), "{args:?}, {name}: {lockfile}");
            let dom = found_from(&found_from(&dir, "consumer"), "dom");
            assert_eq!(
                version_at(&found_from(&dom, "react")),
                version,
                "{args:?}, {name}"
            );
        }
    }
}

/// Projects that keep a lockfile each can lock different dependencies under one version
/// of a package: here `a` has `dep@1.0.0` below `wrap@1.0.0`, and `b` has `dep@1.1.0`.
/// They ask for the same, and each lockfile is what the project gets alone, `a`'s from a
/// time when it pinned `dep`.
fn disagreeing_lockfiles(
    registry: &Registry,
    manager: Option<&str>,
    file: &str,
    linker: &str,
) -> Project {
    let project = registry.project();
    let npmrc = std::fs::read_to_string(project.dir.join(".npmrc")).unwrap();
    let settings = format!("sharedWorkspaceLockfile=false\nnode-linker={linker}\n");
    project.write(".npmrc", &format!("{npmrc}{settings}"));
    if file == "pnpm-lock.yaml" {
        let settings = "packages: [packages/*]\nsharedWorkspaceLockfile: false\n";
        project.write("pnpm-workspace.yaml", settings);
    }
    let own = ["wrap@1.0.0", "top@1.0.0"];
    let pinned = ["wrap@1.0.0", "top@1.0.0", "dep@1.0.0"];
    let write = |dir: &str, name: &str, specs: &[&str]| {
        std::fs::create_dir_all(project.dir.join(dir)).unwrap();
        let mut manifest =
            json!({ "name": name, "version": "1.0.0", "dependencies": ranges(specs) });
        if dir == "." {
            manifest["workspaces"] = json!(["packages/*"]);
        }
        if let Some(manager) = manager {
            manifest["packageManager"] = json!(manager);
        }
        project.write(&format!("{dir}/package.json"), &manifest.to_string());
    };
    write(".", "root", &[]);
    write("packages/a", "a", &own);
    write("packages/b", "b", &own);
    project.nub(&["install", "--lockfile-only"]);
    let root = std::fs::read(project.dir.join(file)).unwrap();
    let away = project.dir.with_extension("away");
    for (name, other) in [("a", "b"), ("b", "a")] {
        let [dir, other] = [name, other].map(|it| project.dir.join("packages").join(it));
        std::fs::rename(&other, &away).unwrap();
        std::fs::remove_file(dir.join(file)).unwrap();
        std::fs::remove_file(project.dir.join(file)).unwrap();
        if name == "a" {
            write("packages/a", "a", &pinned);
            project.nub(&["install", "--lockfile-only"]);
            write("packages/a", "a", &own);
        }
        project.nub(&["install", "--lockfile-only"]);
        std::fs::rename(&away, &other).unwrap();
    }
    std::fs::write(project.dir.join(file), root).unwrap();
    project
}

/// Each project installs and reports what its own lockfile locks, and no command for one
/// project moves another.
#[test]
fn each_project_gets_the_versions_its_own_lockfile_has() {
    let check = |manager: Option<&str>, file: &str, linker: &str| {
        let registry = Registry::start(&[
            Package {
                spec: "dep@1.0.0",
                ..Default::default()
            },
            Package {
                spec: "dep@1.1.0",
                ..Default::default()
            },
            Package {
                spec: "other@1.0.0",
                ..Default::default()
            },
            Package {
                spec: "wrap@1.0.0",
                dependencies: &["dep@^1.0.0"],
                ..Default::default()
            },
            Package {
                spec: "top@1.0.0",
                dependencies: &["wrap@1.0.0"],
                ..Default::default()
            },
        ]);
        let project = disagreeing_lockfiles(&registry, manager, file, linker);
        let member = |name: &str| Project {
            dir: project.dir.join("packages").join(name),
            home: project.home.clone(),
        };
        let locked = |name: &str| std::fs::read_to_string(member(name).dir.join(file)).unwrap();
        let clean = || {
            for dir in [".", "packages/a", "packages/b"] {
                let _ = std::fs::remove_dir_all(project.dir.join(dir).join("node_modules"));
            }
        };
        // The folders of `wrap` as the project loads it, and as `top` does.
        let wraps = |name: &str| {
            let dir = member(name).dir;
            [
                found_from(&dir, "wrap"),
                found_from(&found_from(&dir, "top"), "wrap"),
            ]
        };
        let assert_own = |names: &[(&str, &str)], after: &str| {
            for (name, version) in names {
                let deps = wraps(name).map(|wrap| version_at(&found_from(&wrap, "dep")));
                let at = format!("{file}, {linker}: {name} after {after}");
                assert_eq!(deps, [*version; 2], "{at}");
            }
        };
        let both = &[("a", "1.0.0"), ("b", "1.1.0")][..];
        let before = ["a", "b"].map(locked);
        for (lockfile, [has, lacks]) in before.iter().zip([["1.0.0", "1.1.0"], ["1.1.0", "1.0.0"]])
        {
            let holds = |version: &str| {
                [format!("dep@{version}"), format!("dep-{version}.tgz")]
                    .iter()
                    .any(|it| lockfile.contains(it))
            };
            assert!(holds(has) && !holds(lacks), "the fixture:\n{lockfile}");
        }

        project.nub(&["install", "--frozen-lockfile"]);
        assert_own(both, "a frozen install");
        // A version that gave every project the first one's copy left this tree.
        let state = project
            .dir
            .join("node_modules/.store/.nub-state/fresh.json");
        let read_state =
            || -> Value { serde_json::from_slice(&std::fs::read(&state).unwrap()).unwrap() };
        let mut older = read_state();
        let current = older["layout"]["links_revision"].take();
        assert!(current.is_u64(), "the state must record the revision");
        older["layout"]["links_revision"] = json!(4);
        std::fs::write(&state, older.to_string()).unwrap();
        project.nub(&["install"]);
        let relinked = read_state()["layout"]["links_revision"].take();
        assert_eq!(
            relinked, current,
            "{file}, {linker}: an install over an older tree"
        );
        for args in [
            &["list", "-r", "--depth", "4", "--json"][..],
            &["why", "-r", "--json", "--long", "dep"],
        ] {
            let printed = project.nub(args);
            assert!(!printed.contains("deps="), "{args:?}: {printed}");
            let printed: Value = serde_json::from_str(&printed).unwrap();
            for (name, version) in both {
                let own = printed.as_array().unwrap().iter().filter(|it| {
                    it["name"] == *name || it["importer"] == format!("packages/{name}")
                });
                let own = Value::Array(own.cloned().collect());
                let mut reported = BTreeSet::new();
                versions_of("dep", &own, &mut reported);
                assert_eq!(
                    reported,
                    BTreeSet::from([version.to_string()]),
                    "{file}, {linker}: {args:?} on {name}: {own}"
                );
            }
        }
        for args in [&["prune"][..], &["rebuild"], &["dedupe", "--check"]] {
            project.nub(args);
            assert_own(both, args[0]);
        }

        clean();
        project.nub(&["install", "--filter", "b"]);
        project.nub(&["prune"]);
        assert_own(&both[1..], "a filtered install and a prune");

        // With the store that projects of other workspaces share, too, the copies that
        // differ only in what they depend on have folders of their own.
        clean();
        project.nub_shared_store(&["install"]);
        assert_own(both, "an install from the shared store");
        let folders = ["a", "b"].map(|name| wraps(name)[0].clone());
        assert_ne!(folders[0], folders[1], "{file}, {linker}");
        assert!(
            !folders[1].to_string_lossy().contains("deps="),
            "{}",
            folders[1].display()
        );
        assert_eq!(["a", "b"].map(locked), before, "{file}, {linker}");

        // A lockfile that changes on its own, as a pull brings it, moves the project that
        // is installed from it and not the other one, which keeps the packages it has.
        let agreeing = before[1].replace(r#""name": "b""#, r#""name": "a""#);
        for shared in [false, true] {
            let install = |args: &[&str]| match shared {
                true => project.nub_shared_store(args),
                false => drop(project.nub(args)),
            };
            for (first, then, version) in [
                (&before[0], &agreeing, "1.1.0"),
                (&agreeing, &before[0], "1.0.0"),
            ] {
                clean();
                member("a").write(file, first);
                install(&["install", "--frozen-lockfile"]);
                member("a").write(file, then);
                install(&["install", "--frozen-lockfile", "--filter", "a"]);
                let own = [("a", version), ("b", "1.1.0")];
                assert_own(&own, "an install of a");
                project.nub(&["prune"]);
                assert_own(&own, "an install of a and a prune");
            }
        }

        // What resolves again leaves the other project's lockfile as it was.
        member("a").nub(&["add", "other"]);
        assert_own(both, "an add in a");
        assert!(locked("a").contains("other"), "{}", locked("a"));
        assert_eq!(locked("b"), before[1], "{file}, {linker}: an add in a");
        let specs = ["wrap@1.0.0", "top@1.0.0"];
        let manifest = json!({ "name": "a", "version": "1.0.0", "dependencies": ranges(&specs) });
        member("a").write("package.json", &manifest.to_string());
        for args in [
            &["install"][..],
            &["install", "--fix-lockfile"],
            &["install", "--no-frozen-lockfile"],
            &["install", "--force"],
        ] {
            project.nub_shared_store(args);
            assert_own(both, &format!("an edit of a and {args:?}"));
            assert!(!locked("a").contains("other"), "{}", locked("a"));
            assert_eq!(locked("b"), before[1], "{file}, {linker}: {args:?}");
        }
        member("b").nub(&["update"]);
        assert_own(both, "an update in b");
    };
    thread::scope(|scope| {
        for (manager, file) in [
            (None, "nub.lock"),
            (Some("npm@11.0.0"), "package-lock.json"),
            (Some("pnpm@11.0.0"), "pnpm-lock.yaml"),
        ] {
            for linker in ["isolated", "hoisted"] {
                scope.spawn(move || check(manager, file, linker));
            }
        }
    });
}

/// Two lockfiles can vouch for different archives of one version. Each project gets its
/// own, and so it does from an install that resolves, which starts the downloads before
/// it knows whose they are.
#[test]
fn each_project_gets_the_archive_its_own_lockfile_vouches_for() {
    let registries = ["module.exports = 'a'", "module.exports = 'b'"].map(|source| {
        Registry::start(&[
            Package {
                spec: "dep@1.0.0",
                source,
                ..Default::default()
            },
            Package {
                spec: "other@1.0.0",
                ..Default::default()
            },
        ])
    });
    let specs = ["dep@1.0.0"];
    for (linker, shared) in [("isolated", false), ("isolated", true), ("hoisted", false)] {
        let mut project = registries[0].project();
        let npmrc = std::fs::read_to_string(project.dir.join(".npmrc")).unwrap();
        let settings = format!("sharedWorkspaceLockfile=false\nnode-linker={linker}\n");
        project.write(".npmrc", &format!("{npmrc}{settings}"));
        let root = json!({ "name": "root", "version": "1.0.0",
            "packageManager": "npm@11.0.0", "workspaces": ["packages/*"] });
        project.write("package.json", &root.to_string());
        let path = |name: &str| project.dir.join("packages").join(name);
        for name in ["a", "b"] {
            std::fs::create_dir_all(path(name)).unwrap();
            let manifest =
                json!({ "name": name, "version": "1.0.0", "dependencies": ranges(&specs) });
            std::fs::write(path(name).join("package.json"), manifest.to_string()).unwrap();
        }
        project.nub(&["install", "--lockfile-only"]);
        let locked = registries.each_ref().map(|registry| {
            let lockfile = registry.lockfile(LockfileKind::Npm, &specs, &specs);
            (lockfile, registry.integrity[specs[0]].clone())
        });
        for (name, (lockfile, _)) in ["a", "b"].iter().zip(&locked) {
            std::fs::write(path(name).join("package-lock.json"), lockfile).unwrap();
        }
        let dirs = ["a", "b"].map(path);
        for args in [&["install", "--frozen-lockfile"][..], &["add", "other"]] {
            for dir in [&project.dir, &dirs[0], &dirs[1]] {
                let _ = std::fs::remove_dir_all(dir.join("node_modules"));
            }
            // No archive is in the store yet.
            project.home = tmpdir();
            let members = dirs.each_ref().map(|dir| Project {
                dir: dir.clone(),
                home: project.home.clone(),
            });
            match shared {
                true => members[0].nub_shared_store(args),
                false => drop(members[0].nub(args)),
            }
            let case = format!("{linker}, shared store: {shared}, after {args:?}");
            for ((name, member), (_, integrity)) in ["a", "b"].iter().zip(&members).zip(&locked) {
                assert_eq!(member.load("dep"), *name, "{case}");
                let lockfile = std::fs::read_to_string(member.dir.join("package-lock.json"));
                let lockfile = lockfile.unwrap();
                assert!(lockfile.contains(integrity), "{name}, {case}: {lockfile}");
            }
        }
    }
}

/// Each project's lockfile records the catalog entries that the project uses, at the
/// version it locks, and no command for one project changes those of another.
#[test]
fn a_projects_lockfile_records_its_own_catalog_entries() {
    let packages = ["dep@1.0.0", "dep@1.1.0", "only-b@1.0.0", "other@1.0.0"];
    let registry = Registry::start(&packages.map(|spec| Package {
        spec,
        ..Default::default()
    }));
    for (manager, file) in [(Some("pnpm@11.0.0"), "pnpm-lock.yaml"), (None, "nub.lock")] {
        let project = registry.project();
        let npmrc = std::fs::read_to_string(project.dir.join(".npmrc")).unwrap();
        let settings = "sharedWorkspaceLockfile=false\n";
        project.write(".npmrc", &format!("{npmrc}{settings}"));
        let catalog = |range: &str| {
            let mut root = json!({ "name": "root", "version": "1.0.0" });
            if let Some(manager) = manager {
                root["packageManager"] = json!(manager);
                let catalog = format!("catalog:\n  dep: {range}\n  only-b: 1.0.0\n");
                let settings = "packages: [packages/*]\nsharedWorkspaceLockfile: false\n";
                project.write("pnpm-workspace.yaml", &format!("{settings}{catalog}"));
            } else {
                root["workspaces"] = json!({ "packages": ["packages/*"],
                    "catalog": { "dep": range, "only-b": "1.0.0" } });
            }
            project.write("package.json", &root.to_string());
        };
        let member = |name: &str| Project {
            dir: project.dir.join("packages").join(name),
            home: project.home.clone(),
        };
        for (name, deps) in [
            ("a", json!({ "dep": "catalog:" })),
            ("b", json!({ "dep": "catalog:", "only-b": "catalog:" })),
        ] {
            std::fs::create_dir_all(member(name).dir).unwrap();
            let manifest = json!({ "name": name, "version": "1.0.0", "dependencies": deps });
            member(name).write("package.json", &manifest.to_string());
        }
        let path = |name: &str| member(name).dir.join(file);
        let locked = |name: &str| std::fs::read_to_string(path(name)).unwrap();
        // Each as its project would have it from a time when that was the newest version.
        let written = [("a", "1.0.0"), ("b", "1.1.0")].map(|(name, version)| {
            catalog(version);
            for name in ["a", "b"] {
                let _ = std::fs::remove_file(path(name));
            }
            project.nub(&["install", "--lockfile-only"]);
            locked(name).replace(&format!("specifier: {version}"), "specifier: ^1.0.0")
        });
        catalog("^1.0.0");
        for (name, text) in ["a", "b"].iter().zip(&written) {
            std::fs::write(path(name), text).unwrap();
        }

        let entry = |name: &str, range: &str, version: &str| {
            format!("    {name}:\n      specifier: {range}\n      version: {version}\n")
        };
        let dep = ["1.0.0", "1.1.0"].map(|version| entry("dep", "^1.0.0", version));
        let only_b = entry("only-b", "1.0.0", "1.0.0");
        let own = [dep[0].clone(), format!("{}{only_b}", dep[1])];
        let assert_own = |after: &str| {
            for (name, own) in ["a", "b"].iter().zip(&own) {
                let block = format!("\ncatalogs:\n  default:\n{own}\nimporters:\n");
                let lockfile = locked(name);
                assert!(
                    lockfile.contains(&block),
                    "{name} after {after}:\n{lockfile}"
                );
            }
            let root = std::fs::read_to_string(project.dir.join(file)).unwrap();
            assert!(!root.contains("catalogs:"), "root after {after}:\n{root}");
        };
        assert_own("the installs");

        // An earlier version wrote the entries of every project. That alone is no reason
        // to write the lockfile again.
        let older = written[0].replace(&dep[0], &format!("{}{only_b}", dep[0]));
        assert_ne!(older, written[0]);
        std::fs::write(path("a"), &older).unwrap();
        project.nub(&["install", "--frozen-lockfile"]);
        project.nub_shared_store(&["install"]);
        for dir in [".", "packages/a", "packages/b"] {
            let _ = std::fs::remove_dir_all(project.dir.join(dir).join("node_modules"));
        }
        project.nub_shared_store(&["install"]);
        assert_eq!(
            locked("a"),
            older,
            "{file}: an install with nothing to change"
        );

        for (name, other) in [("a", "b"), ("b", "a")] {
            let before = locked(other);
            member(name).nub(&["add", "other"]);
            assert_eq!(locked(other), before, "{other} after an add in {name}");
            assert_own("an add");
        }
    }
}

/// `nub audit --fix=update` changes the lockfile that every project shares for the
/// project it runs in, and keeps the others.
#[test]
fn audit_fix_keeps_the_other_projects_of_a_shared_lockfile() {
    let registry = Registry::start(&[
        Package {
            spec: "dep@1.0.0",
            ..Default::default()
        },
        Package {
            spec: "flawed@1.0.0",
            vulnerable: "<1.1.0",
            ..Default::default()
        },
        Package {
            spec: "flawed@1.1.0",
            ..Default::default()
        },
    ]);
    let project = registry.project();
    let root = json!({ "name": "root", "version": "1.0.0", "workspaces": ["packages/*"],
        "dependencies": { "a": "workspace:*", "flawed": "1.0.0" } });
    let a = json!({ "name": "a", "version": "1.0.0", "dependencies": { "dep": "1.0.0" } });
    std::fs::create_dir_all(project.dir.join("packages/a")).unwrap();
    project.write("package.json", &root.to_string());
    project.write("packages/a/package.json", &a.to_string());
    project.nub(&["install", "--lockfile-only"]);

    project.nub(&["audit", "--fix=update"]);
    let lockfile = std::fs::read_to_string(project.dir.join("nub.lock")).unwrap();
    for kept in [
        "version: link:packages/a\n",
        "flawed@1.1.0",
        "  packages/a:\n",
        "dep@1.0.0",
    ] {
        assert!(lockfile.contains(kept), "{kept}:\n{lockfile}");
    }
}

/// In a project with a lockfile of its own, `nub audit --fix=update` applies the
/// settings of the workspace.
#[test]
fn audit_fix_applies_the_settings_of_the_workspace() {
    let mut packages =
        ["dep@1.0.0", "dep@1.1.0", "flawed@1.0.0", "flawed@1.1.0"].map(|spec| Package {
            spec,
            ..Default::default()
        });
    packages[2].vulnerable = "<1.1.0";
    let registry = Registry::start(&packages);
    let project = registry.project();
    let root = json!({ "name": "root", "version": "1.0.0", "packageManager": "pnpm@11.0.0" });
    let a = json!({ "name": "a", "version": "1.0.0",
        "dependencies": { "dep": "^1.0.0", "flawed": "1.0.0" } });
    std::fs::create_dir_all(project.dir.join("packages/a")).unwrap();
    project.write("package.json", &root.to_string());
    project.write("packages/a/package.json", &a.to_string());
    project.write(
        "pnpm-workspace.yaml",
        "packages: [packages/*]\nsharedWorkspaceLockfile: false\noverrides:\n  dep: 1.0.0\n",
    );
    project.nub(&["install", "--lockfile-only"]);

    let member = Project {
        dir: project.dir.join("packages/a"),
        home: project.home.clone(),
    };
    member.nub(&["audit", "--fix=update"]);
    let lockfile = std::fs::read_to_string(member.dir.join("pnpm-lock.yaml")).unwrap();
    for kept in [
        "overrides:\n  dep: 1.0.0",
        "  dep@1.0.0:",
        "  flawed@1.1.0:",
    ] {
        assert!(lockfile.contains(kept), "{kept}:\n{lockfile}");
    }
}

/// `excludeLinksFromLockfile` keeps every link but a `workspace:` one out of the
/// lockfile, and an install links what the manifests declare. A project's own lockfile
/// names no other project, and none says what a `catalog:` stands for.
#[test]
fn links_left_out_of_the_lockfile_are_installed() {
    let registry = Registry::start(&[Package {
        spec: "dep@1.0.0",
        ..Default::default()
    }]);
    for shared in [true, false] {
        let project = registry.project();
        let write = |file: &str, manifest: Value| {
            std::fs::create_dir_all(project.dir.join(file).parent().unwrap()).unwrap();
            project.write(file, &manifest.to_string());
        };
        let root = |deps: Value| {
            // A pnpm that reads an override's range against a catalog's.
            let manifest = json!({ "name": "root", "version": "1.0.0",
                "packageManager": "pnpm@11.29.1", "dependencies": deps });
            write("package.json", manifest);
        };
        root(json!({ "dep": "1.0.0", "own": "link:./own" }));
        for name in [
            "own",
            "added",
            "linked",
            "ranged",
            "leaf",
            "packages/b",
            "packages/c",
        ] {
            let base = name.rsplit('/').next().unwrap();
            let manifest = json!({ "name": base, "version": "1.0.0" });
            write(&format!("{name}/package.json"), manifest);
        }
        let d = json!({ "name": "d", "version": "1.0.0" });
        write("packages/d/package.json", d);
        // `leaf` is a link only below `outer`, which `a` is.
        let outer = json!({ "name": "outer", "version": "1.0.0",
            "dependencies": { "a": "workspace:*" } });
        write("packages/outer/package.json", outer);
        let a = json!({ "name": "a", "version": "1.0.0",
            "dependencies": { "b": "workspace:*", "c": "^1.0.0", "d": "catalog:",
                "leaf": "^1.0.0", "linked": "^1.0.0", "ranged": "catalog:" },
            "devDependencies": { "own": "link:../../own" } });
        write("packages/a/package.json", a);
        project.write(
            "pnpm-workspace.yaml",
            &format!(
                "packages: [packages/*]\nexcludeLinksFromLockfile: true\n\
                 linkWorkspacePackages: true\nsharedWorkspaceLockfile: {shared}\n\
                 catalog:\n  d: ^1.0.0\n  ranged: ^1.0.0\n\
                 overrides:\n  linked: link:./linked\n  ranged@^1.0.0: link:./ranged\n  \
                 outer>**>leaf: link:./leaf\n"
            ),
        );
        let lockfiles = || -> Vec<String> {
            ["", "packages/a/", "packages/outer/"]
                .iter()
                .filter(|dir| shared == dir.is_empty() || !shared)
                .map(|dir| {
                    let path = project.dir.join(format!("{dir}pnpm-lock.yaml"));
                    std::fs::read_to_string(path).unwrap()
                })
                .collect()
        };
        let missing = || {
            let of_a = ["b", "c", "d", "leaf", "linked", "own", "ranged"]
                .map(|name| format!("packages/a/node_modules/{name}"));
            std::iter::once("node_modules/own".to_string())
                .chain(of_a)
                .filter(|link| !project.dir.join(link).join("package.json").exists())
                .collect::<Vec<_>>()
        };

        project.nub(&["install", "--lockfile-only"]);
        let written = lockfiles();
        let (file, importer) = if shared { (0, "packages/a") } else { (1, ".") };
        let start = format!("  {importer}:\n");
        let a = written[file].split(&start).nth(1).unwrap();
        let a = a.split("\n\n").next().unwrap().trim_end();
        assert_eq!(
            a,
            "    dependencies:\n      b:\n        specifier: workspace:*\n        version: link:../b",
            "shared: {shared}"
        );
        for args in [
            &["install", "--frozen-lockfile"][..],
            &["prune"],
            &["update"],
            &["dedupe"],
            &["install", "--no-frozen-lockfile"],
        ] {
            project.nub(args);
            assert_eq!(missing(), [""; 0], "shared: {shared}, after {args:?}");
            assert_eq!(lockfiles(), written, "shared: {shared}, after {args:?}");
        }

        // A new link needs no new lockfile. A new package does.
        root(json!({ "dep": "1.0.0", "own": "link:./own", "added": "link:./added" }));
        project.nub(&["install", "--frozen-lockfile"]);
        assert!(project.dir.join("node_modules/added/package.json").exists());
        root(json!({ "dep": "1.0.0", "own": "link:./own", "other": "1.0.0" }));
        project.nub_fails(&["install", "--frozen-lockfile"]);
    }
}

/// With links left out of the lockfile, a plain range that has no row is a link where
/// an install would make it one. Otherwise the lockfile lacks the package.
#[test]
fn a_range_without_a_row_is_a_link_only_where_an_install_links_it() {
    let specs = ["c@1.0.0", "top@1.0.0", "other@1.0.0"];
    let registry = Registry::start(&specs.map(|spec| Package {
        spec,
        ..Default::default()
    }));
    let cases = [
        ("", "c"),
        ("", "top"),
        ("linkWorkspacePackages: true\n", "c"),
        ("linkWorkspacePackages: true\n", "top"),
        ("linkWorkspacePackages: false\n", "c"),
    ];
    for (shared, (setting, name)) in [true, false]
        .into_iter()
        .flat_map(|shared| cases.map(|case| (shared, case)))
    {
        let project = registry.project();
        let a = |deps: Value| {
            let manifest = json!({ "name": "a", "version": "1.0.0", "dependencies": deps });
            project.write("packages/a/package.json", &manifest.to_string());
        };
        for dir in ["packages/a", "packages/c"] {
            std::fs::create_dir_all(project.dir.join(dir)).unwrap();
        }
        project.write(
            "package.json",
            r#"{ "name": "top", "version": "1.0.0", "packageManager": "pnpm@11.0.0" }"#,
        );
        project.write(
            "packages/c/package.json",
            r#"{ "name": "c", "version": "1.0.0" }"#,
        );
        project.write(
            "pnpm-workspace.yaml",
            &format!(
                "packages: [packages/*]\nexcludeLinksFromLockfile: true\n\
                 sharedWorkspaceLockfile: {shared}\n{setting}"
            ),
        );
        let file = match shared {
            true => "pnpm-lock.yaml",
            false => "packages/a/pnpm-lock.yaml",
        };
        let lockfile = project.dir.join(file);
        let resolve = || {
            project.nub(&["install", "--lockfile-only"]);
            let written = std::fs::read_to_string(&lockfile).unwrap();
            std::fs::remove_file(&lockfile).unwrap();
            written
        };

        a(json!({ "other": "1.0.0" }));
        let before = resolve();
        a(json!({ "other": "1.0.0", name: "^1.0.0" }));
        let links = !resolve().contains(&format!("      {name}:\n"));
        project.write(file, &before);
        let accepted = project
            .run(&["install", "--frozen-lockfile"])
            .status
            .success();
        // pnpm takes the published package with `false`, whatever the project's version.
        let expected = links && !setting.contains("false");
        let case = format!("{setting:?} {name}, shared: {shared}, links: {links}");
        assert_eq!(accepted, expected, "{case}");
        assert!(expected || !setting.contains("true"), "{case}");
    }
}

/// `nub import` writes one lockfile per project too. npm links every project at the
/// root, which the root's own manifest doesn't ask for.
#[test]
fn import_writes_each_projects_own_lockfile() {
    let registry = Registry::start(&[Package {
        spec: "dep@1.0.0",
        ..Default::default()
    }]);
    let project = registry.project();
    let npmrc = std::fs::read_to_string(project.dir.join(".npmrc")).unwrap();
    project.write(".npmrc", &format!("{npmrc}sharedWorkspaceLockfile=false\n"));
    let root = json!({ "name": "root", "version": "1.0.0", "workspaces": ["packages/*"] });
    let a = json!({ "name": "a", "version": "1.0.0", "dependencies": { "b": "1.0.0" } });
    let b = json!({ "name": "b", "version": "1.0.0", "dependencies": { "dep": "1.0.0" } });
    project.write("package.json", &root.to_string());
    for (name, manifest) in [("a", &a), ("b", &b)] {
        std::fs::create_dir_all(project.dir.join("packages").join(name)).unwrap();
        project.write(
            &format!("packages/{name}/package.json"),
            &manifest.to_string(),
        );
    }
    let packages = json!({
        "": root,
        "node_modules/a": { "resolved": "packages/a", "link": true },
        "node_modules/b": { "resolved": "packages/b", "link": true },
        "node_modules/dep": { "version": "1.0.0", "integrity": registry.integrity["dep@1.0.0"],
            "resolved": format!("{}dep/-/dep-1.0.0.tgz", registry.url) },
        "packages/a": a,
        "packages/b": b,
    });
    let lockfile = json!({ "name": "root", "version": "1.0.0", "lockfileVersion": 3,
        "requires": true, "packages": packages });
    project.write("package-lock.json", &lockfile.to_string());
    let read = |dir: &str| {
        std::fs::read_to_string(project.dir.join(format!("{dir}pnpm-lock.yaml"))).unwrap()
    };

    // No project's lockfile is overwritten unasked, or lost to an import that fails.
    project.write("packages/b/pnpm-lock.yaml", "kept");
    let refused = project.nub_fails(&["import"]).replace('\\', "/");
    assert!(
        refused.contains("packages/b/pnpm-lock.yaml") && refused.contains("--force"),
        "{refused}"
    );
    project.write("package-lock.json", "{");
    project.nub_fails(&["import", "--force"]);
    assert_eq!(read("packages/b/"), "kept");
    project.write("package-lock.json", &lockfile.to_string());

    project.nub(&["import", "--force"]);
    let (root, a, b) = (read(""), read("packages/a/"), read("packages/b/"));
    assert!(!root.contains("link:") && !root.contains("dep@"), "{root}");
    assert!(
        a.contains("version: link:../b") && !a.contains("dep@"),
        "{a}"
    );
    assert!(b.contains("dep@1.0.0"), "{b}");

    // A project that the imported lockfile doesn't know keeps the one it has.
    std::fs::create_dir_all(project.dir.join("packages/new")).unwrap();
    let manifest = r#"{ "name": "new", "version": "1.0.0" }"#;
    project.write("packages/new/package.json", manifest);
    project.write("packages/new/pnpm-lock.yaml", "kept");
    project.nub(&["import", "--force"]);
    assert_eq!(read("packages/new/"), "kept");
}

/// A workspace often has the name of the package that it is for, and that package is a
/// member. A plain range links the member then, and the root where `workspaces` lists it
/// as `.`, which Bun leaves to the registry.
#[test]
fn a_plain_range_links_a_member_with_the_name_of_the_root() {
    let registry = Registry::start(&[
        Package {
            spec: "lib@1.0.0",
            source: "module.exports = 'registry';",
            ..Default::default()
        },
        Package {
            spec: "other@1.0.0",
            ..Default::default()
        },
    ]);
    let nub = concat!("nub@", env!("CARGO_PKG_VERSION"));
    for (manager, root) in [
        ("npm@11.21.3", "root"),
        ("bun@1.5.0", "registry"),
        (nub, "root"),
    ] {
        for (workspaces, gets) in [
            (json!(["packages/*"]), "member"),
            (json!([".", "packages/app"]), root),
            (json!(["packages/app"]), "registry"),
        ] {
            let from_lib = json!({ "dependencies": { "lib": "^1.0.0" } });
            let mut manifest = json!({ "name": "lib", "workspaces": workspaces });
            if gets == "member" {
                manifest["dependencies"] = from_lib["dependencies"].clone();
            }
            let members = [("app", from_lib), ("lib", json!({}))];
            let project = registry.workspace(manager, &manifest, &members);
            project.write("index.js", "module.exports = 'root';");
            project.write("packages/lib/index.js", "module.exports = 'member';");
            project.write("packages/app/index.js", "module.exports = require('lib');");
            for args in [
                &["install"][..],
                &["add", "-W", "other@1.0.0"],
                &["dedupe"],
                &["install", "--frozen-lockfile"],
            ] {
                project.nub(args);
                let at = format!("{manager}, {workspaces}, {args:?}");
                assert_eq!(project.load("./packages/app"), gets, "{at}");
                if gets == "member" {
                    assert_eq!(project.load("lib"), gets, "{at}, from the root");
                }
            }
        }
    }
}

/// An update of every project hands the resolver the root after the projects that it depends
/// on, and npm links a `file:` directory as one more project. Neither takes the place of a
/// member with its name, also where the registry's copy of the member's version is installed,
/// which `plugin` gets under Bun's rules and Nub's. npm has the member at the top for it.
#[test]
fn a_member_comes_before_the_root_or_a_directory_of_its_name() {
    let package = |spec, dependencies, peers, source| Package {
        spec,
        dependencies,
        peers,
        source,
        ..Default::default()
    };
    let loads_lib = "module.exports = require('lib');";
    let registry = Registry::start(&[
        package("lib@1.0.0", &[], &[], "module.exports = 'registry';"),
        package("plugin@1.0.0", &["lib@1.0.0"], &[], loads_lib),
        package("theme@1.0.0", &[], &["lib@^1.0.0"], loads_lib),
    ]);
    let check = |manager: &str, root: &Value, update: &[&str]| {
        let ranges = json!({ "lib": "^1.0.0", "plugin": "1.0.0", "theme": "1.0.0" });
        let app = json!({ "dependencies": ranges });
        let members = [("app", app), ("lib", json!({}))];
        let project = registry.workspace(manager, root, &members);
        project.write("index.js", "module.exports = 'root';");
        project.write("packages/lib/index.js", "module.exports = 'member';");
        project.write(
            "vendored/package.json",
            r#"{ "name": "lib", "version": "1.0.0" }"#,
        );
        project.write("vendored/index.js", "module.exports = 'directory';");
        let index = "module.exports = ['lib', 'plugin', 'theme'].map(it => require(it)).join();";
        project.write("packages/app/index.js", index);
        for args in [&["install"][..], update, &["ci"]] {
            project.nub(args);
            let loaded = project.load("./packages/app");
            let context = format!("{manager}, {args:?}, {root}");
            let for_plugin = if manager.starts_with("npm") {
                "member"
            } else {
                "registry"
            };
            assert_eq!(loaded, format!("member,{for_plugin},member"), "{context}");
        }
    };
    let nub = concat!("nub@", env!("CARGO_PKG_VERSION"));
    for update in [&["update", "-r"][..], &["update", "--latest", "-r"]] {
        for manager in ["npm@11.21.3", "bun@1.5.0", nub] {
            for version in [Value::Null, "1.0.0".into(), "2.0.0".into()] {
                let dependencies = json!({ "app": "*" });
                let root =
                    json!({ "name": "lib", "version": version, "dependencies": dependencies });
                check(manager, &root, update);
            }
        }
        let dependencies = json!({ "vendored": "file:vendored" });
        let root = json!({ "name": "top", "dependencies": dependencies });
        check("npm@11.21.3", &root, update);
    }
}

/// npm puts a folder or an archive that the root depends on at the top of `node_modules`,
/// where whatever else asks for the name finds it. The registry can have somebody else's
/// package of that name. Bun gives a package that one all the same.
#[test]
fn a_range_takes_the_folder_or_archive_that_an_npm_root_has() {
    let loads_lib = "module.exports = require('lib');";
    let package = |spec, dependencies, source| Package {
        spec,
        dependencies,
        source,
        ..Default::default()
    };
    let registry = Registry::start(&[
        package("lib@1.0.0", &[], "module.exports = 'registry 1';"),
        package("lib@2.0.0", &[], "module.exports = 'registry 2';"),
        package("plugin@1.0.0", &["lib@^1.0.0"], loads_lib),
        package("plain@1.0.0", &[], ""),
    ]);
    let set_up = |manager, spec| {
        let dependencies = json!({ "lib": spec, "plugin": "1.0.0", "tool": "file:libs/tool" });
        let root = json!({ "dependencies": dependencies });
        let asks = |range| json!({ "dependencies": { "lib": range } });
        let members = [("app", asks("^1.0.0")), ("other", asks("^2.0.0"))];
        let project = registry.workspace(manager, &root, &members);
        let tool = json!({ "name": "tool", "version": "1.0.0", "dependencies": { "lib": "1" } });
        let lib = r#"{ "name": "lib", "version": "1.1.0" }"#;
        for (file, text) in [
            ("libs/lib/package.json", lib),
            ("libs/lib/index.js", "module.exports = 'local';"),
            ("libs/tool/package.json", &tool.to_string()),
            ("libs/tool/index.js", loads_lib),
            ("packages/app/index.js", loads_lib),
            ("packages/other/index.js", loads_lib),
        ] {
            project.write(file, text);
        }
        let status = scratch::command("tar")
            .args(["-czf", "lib.tgz", "-C", "libs", "lib"])
            .current_dir(&project.dir)
            .status();
        assert!(status.expect("spawn tar").success());
        project
    };
    for spec in ["file:libs/lib", "file:lib.tgz"] {
        let project = set_up("npm@11.21.3", spec);
        let app = Project {
            dir: project.dir.join("packages/app"),
            home: project.home.clone(),
        };
        let check = |command: &[&str]| {
            let loaded = ["plugin", "tool", "./packages/app", "./packages/other"];
            let loaded = loaded.map(|name| project.load(name)).join(",");
            let context = format!("{spec}, {command:?}");
            assert_eq!(loaded, "local,local,local,registry 2", "{context}");
        };
        for command in [
            &["install"][..],
            &["add", "-W", "plain@1.0.0"],
            &["update", "-r"],
            &["dedupe"],
        ] {
            project.nub(command);
            check(command);
        }
        // The root isn't part of those updates.
        for command in [&["update"][..], &["update", "--latest"]] {
            app.nub(command);
            check(command);
            let manifest = app.read("package.json");
            assert!(manifest.contains("^1.0.0"), "{spec}, {manifest}");
        }
        project.nub(&["ci"]);
        check(&["ci"]);
        let lockfile = project.read("package-lock.json");
        assert!(
            !lockfile.contains(&archive_path("lib", "1.0.0")),
            "{lockfile}"
        );
        // A lockfile that has the registry's package comes right with the next change.
        project.nub(&["remove", "lib"]);
        assert_eq!(project.load("plugin"), "registry 1");
        project.nub(&["add", "-W", &format!("lib@{spec}")]);
        check(&["add", spec]);
    }
    let project = set_up("bun@1.5.0", "file:libs/lib");
    project.nub(&["install"]);
    assert_eq!(project.load("plugin"), "registry 1");
}

/// `--latest` has nothing for a range that links a workspace package: the registry can lack
/// the package or have somebody else's. Bun leaves the range as well.
#[test]
fn an_update_to_the_latest_leaves_linked_members_alone() {
    let package = |spec, source| Package {
        spec,
        source,
        ..Default::default()
    };
    let registry = Registry::start(&[
        package("lib@0.5.0", "module.exports = 'registry 0.5.0';"),
        package("lib@1.5.0", "module.exports = 'registry 1.5.0';"),
        package("other@1.0.0", ""),
        package("other@2.0.0", ""),
    ]);
    let project = |manager: &str, root: Value, app: Value| {
        let old = json!({ "dependencies": { "lib": "^0.5.0" } });
        let app = json!({ "dependencies": app });
        let members = [
            ("app", app),
            ("old", old),
            ("lib", json!({ "version": "1.2.0" })),
            ("private", json!({})),
        ];
        let project = registry.workspace(manager, &root, &members);
        if manager.starts_with("pnpm") {
            let settings = project.read("pnpm-workspace.yaml");
            let settings = format!("{settings}linkWorkspacePackages: true\n");
            project.write("pnpm-workspace.yaml", &settings);
        }
        for name in ["lib", "private"] {
            project.write(
                &format!("packages/{name}/index.js"),
                "module.exports = 'member';",
            );
        }
        let names = "module.exports = [require('lib'), require('private')].join();";
        project.write("packages/app/index.js", names);
        project.write("packages/old/index.js", "module.exports = require('lib');");
        project.nub(&["install"]);
        project
    };
    let nub = concat!("nub@", env!("CARGO_PKG_VERSION"));
    for manager in ["npm@11.21.3", "bun@1.5.0", nub] {
        for (in_app, args, old) in [
            (false, &["update", "--latest", "-r"][..], "registry 1.5.0"),
            (true, &["update", "--latest"], "registry 0.5.0"),
            (
                true,
                &["update", "--latest", "lib", "private", "other"],
                "registry 0.5.0",
            ),
        ] {
            let ranges = json!({ "lib": "^1.0.0", "private": "*", "other": "^1.0.0" });
            let project = project(manager, json!({}), ranges);
            match in_app {
                true => project.member("app").nub(args),
                false => project.nub(args),
            };
            let at = format!("{manager}, {args:?}");
            let app: Value =
                serde_json::from_str(&project.read("packages/app/package.json")).unwrap();
            let ranges = json!({ "lib": "^1.0.0", "private": "*", "other": "^2.0.0" });
            assert_eq!(app["dependencies"], ranges, "{at}");
            for args in [&["install"][..], &["install", "--frozen-lockfile"]] {
                assert_eq!(
                    project.load("./packages/app"),
                    "member,member",
                    "{at}, {args:?}"
                );
                assert_eq!(project.load("./packages/old"), old, "{at}, {args:?}");
                project.nub(args);
            }
        }
        // Asked for by a tag, the registry's takes its place.
        let ranges = json!({ "lib": "^1.0.0", "private": "*" });
        let asked = project(manager, json!({}), ranges);
        asked.member("app").nub(&["update", "lib@latest"]);
        let loaded = asked.load("./packages/app");
        assert_eq!(loaded, "registry 1.5.0,member", "{manager}");
        if manager.starts_with("npm") {
            continue;
        }
        let entries = |other| json!({ "lib": "^1.0.0", "private": "*", "other": other });
        let root =
            json!({ "workspaces": { "packages": ["packages/*"], "catalog": entries("^1.0.0") } });
        let ranges = json!({ "lib": "catalog:", "private": "catalog:", "other": "catalog:" });
        let project = project(manager, root, ranges);
        project.nub(&["update", "--latest", "-r"]);
        let root: Value = serde_json::from_str(&project.read("package.json")).unwrap();
        assert_eq!(
            root["workspaces"]["catalog"],
            entries("^2.0.0"),
            "{manager}"
        );
        assert_eq!(
            project.load("./packages/app"),
            "member,member",
            "{manager}, catalog"
        );
    }
    let asked = registry.asked();
    assert!(!asked.iter().any(|it| it.contains("private")), "{asked:?}");

    // pnpm compares the two versions, and the registry's latest is newer.
    let ranges = json!({ "lib": "~1.2.0", "private": "*" });
    let project = project("pnpm@10.34.4", json!({}), ranges);
    assert_eq!(project.load("./packages/app"), "member,member");
    project.nub(&["update", "--latest", "-r"]);
    assert_eq!(project.load("./packages/app"), "registry 1.5.0,member");
}

/// A plain range on the project at the root installs the published package, for the
/// root itself too. Only `workspace:` links it.
#[test]
fn a_plain_range_on_the_root_installs_the_published_package() {
    let mut packages =
        ["top@2.0.0", "top@2.1.0", "flawed@1.0.0", "flawed@1.1.0"].map(|spec| Package {
            spec,
            ..Default::default()
        });
    packages[2].vulnerable = "<1.1.0";
    let registry = Registry::start(&packages);
    let published = |project: &Project, dir: &str| {
        let target = std::fs::canonicalize(project.dir.join(dir).join("node_modules/top"));
        target.expect("`top` is installed") != std::fs::canonicalize(&project.dir).unwrap()
    };

    // No workspace. The published version is the project's own.
    let project = registry.project();
    let manifest = json!({ "name": "top", "version": "2.1.0",
        "devDependencies": { "top": "^2.0.0", "flawed": "1.0.0" } });
    project.write("package.json", &manifest.to_string());
    for args in [
        &["install"][..],
        &["update"],
        &["dedupe"],
        &["audit", "--fix=update"],
    ] {
        project.nub(args);
        let lockfile = std::fs::read_to_string(project.dir.join("nub.lock")).unwrap();
        assert!(
            published(&project, "") && lockfile.contains("  top@2.1.0:\n"),
            "after {args:?}:\n{lockfile}"
        );
    }

    let project = registry.project();
    let write = |dir: &str, name: &str, range: &str| {
        std::fs::create_dir_all(project.dir.join(dir)).unwrap();
        let mut manifest =
            json!({ "name": name, "version": "2.0.5", "devDependencies": { "top": range } });
        if dir == "." {
            manifest["workspaces"] = json!(["packages/*"]);
        }
        project.write(&format!("{dir}/package.json"), &manifest.to_string());
    };
    let versions = || {
        let lockfile = std::fs::read_to_string(project.dir.join("nub.lock")).unwrap();
        let importers = lockfile.split("\npackages:").next().unwrap();
        let lines = importers.lines().map(str::trim);
        let versions: Vec<_> = lines
            .filter_map(|line| line.strip_prefix("version: "))
            .map(str::to_string)
            .collect();
        versions
    };
    write(".", "top", "^2.0.0");
    write("packages/linked", "linked", "workspace:*");
    write("packages/plain", "plain", "*");
    for (dir, args) in [
        ("", &["install", "--no-frozen-lockfile"][..]),
        ("", &["update"]),
        ("packages/plain", &["update"]),
        ("packages/linked", &["update"]),
        ("", &["dedupe"]),
        ("", &["install", "--frozen-lockfile"]),
    ] {
        let (dir, home) = (project.dir.join(dir), project.home.clone());
        Project { dir, home }.nub(args);
        assert_eq!(versions(), ["2.1.0", "link:../..", "2.1.0"], "{args:?}");
        assert_eq!(
            ["", "packages/linked", "packages/plain"].map(|dir| published(&project, dir)),
            [true, false, true],
            "{args:?}"
        );
    }

    // `workspace:` links a project to itself, which pnpm records as a bare `link:`.
    write(".", "top", "workspace:*");
    write("packages/plain", "plain", "workspace:^2.0.0");
    for args in [
        &["install", "--no-frozen-lockfile"][..],
        &["install", "--frozen-lockfile"],
    ] {
        project.nub(args);
        assert_eq!(versions(), ["'link:'", "link:../..", "link:../.."]);
        assert!(!published(&project, ""), "{args:?}");
    }
}

// The lockfile then holds the published `core` beside the project, under one
// name and version.
#[test]
fn a_project_stays_linked_when_its_version_is_published() {
    let mut packages =
        ["core@1.1.0", "plugin@1.0.0", "flawed@1.0.0", "flawed@1.1.0"].map(|spec| Package {
            spec,
            ..Default::default()
        });
    packages[1].dependencies = &["core@1.1.0"];
    packages[2].vulnerable = "<1.1.0";
    let registry = Registry::start(&packages);
    for (package_manager, range) in [("nub@1.0.0", "workspace:*"), ("npm@11.0.0", "^1.0.0")] {
        let project = registry.project();
        let write = |dir: &str, deps: Value| {
            let name = Path::new(dir)
                .file_name()
                .map_or("root".into(), |it| it.to_string_lossy());
            let mut manifest = json!({ "name": name, "version": "1.1.0", "dependencies": deps });
            if dir.is_empty() {
                manifest["packageManager"] = package_manager.into();
                manifest["workspaces"] = json!(["packages/*"]);
            }
            std::fs::create_dir_all(project.dir.join(dir)).unwrap();
            let file = Path::new(dir).join("package.json");
            project.write(file.to_str().unwrap(), &manifest.to_string());
        };
        write("", json!({ "core": range, "flawed": "1.0.0" }));
        write("packages/app", json!({ "core": range }));
        write("packages/core", json!({}));
        write("packages/site", json!({ "plugin": "1.0.0" }));

        project.nub(&["install"]);
        let local = std::fs::canonicalize(project.dir.join("packages/core")).unwrap();
        let kind = if range == "^1.0.0" {
            "package-lock.json"
        } else {
            "nub.lock"
        };
        let lockfile = || std::fs::read_to_string(project.dir.join(kind)).unwrap();
        let installed = lockfile();
        for (dir, args) in [
            ("packages/app", &["update"][..]),
            ("", &["update"]),
            ("", &["audit", "--fix=update"]),
            ("", &["install", "--frozen-lockfile"]),
        ] {
            let (cwd, home) = (project.dir.join(dir), project.home.clone());
            Project { dir: cwd, home }.nub(args);
            for dir in ["packages/app", ""] {
                let core = project.dir.join(dir).join("node_modules/core");
                assert_eq!(
                    std::fs::canonicalize(core).unwrap(),
                    local,
                    "{package_manager}: {dir:?} after {args:?}"
                );
            }
            if !dir.is_empty() {
                assert_eq!(
                    lockfile(),
                    installed,
                    "{package_manager}: {args:?} in {dir:?}"
                );
            }
        }
    }
}

/// What `git <args>` prints in `repo`, with `gitconfig` as the only configuration.
fn git(repo: &Path, gitconfig: &Path, args: &str) -> String {
    let out = scratch::command("git")
        .args(args.split(' '))
        .current_dir(repo)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", gitconfig)
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args}");
    String::from_utf8(out.stdout).unwrap().trim().to_string()
}

/// Bun fetches GitHub's archive of a tag, which GitHub names by the tag's own id where
/// it has one. Nub pins that id in a Bun project, so an update finds Bun's entry and
/// keeps the hash in it. What Bun clones is pinned by its commit.
#[test]
fn a_bun_project_pins_an_annotated_tag_as_bun_does() {
    let registry = Registry::start(&[]);
    let project = registry.project();
    let repo = registry.root.join("acme/leaf");
    std::fs::create_dir_all(&repo).unwrap();
    std::fs::create_dir_all(&project.home).unwrap();
    let served = registry.root.to_string_lossy().replace('\\', "/");
    let served = served.trim_start_matches('/');
    let gitconfig = project.home.join(".gitconfig");
    std::fs::write(
        &gitconfig,
        format!(
            "[user]\n name = t\n email = t@example.com\n\
             [url \"file:///{served}/acme/leaf\"]\n \
             insteadOf = https://github.com/acme/leaf.git\n \
             insteadOf = ssh://git@github.com/acme/leaf.git\n"
        ),
    )
    .unwrap();
    let manifest = r#"{"name":"leaf","version":"1.0.0"}"#;
    std::fs::write(repo.join("package.json"), manifest).unwrap();
    for args in ["init -q", "add -A", "commit -qm init", "tag -a v1 -m v1"] {
        git(&repo, &gitconfig, args);
    }
    let commit = git(&repo, &gitconfig, "rev-parse HEAD");
    let tag = &git(&repo, &gitconfig, "rev-parse v1")[..7];
    assert!(!commit.starts_with(tag));
    let nub = |args: &[&str]| {
        let mut command = registry.command_without_archives(&project, args);
        let out = command.env("CI", "true").output().unwrap();
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "nub {args:?} failed:\n{stderr}");
    };

    let archived = format!(r#""leaf@github:acme/leaf#{tag}", {{}}, "acme-leaf-{tag}""#);
    let cloned =
        format!(r#""leaf@git+ssh://git@github.com/acme/leaf.git#{commit}", {{}}, "{commit}""#);
    for (declared, entry) in [
        ("github:acme/leaf#v1", &archived),
        ("git+https://github.com/acme/leaf.git#v1", &archived),
        ("git+ssh://git@github.com/acme/leaf.git#v1", &cloned),
    ] {
        project.write(
            "package.json",
            &json!({
                "name": "app", "packageManager": "bun@1.5.0",
                "dependencies": { "leaf": declared },
            })
            .to_string(),
        );
        let _ = std::fs::remove_file(project.dir.join("bun.lock"));
        let lockfile = || std::fs::read_to_string(project.dir.join("bun.lock")).unwrap();
        nub(&["install"]);
        let written = lockfile();
        assert!(written.contains(entry), "{declared}: {entry} in\n{written}");

        let kept = match entry == &archived {
            true => format!(r#"{entry}, "sha512-YnVuJ3MgaGFzaA==""#),
            false => entry.clone(),
        };
        project.write("bun.lock", &written.replace(entry, &kept));
        nub(&["update"]);
        let updated = lockfile();
        assert!(updated.contains(&kept), "{declared}: {kept} in\n{updated}");
    }
}

impl Registry {
    /// The `git+file:` address of a repository with these files.
    fn repository(&self, name: &str, files: &[(&str, &str)]) -> String {
        let repo = self.root.join(name);
        std::fs::create_dir_all(&repo).unwrap();
        for (file, text) in files {
            std::fs::write(repo.join(file), text).unwrap();
        }
        let gitconfig = self.root.join("gitconfig");
        let user = "[user]\n name = t\n email = t@example.com\n";
        std::fs::write(&gitconfig, user).unwrap();
        for args in ["init -q", "add -A", "commit -qm init"] {
            git(&repo, &gitconfig, args);
        }
        let repo = repo.to_string_lossy().replace('\\', "/");
        format!("git+file:///{}", repo.trim_start_matches('/'))
    }

    /// [`Self::project`] with a home, and so a store, that no other project has.
    fn project_at_home(&self, home: &str) -> Project {
        let project = Project {
            home: self.root.join(home),
            ..self.project()
        };
        std::fs::create_dir_all(&project.home).unwrap();
        project
    }
}

/// pnpm installs the checkout of a git dependency by a command of its own, so
/// its `prepare` finds what the checkout's package manager, catalogs and
/// overrides give it, whatever the project's give the project.
#[test]
fn a_git_dependency_is_prepared_under_its_own_settings() {
    let packages = [
        "cataloged@1.0.0",
        "cataloged@2.0.0",
        "overridden@1.0.0",
        "overridden@2.0.0",
        "overridden@3.0.0",
        "plain@1.0.0",
        "plain@3.0.0",
    ];
    let registry = Registry::start(&packages.map(|spec| Package {
        spec,
        ..Default::default()
    }));
    let found = ["cataloged", "overridden", "plain"]
        .map(|name| format!("require('{name}/package.json').version"))
        .join("+' '+");
    let prepare = format!(
        "node -e \"require('fs').writeFileSync('index.js','module.exports='+JSON.stringify({found}))\""
    );
    let manifest = json!({
        "name": "prep", "version": "1.0.0", "packageManager": "pnpm@10.34.10",
        "scripts": { "prepare": prepare },
        "devDependencies": { "cataloged": "catalog:", "overridden": "1.0.0", "plain": "1.0.0" },
    });
    let yaml = "catalog:\n  cataloged: 2.0.0\noverrides:\n  overridden: 2.0.0\n";
    let files = [
        ("package.json", &*manifest.to_string()),
        ("pnpm-workspace.yaml", yaml),
        // Left over from npm. Nobody but the repository's owner can remove it.
        ("package-lock.json", "{}"),
    ];
    let url = registry.repository("prep", &files);

    let project = |home: &str| {
        let project = registry.project_at_home(home);
        // The project's `.npmrc` isn't the checkout's.
        let npmrc = format!("registry={}\n", registry.url);
        std::fs::write(project.home.join(".npmrc"), npmrc).unwrap();
        let manifest = json!({
            "name": "app", "dependencies": { "prep": url },
            "overrides": { "cataloged": "1.0.0", "overridden": "3.0.0", "plain": "3.0.0" },
            "allowScripts": { format!("prep@{url}"): true },
        });
        project.write("package.json", &manifest.to_string());
        project
    };
    let npm = project("npm");
    let empty_npm = json!({ "name": "app", "lockfileVersion": 3, "packages": {} });
    npm.write("package-lock.json", &empty_npm.to_string());
    for project in [project("nub"), npm] {
        project.nub(&["install", "--no-frozen-lockfile"]);
        let home = project.home.display();
        assert_eq!(project.load("prep"), "2.0.0 2.0.0 1.0.0", "{home}");
    }

    // The release age a project asks for covers what the checkout downloads.
    let aged = project("aged");
    aged.write(
        "nub.jsonc",
        r#"{ "install": { "minimumReleaseAge": "36500d" } }"#,
    );
    let error = aged.nub_fails(&["install"]);
    assert!(error.contains("NO_MATURE_MATCHING_VERSION"), "{error}");
}

/// The scripts that pack a checkout come after its install. They find what `prepare`
/// finds: the same `node`, and the settings that Nub puts in a script's environment.
#[test]
fn a_git_dependencys_publishing_scripts_run_as_its_prepare_does() {
    let registry = Registry::start(&[]);
    let record = r#"
const { env } = process, fs = require('fs'), path = require('path');
const dirs = env.PATH.split(path.delimiter);
const node = dirs.find((dir) => ['node', 'node.exe', 'node.cmd'].some((file) => fs.existsSync(path.join(dir, file))));
const found = [node, env.npm_node_execpath, env.NODE_OPTIONS, env.npm_config_registry, env.npm_command];
fs.appendFileSync('found.jsonl', JSON.stringify([env.npm_lifecycle_event, ...found]) + '\n');
"#;
    let index = r#"
const lines = require('fs').readFileSync(__dirname + '/found.jsonl', 'utf8').trim().split('\n').map((line) => JSON.parse(line));
const environments = new Set(lines.map(([, ...found]) => JSON.stringify(found)));
module.exports = lines.map(([event]) => event).join(', ') + ' in ' + (environments.size === 1 ? 'one environment' : [...environments].join(' or '));
"#;
    let run = "node record.cjs";
    let manifest = json!({
        "name": "prep", "version": "1.0.0", "packageManager": "pnpm@10.34.10",
        "scripts": { "prepare": run, "prepublish": run, "prepack": run, "publish": run },
    });
    let files = [
        ("package.json", &*manifest.to_string()),
        ("record.cjs", record),
        ("index.js", index),
    ];
    let url = registry.repository("prep", &files);
    let project = registry.project();
    let manifest = json!({
        "name": "app", "dependencies": { "prep": url },
        "allowScripts": { format!("prep@{url}"): true },
    });
    project.write("package.json", &manifest.to_string());
    project.nub(&["install", "--no-frozen-lockfile"]);
    assert_eq!(
        project.load("prep"),
        "prepare, prepublish, prepack, publish in one environment"
    );
}

/// npm and pnpm 10 hand a project's settings to the install that prepares a git
/// dependency, ahead of the ones in the checkout. pnpm 11 and 12 hand on none.
#[test]
fn a_git_dependency_is_prepared_with_the_settings_its_projects_manager_hands_on() {
    let start = |source| {
        let leaf = Package {
            spec: "leaf@1.0.0",
            ..Default::default()
        };
        let tool = Package {
            spec: "tool@1.0.0",
            dependencies: &["leaf@1.0.0"],
            source,
            ..Default::default()
        };
        Registry::start(&[leaf, tool])
    };
    let registry = start("module.exports = 'the project'");
    let checkouts = start("module.exports = 'the checkout'");
    let prepare = "node -e \"let leaf='unhoisted';try{require('leaf');leaf='hoisted'}catch{}\
        require('fs').writeFileSync('index.js',\
        'module.exports='+JSON.stringify(require('tool')+', '+leaf))\"";
    let manifest = json!({
        "name": "prep", "version": "1.0.0",
        "scripts": { "prepare": prepare }, "devDependencies": { "tool": "1.0.0" },
    });
    let files = [
        ("package.json", &*manifest.to_string()),
        (".npmrc", &*format!("registry={}\n", checkouts.url)),
    ];
    let url = registry.repository("prep", &files);

    let project = |home: &str, manager: &str, yaml: &str| {
        let project = registry.project_at_home(home);
        let mut manifest = json!({
            "name": "app", "dependencies": { "prep": url },
            "allowScripts": { format!("prep@{url}"): true },
        });
        if !manager.is_empty() {
            manifest["packageManager"] = manager.into();
        }
        if manager.starts_with("pnpm") {
            let yaml = format!("dangerouslyAllowAllBuilds: true\n{yaml}");
            project.write("pnpm-workspace.yaml", &yaml);
        }
        project.write("package.json", &manifest.to_string());
        let npmrc = project.read(".npmrc") + "shamefully-hoist=true\n";
        project.write(".npmrc", &npmrc);
        project
    };
    let mut installed = HashMap::new();
    for (home, manager, expected) in [
        ("npm", "npm@11.20.0", "the project, hoisted"),
        ("pnpm-10", "pnpm@10.34.10", "the project, hoisted"),
        ("pnpm-11", "pnpm@11.29.1", "the checkout, unhoisted"),
        ("nub", "", "the checkout, unhoisted"),
    ] {
        let project = project(home, manager, "");
        project.nub(&["install", "--no-frozen-lockfile"]);
        assert_eq!(project.load("prep"), expected, "{home}");
        installed.insert(home, project);
    }

    let flag = project("flag", "npm@11.20.0", "");
    flag.write(".npmrc", "");
    let asked = format!("--registry={}", registry.url);
    flag.nub(&["install", "--no-frozen-lockfile", &asked]);
    assert_eq!(flag.load("prep"), "the project, unhoisted");

    let aged = |home, manager| project(home, manager, "minimumReleaseAge: 52560000\n");
    let error = aged("aged-10", "pnpm@10.34.10").nub_fails(&["install", "--no-frozen-lockfile"]);
    assert!(error.contains("NO_MATURE_MATCHING_VERSION"), "{error}");
    aged("aged-11", "pnpm@11.29.1").nub(&["install", "--no-frozen-lockfile"]);
    let dated = project("dated", "npm@11.20.0", "");
    let npmrc = dated.read(".npmrc") + "before=2019-01-01\n";
    dated.write(".npmrc", &npmrc);
    let error = dated.nub_fails(&["install", "--no-frozen-lockfile"]);
    assert!(error.contains("NO_MATURE_MATCHING_VERSION"), "{error}");

    for (home, manager, lockfile) in [
        ("npm", "npm@11.20.0", "package-lock.json"),
        ("nub", "", "nub.lock"),
    ] {
        let asked = || registry.asked.lock().unwrap().len() + checkouts.asked.lock().unwrap().len();
        let locked = installed[home].read(lockfile);
        let before = asked();
        let project = project(&format!("offline-{home}"), manager, "");
        for mode in ["--no-frozen-lockfile", "--frozen-lockfile"] {
            let error = project.nub_fails(&["install", mode, "--offline"]);
            assert!(
                error.contains("tool") && error.contains("offline"),
                "{home} {mode}: {error}"
            );
            project.write(lockfile, &locked);
        }
        assert_eq!(asked(), before, "{home}");
    }
}

/// Whatever the package manager records from `package.json`, CI's first install does too.
#[test]
fn an_install_in_ci_writes_the_lockfile_it_would_elsewhere() {
    let registry = Registry::start(&["leaf@1.0.0", "pnpm@12.16.1"].map(|spec| Package {
        spec,
        ..Default::default()
    }));
    for (file, manager, recorded) in [
        ("nub.lock", "", "leaf"),
        ("package-lock.json", "npm@11.0.0", "leaf"),
        (
            "pnpm-lock.yaml",
            "pnpm@12.16.1",
            "packageManagerDependencies",
        ),
        ("bun.lock", "bun@1.3.0", "trustedDependencies"),
    ] {
        let written = ["true", "false"].map(|ci| {
            let project = registry.project();
            project.depend(manager, &["leaf"]);
            let manifest: Value = serde_json::from_str(&project.read("package.json")).unwrap();
            let mut manifest = manifest.as_object().unwrap().clone();
            manifest.insert("trustedDependencies".into(), json!(["leaf"]));
            project.write("package.json", &json!(manifest).to_string());
            let out = project
                .command(&["install"])
                .env("CI", ci)
                .output()
                .unwrap();
            let stderr = String::from_utf8_lossy(&out.stderr);
            assert!(out.status.success(), "{file}, CI={ci}:\n{stderr}");
            project.read(file)
        });
        assert_eq!(written[0], written[1], "{file}");
        assert!(written[0].contains(recorded), "{file}:\n{}", written[0]);
    }
}

/// pnpm 12's `--frozen-lockfile` requires the pinned pnpm at the head of
/// `pnpm-lock.yaml`. A lockfile without it, from an older Nub or from an install that
/// couldn't reach the registry, isn't up to date: the next install adds it.
#[test]
fn a_pnpm_lockfile_without_the_pinned_pnpm_gets_it() {
    let registry = Registry::start(&["leaf@1.0.0", "pnpm@12.16.1"].map(|spec| Package {
        spec,
        ..Default::default()
    }));
    let engine = json!({ "name": "pnpm", "version": "^12.16.1", "onFail": "warn" });
    let pin = json!({ "devEngines": { "packageManager": engine } });
    let leaf = json!({ "dependencies": { "leaf": "1.0.0" } });
    let (manager, file) = ("pnpm@12.16.1", "pnpm-lock.yaml");
    for layout in ["project", "settings", "member", "no lockfile"] {
        let (project, at) = if layout == "member" {
            let project = registry.workspace(manager, &pin, &[("a", leaf.clone())]);
            let at = project.dir.join("packages/a");
            (project, at)
        } else {
            let project = registry.project();
            let mut manifest = json!({ "name": "app", "packageManager": manager });
            manifest["devEngines"] = pin["devEngines"].clone();
            manifest["dependencies"] = leaf["dependencies"].clone();
            project.write("package.json", &manifest.to_string());
            let at = project.dir.clone();
            (project, at)
        };
        if layout == "settings" {
            // Settings alone make no workspace, so this one doesn't waive the pin.
            project.write("pnpm-workspace.yaml", "sharedWorkspaceLockfile: false\n");
        }
        let home = project.home.clone();
        let at = Project { dir: at, home };
        at.nub_outside_ci(&["install"]);
        let recorded = project.read(file);
        let pinned = "    packageManagerDependencies:\n      pnpm:\n        \
                      specifier: ^12.16.1\n        version: 12.16.1\n";
        assert!(recorded.contains(pinned), "{layout}:\n{recorded}");
        let (_, unpinned) = recorded.split_once("\n---\n").unwrap();
        project.write(file, unpinned);

        // An offline install that has nothing on pnpm warns, and a frozen one doesn't mind.
        std::fs::remove_dir_all(project.home.join(".cache")).unwrap();
        let offline = at.nub_outside_ci(&["install", "--offline"]);
        let warning = "PACKAGE_MANAGER_PIN_NOT_RECORDED";
        assert!(offline.contains(warning), "{layout}:\n{offline}");
        at.nub_outside_ci(&["install", "--frozen-lockfile"]);
        assert_eq!(project.read(file), unpinned, "{layout}");

        let expected = match layout {
            // It stays as it is, and so nobody waits for the pin.
            "no lockfile" => {
                project.write("pnpm-workspace.yaml", "lockfile: false\n");
                unpinned
            }
            _ => &recorded,
        };
        at.nub_outside_ci(&["install"]);
        assert_eq!(project.read(file), expected, "{layout}");
        let again = at.nub_outside_ci(&["install"]);
        assert!(again.contains("Already up to date"), "{layout}:\n{again}");
        assert_eq!(project.read(file), expected, "{layout}");
    }
}

/// pnpm clones the address its lockfile records. pnpm 11 records one that works:
/// SSH's where only SSH reaches the repository or the project asks for it, HTTPS's
/// otherwise. pnpm 12 always records HTTPS's. Either ends in `.git` however the
/// project spells it, and keeps a declared login. pnpm 12 refuses the marker of a
/// host's archive on a clone.
#[test]
fn a_private_repository_is_recorded_as_the_projects_pnpm_does() {
    let registry = Registry::start(&[]);
    let project = registry.project();
    let repo = registry.root.join("acme/leaf.git");
    std::fs::create_dir_all(&repo).unwrap();
    std::fs::create_dir_all(&project.home).unwrap();
    let served = registry.root.to_string_lossy().replace('\\', "/");
    let served = served.trim_start_matches('/');
    let gitconfig = project.home.join(".gitconfig");
    std::fs::write(
        &gitconfig,
        format!(
            "[user]\n name = t\n email = t@example.com\n\
             [url \"file:///{served}/acme/\"]\n insteadOf = ssh://git@github.com/acme/\n \
             insteadOf = https://github.com/corp/\n insteadOf = https://github.com/both/\n \
             insteadOf = ssh://git@github.com/both/\n\
             [url \"file:///{served}/unreachable/\"]\n insteadOf = https://github.com/acme/\n \
             insteadOf = https://me:token@github.com/acme/\n insteadOf = ssh://git@github.com/corp/\n"
        ),
    )
    .unwrap();
    std::fs::write(
        repo.join("package.json"),
        r#"{"name":"leaf","version":"1.0.0"}"#,
    )
    .unwrap();
    for args in ["init -q", "add -A", "commit -qm init"] {
        git(&repo, &gitconfig, args);
    }
    // Refuses the tunnel to the host's archive.
    project.write(
        "pnpm-workspace.yaml",
        &format!("fetchRetries: 0\nhttpsProxy: {}\n", registry.url),
    );
    let (https, ssh, login) = (
        "https://github.com/acme/leaf.git",
        "git@github.com:acme/leaf.git",
        "https://me:token@github.com/acme/leaf.git",
    );
    let corp = "https://github.com/corp/leaf.git";
    let both = "git@github.com:both/leaf.git";
    for (pnpm, declared, address) in [
        ("11.29.1", "github:acme/leaf", ssh),
        ("12.30.1", "github:acme/leaf", https),
        ("12.30.1", "git+ssh://git@github.com/acme/leaf.git", https),
        ("11.29.1", login, login),
        ("12.30.1", login, login),
        ("11.29.1", "git+https://github.com/corp/leaf", corp),
        ("11.29.1", "git+ssh://git@github.com/corp/leaf.git", corp),
        ("11.29.1", "git+ssh://git@github.com/both/leaf.git", both),
    ] {
        project.write(
            "package.json",
            &json!({
                "name": "app", "packageManager": format!("pnpm@{pnpm}"),
                "dependencies": { "leaf": declared },
            })
            .to_string(),
        );
        let _ = std::fs::remove_file(project.dir.join("pnpm-lock.yaml"));
        project.nub(&["install", "--lockfile-only"]);
        let lockfile = std::fs::read_to_string(project.dir.join("pnpm-lock.yaml")).unwrap();
        assert!(
            lockfile.contains(&format!("repo: {address}")) && !lockfile.contains("gitHosted"),
            "pnpm {pnpm}, {declared}:\n{lockfile}"
        );
    }
}

const BY_WORKSPACE_NAME: &str = "ui@https://git.example.com/org/mono.git#workspace=ui&head=main";

/// Asserts that a `nub` command refuses [`BY_WORKSPACE_NAME`] and changes nothing.
fn refuses_the_workspace_name(project: &Project, args: &[&str]) {
    let files = || {
        let names = [
            "package.json",
            "yarn.lock",
            "package-lock.json",
            "bun.lock",
            "pnpm-lock.yaml",
        ];
        names.map(|name| std::fs::read_to_string(project.dir.join(name)).ok())
    };
    let before = files();
    let err = project.nub_fails(args).replace('│', " ");
    let flat: String = err.split_whitespace().collect();
    let with_code = flat.contains("ERR_NUB_GIT_WORKSPACE_NAME");
    assert!(
        with_code || ["pm", "import"].contains(&args[0]),
        "{args:?}: {err}"
    );
    for part in [
        "package`ui`byitsname",
        "`cwd=<directory>`",
        "`path:/<directory>`",
    ] {
        assert!(flat.contains(part), "{args:?}, {part}: {err}");
    }
    assert_eq!(files(), before, "{args:?}");
    assert!(!project.dir.join("node_modules").exists(), "{args:?}");
}

/// Only Yarn 2+ looks up a package by its name in a git repository's workspace.
/// Without that, the dependency would be the repository's root.
#[test]
fn a_git_dependency_by_workspace_name_is_refused() {
    let registry = Registry::start(&[]);
    let (name, spec) = split(BY_WORKSPACE_NAME);
    for section in ["dependencies", "optionalDependencies"] {
        let project = registry.project();
        let manifest = json!({ "name": "app", "version": "1.0.0", section: { name: spec } });
        project.write("package.json", &manifest.to_string());
        refuses_the_workspace_name(&project, &["install"]);
    }
    let project = registry.project();
    project.write("package.json", r#"{"name":"app","version":"1.0.0"}"#);
    for added in [spec, BY_WORKSPACE_NAME] {
        refuses_the_workspace_name(&project, &["add", added]);
    }
}

/// Lockfiles with the repository's root for it: Yarn 2+'s own, whose entry reads
/// so without the name, and those that Nub wrote.
#[test]
fn a_locked_git_dependency_by_workspace_name_is_refused() {
    let registry = Registry::start(&[
        Package {
            spec: "lib@1.0.0",
            source: "module.exports = 'lib';",
            ..Default::default()
        },
        Package {
            spec: "extra@1.0.0",
            ..Default::default()
        },
        Package {
            spec: "host@1.0.0",
            dependencies: &[BY_WORKSPACE_NAME],
            ..Default::default()
        },
        Package {
            spec: "pnpm@10.34.9",
            runs: true,
            ..Default::default()
        },
    ]);
    let (name, spec) = split(BY_WORKSPACE_NAME);
    let commit = "4ff48cec099f0514c3e9bbca18706c9c21122bfb";
    let root = format!("git+https://git.example.com/org/mono.git#{commit}");
    let lib = &registry.integrity["lib@1.0.0"];
    let tarball = format!("{}lib/-/lib-1.0.0.tgz", registry.url);
    let project = |pm: &str, lockfile: &str, text: &str| {
        let project = registry.project();
        let manifest = json!({
            "name": "app", "version": "1.0.0", "private": true, "packageManager": pm,
            "dependencies": { "lib": "1.0.0" }, "devDependencies": { name: spec },
        });
        project.write("package.json", &manifest.to_string());
        project.write(".yarnrc.yml", "nodeLinker: node-modules\n");
        project.write(lockfile, text);
        project
    };
    let yarn = format!(
        "__metadata:\n  version: 8\n  cacheKey: 10c0\n\n\
         \"app@workspace:.\":\n  version: 0.0.0-use.local\n  resolution: \"app@workspace:.\"\n  \
         dependencies:\n    lib: \"npm:1.0.0\"\n    ui: \"{spec}\"\n  \
         languageName: unknown\n  linkType: soft\n\n\
         \"lib@npm:1.0.0\":\n  version: 1.0.0\n  resolution: \"lib@npm:1.0.0\"\n  \
         languageName: node\n  linkType: hard\n\n\
         \"{BY_WORKSPACE_NAME}\":\n  version: 1.0.0\n  resolution: \
         \"ui@https://git.example.com/org/mono.git#workspace=ui&commit={commit}\"\n  \
         languageName: node\n  linkType: hard\n"
    );
    let npm = json!({
        "name": "app", "version": "1.0.0", "lockfileVersion": 3, "requires": true,
        "packages": {
            "": {
                "name": "app", "version": "1.0.0",
                "dependencies": { "lib": "1.0.0" }, "devDependencies": { name: spec },
            },
            "node_modules/lib": { "version": "1.0.0", "resolved": tarball, "integrity": lib },
            "node_modules/ui": {
                "name": "mono-root", "version": "0.0.0", "resolved": root, "dev": true,
            },
        },
    });
    let bun = json!({
        "lockfileVersion": 1,
        "workspaces": { "": {
            "name": "app",
            "dependencies": { "lib": "1.0.0" }, "devDependencies": { name: spec },
        } },
        "packages": {
            "lib": ["lib@1.0.0", tarball, {}, lib],
            "ui": [format!("ui@{root}"), {}, commit],
        },
    });
    let pnpm = format!(
        "lockfileVersion: '9.0'\n\nimporters:\n\n  .:\n    dependencies:\n      lib:\n        \
         specifier: 1.0.0\n        version: 1.0.0\n    devDependencies:\n      ui:\n        \
         specifier: {spec}\n        version: {root}\n\npackages:\n\n  \
         lib@1.0.0:\n    resolution: {{integrity: {lib}}}\n\n  \
         ui@{root}:\n    resolution: {{commit: {commit}, \
         repo: https://git.example.com/org/mono.git, type: git}}\n    version: 0.0.0\n\n\
         snapshots:\n\n  lib@1.0.0: {{}}\n\n  ui@{root}: {{}}\n"
    );
    for (pm, lockfile, text) in [
        ("yarn@4.10.0", "yarn.lock", yarn),
        ("npm@11.0.0", "package-lock.json", npm.to_string()),
        ("bun@1.3.0", "bun.lock", bun.to_string()),
        ("pnpm@10.34.9", "pnpm-lock.yaml", pnpm),
    ] {
        let project = project(pm, lockfile, &text);
        refuses_the_workspace_name(&project, &["install", "--frozen-lockfile"]);
        refuses_the_workspace_name(&project, &["install"]);
        if lockfile != "pnpm-lock.yaml" {
            refuses_the_workspace_name(&project, &["pm", "use", "pnpm@10.34.9"]);
            refuses_the_workspace_name(&project, &["import"]);
        }
        if lockfile == "yarn.lock" {
            // Yarn 2+ installs a name in two sections under its development range.
            let one = project.read("package.json");
            let two = one.replace(r#""lib":"1.0.0""#, r#""lib":"1.0.0","ui":"^1.0.0""#);
            assert_ne!(one, two);
            project.write("package.json", &two);
            refuses_the_workspace_name(&project, &["install", "--frozen-lockfile"]);
            project.write("package.json", &one);
        }
        // Without the section that asks for it, there is nothing to refuse.
        project.nub(&["install", "--frozen-lockfile", "--prod"]);
        assert_eq!(project.load("lib"), "lib", "{pm}");
        if lockfile != "yarn.lock" {
            std::fs::remove_dir_all(project.dir.join("node_modules")).unwrap();
            refuses_the_workspace_name(&project, &["add", "extra@1.0.0"]);
            project.nub_outside_ci(&["remove", "ui"]);
            project.nub(&["install", "--frozen-lockfile"]);
        }
    }

    // A package's own dependency isn't kept either when something else is added.
    let project = registry.project();
    let manifest =
        json!({ "name": "app", "version": "1.0.0", "dependencies": { "host": "1.0.0" } });
    project.write("package.json", &manifest.to_string());
    let locked = json!({
        "name": "app", "version": "1.0.0", "lockfileVersion": 3, "requires": true,
        "packages": {
            "": { "name": "app", "version": "1.0.0", "dependencies": { "host": "1.0.0" } },
            "node_modules/host": {
                "version": "1.0.0", "resolved": format!("{}host/-/host-1.0.0.tgz", registry.url),
                "integrity": registry.integrity["host@1.0.0"], "dependencies": { name: spec },
            },
            "node_modules/ui": { "name": "mono-root", "version": "0.0.0", "resolved": root },
        },
    });
    project.write("package-lock.json", &locked.to_string());
    refuses_the_workspace_name(&project, &["install", "--frozen-lockfile"]);
    let err = project.nub_fails(&["add", "extra@1.0.0"]);
    assert!(err.contains("#workspace=ui"), "{err}");
}

impl Registry {
    /// A project whose git finds `github.com/acme/<name>` in this registry's folder.
    fn github_project(&self) -> Project {
        let project = self.project();
        std::fs::create_dir_all(&project.home).unwrap();
        let served = self.root.to_string_lossy().replace('\\', "/");
        let served = served.trim_start_matches('/');
        let config = format!(
            "[user]\n name = t\n email = t@example.com\n\
             [url \"file:///{served}/acme/\"]\n insteadOf = https://github.com/acme/\n"
        );
        std::fs::write(project.home.join(".gitconfig"), config).unwrap();
        project
    }

    /// Commits a package with an install script to `github.com/acme/<name>`, and returns
    /// the commit.
    fn publish_to_github(&self, project: &Project, name: &str) -> String {
        let repo = self.root.join(format!("acme/{name}.git"));
        std::fs::create_dir_all(&repo).unwrap();
        let postinstall = "node -e \"require('fs').writeFileSync('built', '')\"";
        let manifest = json!({ "name": name, "version": "1.0.0",
            "scripts": { "postinstall": postinstall } });
        std::fs::write(repo.join("package.json"), manifest.to_string()).unwrap();
        let gitconfig = project.home.join(".gitconfig");
        for args in ["init -q", "add -A", "commit -qm init"] {
            git(&repo, &gitconfig, args);
        }
        git(&repo, &gitconfig, "rev-parse HEAD")
    }

    /// [`Project::command`], for which a proxy refuses the tunnel to GitHub's archives.
    fn command_without_archives(&self, project: &Project, args: &[&str]) -> Command {
        let mut command = project.command(args);
        command
            .env("HTTPS_PROXY", &self.url)
            .env("NO_PROXY", "127.0.0.1");
        command
    }
}

/// A rebuild for one project moves what another one has built, as the path of a package
/// names what it depends on. It is built again there.
#[test]
fn a_filtered_rebuild_builds_what_it_moves_for_other_projects() {
    let registry = Registry::start(&[
        Package {
            spec: "native@1.0.0",
            builds: true,
            ..Default::default()
        },
        Package {
            spec: "wrap@1.0.0",
            dependencies: &["native@1.0.0"],
            builds: true,
            ..Default::default()
        },
    ]);
    let project = registry.github_project();
    registry.publish_to_github(&project, "leaf");
    let approve = |rules: Value| {
        let root = json!({ "name": "root", "private": true, "packageManager": "npm@11.6.0",
            "workspaces": ["packages/*"], "allowScripts": rules });
        project.write("package.json", &root.to_string());
    };
    for (name, dependencies) in [
        (
            "a",
            json!({ "native": "1.0.0", "leaf": "github:acme/leaf" }),
        ),
        ("b", json!({ "wrap": "1.0.0" })),
    ] {
        let member = json!({ "name": name, "version": "1.0.0", "dependencies": dependencies });
        project.write(
            &format!("packages/{name}/package.json"),
            &member.to_string(),
        );
    }
    let nub = |args: &[&str]| {
        let mut command = registry.command_without_archives(&project, args);
        let out = command.env("CI", "false").output().unwrap();
        let output = [out.stdout, out.stderr].concat();
        let built = |path: &str| project.dir.join(path).join("built").exists();
        let [native, wrap] = [
            "packages/a/node_modules/native",
            "packages/b/node_modules/wrap",
        ];
        let output = String::from_utf8_lossy(&output).into_owned();
        ([built(native), built(wrap)], output)
    };

    approve(json!({ "wrap": true }));
    let (built, output) = nub(&["install"]);
    assert_eq!(built, [false, true], "{output}");
    approve(json!({ "wrap": true, "native": true }));
    let (built, output) = nub(&["rebuild", "--filter", "a"]);
    assert_eq!(built, [true, true], "{output}");
}

/// `bun.lock` keeps seven digits of a GitHub commit. A rule names the whole one, whether
/// the install that asked for it had the package from there or not, and it holds for
/// what is linked and for what a later install has from the lockfile.
#[test]
fn a_bun_project_keeps_its_build_rule_for_a_github_package() {
    for shared_store in [false, true] {
        let registry = Registry::start(&[]);
        let project = registry.github_project();
        registry.publish_to_github(&project, "trusted");
        let commit = registry.publish_to_github(&project, "leaf");

        let npmrc = project.read(".npmrc");
        let mut manifest = json!({ "name": "app", "packageManager": "bun@1.3.14",
            "dependencies": { "leaf": "github:acme/leaf", "trusted": "github:acme/trusted" },
            "allowScripts": { "trusted@github:acme/trusted": true } });
        project.write("package.json", &manifest.to_string());
        let built = project.dir.join("node_modules/leaf/built");
        let nub = |args: &[&str]| {
            let mut command = registry.command_without_archives(&project, args);
            if shared_store {
                command.env("CI", "false");
            } else {
                command.env("CI", "true");
            }
            let out = command.output().unwrap();
            let output = [out.stdout, out.stderr].concat();
            let output = String::from_utf8_lossy(&output).into_owned();
            let leaf = project.dir.join("node_modules/leaf");
            assert!(
                leaf.join("package.json").exists(),
                "{args:?}, shared store {shared_store}: leaf is gone\n{output}"
            );
            (built.exists(), output)
        };
        let check = |args: &[&str], built: bool| {
            let (is_built, output) = nub(args);
            assert_eq!(
                is_built, built,
                "{args:?}, shared store {shared_store}\n{output}"
            );
        };
        let reinstall = |built: bool| {
            std::fs::remove_dir_all(project.dir.join("node_modules")).unwrap();
            check(&["install", "--frozen-lockfile"], built);
        };

        let (_, output) = nub(&["install"]);
        assert!(output.contains("ERR_NUB_IGNORED_BUILDS"), "{output}");
        let digits = format!("leaf@github:acme/leaf#{}\"", &commit[..7]);
        assert!(project.read("bun.lock").contains(&digits), "{digits}");
        check(&["prune"], false);
        check(&["approve-builds", "--all"], true);
        // It is linked anew along with `leaf`, and keeps its build.
        assert!(
            project.dir.join("node_modules/trusted/built").exists(),
            "shared store {shared_store}"
        );
        let approved = project.read("package.json");
        assert!(approved.contains(&format!("#{commit}\"")), "{approved}");
        check(&["prune"], true);
        reinstall(true);

        // A rule can have the lockfile's digits.
        project.write("package.json", &approved.replace(&commit, &commit[..7]));
        reinstall(true);
        std::fs::remove_file(&built).unwrap();
        check(&["rebuild"], true);

        // One with the whole commit that is added by hand is there for the next rebuild.
        project.write("package.json", &manifest.to_string());
        reinstall(false);
        project.write("package.json", &approved);
        check(&["rebuild"], true);
        reinstall(true);

        project.write("package.json", &approved.replace("true", "false"));
        project.write(
            ".npmrc",
            &format!("{npmrc}dangerouslyAllowAllBuilds=true\n"),
        );
        reinstall(false);

        // The rule comes after an install from the lockfile, and with it a change that
        // the lockfile doesn't have.
        project.write(".npmrc", &npmrc);
        project.write("package.json", &manifest.to_string());
        reinstall(false);
        check(&["approve-builds", "--all"], true);
        assert_eq!(project.read("package.json"), approved);
        reinstall(true);
        project.write("package.json", &manifest.to_string());
        reinstall(false);
        let rules: Value = serde_json::from_str(&approved).unwrap();
        manifest["allowScripts"] = rules["allowScripts"].clone();
        manifest["dependencies"]["folder"] = "link:./folder".into();
        project.write("folder/package.json", r#"{ "name": "folder" }"#);
        project.write("package.json", &manifest.to_string());
        let (_, output) = nub(&["ignored-builds"]);
        assert!(!output.contains("leaf@"), "{output}");
        check(&["install", "--no-frozen-lockfile"], true);
        assert!(project.read("bun.lock").contains(&digits), "{digits}");
    }
}

/// A commit that no branch has any longer is still found by its whole id. The approval
/// has that, where `bun.lock` has seven digits.
#[test]
fn a_bun_project_keeps_an_approved_commit_that_its_branch_lost() {
    let registry = Registry::start(&[Package {
        spec: "extra@1.0.0",
        ..Default::default()
    }]);
    let project = registry.github_project();
    let commit = registry.publish_to_github(&project, "leaf");
    let gitconfig = project.home.join(".gitconfig");
    let repo = registry.root.join("acme/leaf.git");
    git(&repo, &gitconfig, "commit --amend -qm rewritten");
    git(&repo, &gitconfig, &format!("branch before {commit}"));

    let manifest = json!({ "name": "app", "packageManager": "bun@1.3.14",
        "dependencies": { "leaf": "github:acme/leaf#before", "extra": "1.0.0" },
        "allowScripts": { format!("leaf@github:acme/leaf#{commit}"): true } });
    project.write("package.json", &manifest.to_string());
    let nub = |args: &[&str]| {
        let mut command = registry.command_without_archives(&project, args);
        let out = command.env("CI", "true").output().unwrap();
        let output = [out.stdout, out.stderr].concat();
        let output = String::from_utf8_lossy(&output);
        assert!(out.status.success(), "{args:?}\n{output}");
    };
    nub(&["install"]);
    let lockfile = project.read("bun.lock");
    assert!(
        lockfile.contains(&format!("#{}\"", &commit[..7])),
        "{lockfile}"
    );

    git(&repo, &gitconfig, "branch -D before");
    for args in [
        &["install", "--frozen-lockfile"][..],
        &["install", "--no-frozen-lockfile"],
        &["dedupe"],
        &["update", "extra"],
        &["remove", "extra"],
        &["add", "extra@1.0.0"],
    ] {
        for dir in [
            project.home.join(".cache"),
            project.dir.join("node_modules"),
        ] {
            std::fs::remove_dir_all(dir).unwrap();
        }
        nub(args);
        assert!(
            project.dir.join("node_modules/leaf/built").exists(),
            "{args:?}"
        );
    }
    assert_eq!(project.read("bun.lock"), lockfile);
}

/// A package that the project asks a named registry for never comes from the
/// default one, whoever has the name there.
#[test]
fn a_named_registry_is_the_only_one_asked_for_its_package() {
    let package = |spec, source| Package {
        spec,
        source,
        ..Default::default()
    };
    let public = Registry::start(&[
        package("before@1.0.0", ""),
        package("tool@1.0.0", "module.exports = 'public';"),
    ]);
    let own = Registry::start(&[package("tool@1.0.0", "module.exports = 'own';")]);
    let catalog = "catalog:\n  tool: work:^1.0.0";
    let override_ = "overrides:\n  tool: ^1.0.0";
    let below = "overrides:\n  'app>tool': work:^1.0.0";
    for (key, spec, settings, gets) in [
        ("tool", "work:^1.0.0", "", "own"),
        ("tool", "work:tool", "", "own"),
        ("renamed", "work:tool@^1.0.0", "", "own"),
        ("tool", "catalog:", catalog, "own"),
        ("tool", "work:^1.0.0", override_, "public"),
        ("tool", "^1.0.0", below, "own"),
    ] {
        let project = public.project();
        let manifest = json!({ "name": "app", "packageManager": "pnpm@11.29.1",
            "dependencies": { "before": "1.0.0", key: spec } });
        project.write("package.json", &manifest.to_string());
        let yaml = format!("namedRegistries:\n  work: {}\n{settings}\n", own.url);
        project.write("pnpm-workspace.yaml", &yaml);
        for args in [&["install"][..], &["install", "--frozen-lockfile"]] {
            project.nub(args);
            let got = project.load(&format!("./node_modules/{key}"));
            assert_eq!(got, gets, "{key}: {spec}, {settings:?}, {args:?}");
        }
    }
}

/// A newer version is looked for in the registry that a dependency names, and
/// saved with that registry.
#[test]
fn an_update_stays_with_the_registry_a_dependency_names() {
    let package = |spec, source| Package {
        spec,
        source,
        ..Default::default()
    };
    let public = Registry::start(&[package("tool@1.0.0", ""), package("tool@3.0.0", "")]);
    let own = Registry::start(&[
        package("tool@1.0.0", ""),
        package("tool@2.0.0", "module.exports = 'own 2.0.0';"),
    ]);
    for (key, spec, entry, saved) in [
        ("tool", "work:^1.0.0", "", "work:^2.0.0"),
        ("tool", "work:1.0.0", "", "work:2.0.0"),
        ("renamed", "work:tool@~1.0.0", "", "work:tool@~2.0.0"),
        ("tool", "catalog:", "work:^1.0.0", "work:^2.0.0"),
    ] {
        let project = public.project();
        let manifest = json!({ "name": "app", "packageManager": "pnpm@11.29.1",
            "dependencies": { key: spec } });
        project.write("package.json", &manifest.to_string());
        let mut yaml = format!("namedRegistries:\n  work: {}\n", own.url);
        if !entry.is_empty() {
            yaml += &format!("catalog:\n  {key}: {entry}\n");
        }
        project.write("pnpm-workspace.yaml", &yaml);
        project.nub(&["install"]);
        let outdated = project.run(&["outdated", "--json"]).stdout;
        let outdated: Value = serde_json::from_slice(&outdated).unwrap();
        assert_eq!(outdated[key]["latest"], "2.0.0", "{key}: {spec}");
        project.nub(&["update", "--latest"]);
        let got = project.load(&format!("./node_modules/{key}"));
        assert_eq!(got, "own 2.0.0", "{key}: {spec}");
        let file = if entry.is_empty() {
            "package.json"
        } else {
            "pnpm-workspace.yaml"
        };
        let file = std::fs::read_to_string(project.dir.join(file)).unwrap();
        assert!(file.contains(saved), "{key}: {spec}, {entry:?}:\n{file}");
    }
}

/// Up to 0.11.6 the default registry could answer for a package that a project
/// asks a named one for. Its package, version and checksum then stand in the
/// lockfile, and every install would keep it.
#[test]
fn a_lockfile_with_another_registrys_package_is_corrected() {
    let package = |spec, source| Package {
        spec,
        source,
        ..Default::default()
    };
    let public = Registry::start(&[
        package("before@1.0.0", ""),
        package("tool@1.0.0", "module.exports = 'public 1.0.0';"),
        package("tool@1.5.0", "module.exports = 'public 1.5.0';"),
        Package {
            dependencies: &["tool@^1.0.0"],
            ..package("wants@1.0.0", "module.exports = require('tool');")
        },
    ]);
    let own = Registry::start(&[
        package("tool@1.0.0", "module.exports = 'own 1.0.0';"),
        package("tool@1.1.0", "module.exports = 'own 1.1.0';"),
    ]);
    // `^1.0.0` stands for what asks the named registry.
    for (dependencies, settings, loads, was, becomes) in [
        (r#""tool": "^1.0.0""#, "", "tool", "1.5.0", "1.1.0"),
        (
            r#""tool": "catalog:""#,
            "catalog:\n  tool: ^1.0.0",
            "tool",
            "1.5.0",
            "1.1.0",
        ),
        (
            r#""tool": "1.x""#,
            "overrides:\n  app>tool: ^1.0.0",
            "tool",
            "1.5.0",
            "1.1.0",
        ),
        (
            r#""wants": "1.0.0""#,
            "overrides:\n  wants>tool: ^1.0.0",
            "wants",
            "1.5.0",
            "1.1.0",
        ),
        (
            r#""tool": "^1.0.0", "wants": "1.0.0""#,
            "",
            "tool",
            "1.5.0",
            "1.1.0",
        ),
        (
            r#""tool": "^1.0.0""#,
            "lockfileIncludeTarballUrl: true",
            "tool",
            "1.5.0",
            "1.1.0",
        ),
        // The same version in both, so that only the checksum differs.
        (r#""tool": "^1.0.0 <1.1.0""#, "", "tool", "1.0.0", "1.0.0"),
    ] {
        let project = public.project();
        let write = |range: &str| {
            let manifest = format!(
                r#"{{ "name": "app", "version": "1.0.0", "packageManager": "pnpm@11.29.1", "dependencies": {{ "before": "1.0.0", {dependencies} }} }}"#
            );
            project.write("package.json", &manifest.replace("^1.0.0", range));
            let yaml = format!("namedRegistries:\n  work: {}\n{settings}\n", own.url);
            project.write("pnpm-workspace.yaml", &yaml.replace("^1.0.0", range));
        };
        write("^1.0.0");
        project.nub(&["install"]);
        assert_eq!(project.load(loads), format!("public {was}"), "{settings:?}");
        let lockfile = project.dir.join("pnpm-lock.yaml");
        let wrong = std::fs::read_to_string(&lockfile).unwrap();
        let wrong = wrong.replace("^1.0.0", "work:^1.0.0");
        write("work:^1.0.0");
        project.write("pnpm-lock.yaml", &wrong);
        let refused = project.nub_fails(&["install", "--frozen-lockfile"]);
        for part in [&format!("tool@{was}"), own.url.trim_end_matches('/')] {
            assert!(refused.contains(part), "{settings:?}:\n{refused}");
        }

        let own = format!("own {becomes}");
        for args in [&["remove", "before"][..], &["install"]] {
            write("work:^1.0.0");
            project.write("pnpm-lock.yaml", &wrong);
            let warned = project.nub_outside_ci(args).contains("WRONG_REGISTRY");
            assert!(warned, "{settings:?}, {args:?}");
            assert_eq!(project.load(loads), own, "{settings:?}, {args:?}");
            if dependencies.contains("tool") && dependencies.contains("wants") {
                assert_eq!(project.load("wants"), "public 1.5.0", "{args:?}");
            }
        }
        let right = std::fs::read_to_string(&lockfile).unwrap();
        for args in [&["install", "--frozen-lockfile"][..], &["install"]] {
            std::fs::remove_dir_all(project.dir.join("node_modules")).unwrap();
            let warned = project.nub_outside_ci(args).contains("WRONG_REGISTRY");
            assert!(!warned, "{settings:?}, {args:?}");
            assert_eq!(project.load(loads), own, "{settings:?}, {args:?}");
        }
        let after = std::fs::read_to_string(&lockfile).unwrap();
        assert_eq!(after, right, "{settings:?}");
    }
}

#[test]
fn a_dependency_moved_to_a_named_registry_leaves_its_locked_package() {
    let package = |spec, source| Package {
        spec,
        source,
        ..Default::default()
    };
    let public = Registry::start(&[package("tool@1.0.0", "module.exports = 'public';")]);
    let own = Registry::start(&[package("tool@1.0.0", "module.exports = 'own';")]);
    let project = public.project();
    let yaml = format!("namedRegistries:\n  work: {}\n", own.url);
    project.write("pnpm-workspace.yaml", &yaml);
    for (spec, gets) in [("^1.0.0", "public"), ("work:^1.0.0", "own")] {
        let manifest = json!({ "name": "app", "packageManager": "pnpm@11.29.1",
            "dependencies": { "tool": spec } });
        project.write("package.json", &manifest.to_string());
        project.nub_outside_ci(&["install"]);
        assert_eq!(project.load("tool"), gets, "{spec}");
    }
}

/// A registry that serves the packages of another one can leave that one's
/// addresses in them. Its package is right, with or without the address that
/// 0.11.6 left out.
#[test]
fn a_named_registry_may_hand_out_the_default_registrys_addresses() {
    let package = |spec| Package {
        spec,
        ..Default::default()
    };
    let public = Registry::start(&[package("tool@1.0.0"), package("other@1.0.0")]);
    let project = public.project();
    let manifest = json!({ "name": "app", "packageManager": "pnpm@11.29.1",
        "dependencies": { "other": "1.0.0", "tool": "mirror:^1.0.0" } });
    project.write("package.json", &manifest.to_string());
    let mirror = public.url.replace("127.0.0.1", "localhost");
    let yaml = format!("namedRegistries:\n  mirror: {mirror}\n");
    project.write("pnpm-workspace.yaml", &yaml);
    project.nub(&["install"]);
    let lockfile = std::fs::read_to_string(project.dir.join("pnpm-lock.yaml")).unwrap();
    let (before, address) = lockfile.split_once(", tarball: ").expect(&lockfile);
    let (_, after) = address.split_once('}').unwrap();
    for lockfile in [&lockfile, &format!("{before}}}{after}")] {
        project.write("pnpm-lock.yaml", lockfile);
        std::fs::remove_dir_all(project.dir.join("node_modules")).unwrap();
        project.nub(&["install", "--frozen-lockfile"]);
        assert!(project.dir.join("node_modules/tool/index.js").exists());
    }

    // The next change of the file still has the address, even on npm's own host, where
    // the package's name and version tell a plain key's.
    let (address, _) = address.split_once('}').unwrap();
    let on_npm = "https://registry.npmjs.org/tool/-/tool-1.0.0.tgz";
    project.write("pnpm-lock.yaml", &lockfile.replace(address, on_npm));
    project.nub_outside_ci(&["remove", "other", "--offline"]);
    let after = project.read("pnpm-lock.yaml");
    assert!(!after.contains("other"), "{after}");
    assert!(after.contains(&format!(", tarball: {on_npm}}}")), "{after}");
}

/// A project's `tool` from its own registry, a second one from another registry, and
/// what a public package wants under that name. pnpm keeps them apart from 11.20 on.
/// Its older lockfile can't, so there the named registry's package stands for all.
#[test]
fn one_name_and_version_can_come_from_three_registries() {
    let package = |spec, source| Package {
        spec,
        source,
        ..Default::default()
    };
    let tool = |source| package("tool@1.0.0", source);
    let public = Registry::start(&[
        tool("module.exports = 'public';"),
        // The version that another registry gave comes before a newer one.
        package("leaf@1.0.0", "module.exports = 'public';"),
        package("leaf@1.5.0", "module.exports = 'public 1.5.0';"),
        Package {
            dependencies: &["leaf@^1.0.0"],
            ..package("over@1.0.0", "module.exports = require('leaf');")
        },
        Package {
            spec: "wants@1.0.0",
            dependencies: &["tool@^1.0.0"],
            source: "module.exports = require('tool');",
            ..Default::default()
        },
        Package {
            spec: "page@1.0.0",
            peers: &["tool@^1.0.0"],
            source: "module.exports = require('tool');",
            ..Default::default()
        },
    ]);
    let work = Registry::start(&[
        tool("module.exports = 'work';"),
        package("leaf@1.0.0", "module.exports = 'work';"),
    ]);
    let other = Registry::start(&[tool("module.exports = 'other';")]);
    let all = [
        ("tool", "work:^1.0.0"),
        ("second", "other:tool@^1.0.0"),
        ("wants", "1.0.0"),
        ("page", "1.0.0"),
        ("leaf", "work:1.0.0"),
        ("over", "1.0.0"),
    ];
    let apart = ["work", "other", "public", "work", "work", "public"];
    let merged = ["work", "work", "work", "work"];
    for (manager, dependencies, linker, gets) in [
        ("pnpm@11.20.0", &all[..], "isolated", &apart[..]),
        ("pnpm@12.30.1", &all, "isolated", &apart),
        ("pnpm@12.30.1", &all, "hoisted", &apart),
        (
            "pnpm@11.15.0",
            &[all[0], all[2], all[3]],
            "isolated",
            &merged[..3],
        ),
        ("pnpm@11.15.0", &all[1..3], "isolated", &["other", "other"]),
    ] {
        let case = format!("{manager}, {linker}, {}", dependencies.len());
        let project = public.project();
        let npmrc = format!("{}node-linker={linker}\n", project.read(".npmrc"));
        project.write(".npmrc", &npmrc);
        let manifest = json!({ "name": "app", "packageManager": manager,
            "dependencies": dependencies.iter().copied().collect::<BTreeMap<_, _>>() });
        project.write("package.json", &manifest.to_string());
        let (work, other) = (&work.url, &other.url);
        let yaml = format!("namedRegistries:\n  work: {work}\n  other: {other}\n");
        project.write("pnpm-workspace.yaml", &yaml);
        let loads = || {
            let names = dependencies.iter().map(|(name, _)| project.load(name));
            names.collect::<Vec<_>>()
        };
        let said = project.nub_outside_ci(&["install"]);
        let warns = manager == "pnpm@11.15.0";
        assert_eq!(
            said.contains("WARN_NUB_NAMED_REGISTRIES_MERGED"),
            warns,
            "{case}:\n{said}"
        );
        assert_eq!(loads(), gets, "{case}");
        let lockfile = project.read("pnpm-lock.yaml");

        std::fs::remove_dir_all(project.dir.join("node_modules")).unwrap();
        project.nub(&["install", "--frozen-lockfile"]);
        assert_eq!(loads(), gets, "{case}, frozen");
        std::fs::remove_dir_all(project.dir.join("node_modules")).unwrap();
        project.nub_shared_store(&["install"]);
        assert_eq!(loads(), gets, "{case}, shared store");
        assert_eq!(project.read("pnpm-lock.yaml"), lockfile, "{case}");

        // The lockfile has one of them, and the project gets the others.
        for file in ["node_modules", "pnpm-lock.yaml"].map(|file| project.dir.join(file)) {
            std::fs::remove_dir_all(&file)
                .or_else(|_| std::fs::remove_file(&file))
                .unwrap();
        }
        let (name, spec) = dependencies[0];
        let first = json!({ "name": "app", "packageManager": manager,
            "dependencies": { name: spec } });
        project.write("package.json", &first.to_string());
        project.nub(&["install"]);
        project.write("package.json", &manifest.to_string());
        project.nub_outside_ci(&["install"]);
        assert_eq!(loads(), gets, "{case}, one after another");
        assert_eq!(project.read("pnpm-lock.yaml"), lockfile, "{case}");
    }
}

/// Only a pnpm project can name a registry. Nub could install the lockfile in a project
/// of its own, but the next `nub add` would fail on the range.
#[test]
fn a_switch_from_pnpm_refuses_a_package_of_a_named_registry() {
    let tool = |source| Package {
        spec: "tool@1.0.0",
        source,
        ..Default::default()
    };
    let public = Registry::start(&[
        tool("module.exports = 'public';"),
        Package {
            spec: "wants@1.0.0",
            dependencies: &["tool@^1.0.0"],
            ..Default::default()
        },
        Package {
            spec: "asks@1.0.0",
            dependencies: &["tool@work:^1.0.0"],
            ..Default::default()
        },
    ]);
    let own = Registry::start(&[tool("module.exports = 'own';")]);
    let targets = ["npm@11.21.3", "bun@1.3.0", "yarn@1.22.22", "nub"];
    let per_project = "sharedWorkspaceLockfile: false\n";
    for (what, dependencies, yaml, lockfile) in [
        ("a range", json!({ "tool": "work:^1.0.0" }), "", None),
        (
            "a catalog",
            json!({ "tool": "catalog:" }),
            "catalog: { tool: 'work:^1.0.0' }\n",
            None,
        ),
        ("a range", json!({ "tool": "work:^1.0.0" }), "", Some(".")),
        (
            "an override",
            json!({ "wants": "1.0.0" }),
            "overrides: { tool: 'work:^1.0.0' }\n",
            Some("."),
        ),
        (
            "a package",
            json!({ "asks": "1.0.0" }),
            per_project,
            Some("a"),
        ),
    ] {
        let project = public.project();
        let root = json!({ "name": "root", "packageManager": "pnpm@11.29.1" });
        let member = json!({ "name": "a", "dependencies": dependencies });
        project.write("package.json", &root.to_string());
        project.write("a/package.json", &member.to_string());
        let named = format!(
            "packages: [a]\nnamedRegistries:\n  work: {}\n{yaml}",
            own.url
        );
        project.write("pnpm-workspace.yaml", &named);
        if let Some(dir) = lockfile {
            project.nub(&["install", "--lockfile-only"]);
            let lockfile = project.read(&format!("{dir}/pnpm-lock.yaml"));
            assert!(lockfile.contains("tool@work:1.0.0"), "{what}:\n{lockfile}");
        }
        let files = || {
            let dirs = [project.dir.clone(), project.dir.join("a")];
            let entries = dirs.iter().flat_map(|dir| std::fs::read_dir(dir).unwrap());
            let paths = entries.map(|entry| entry.unwrap().path());
            let files = paths.filter(|path| path.is_file());
            files
                .map(|path| (path.clone(), std::fs::read_to_string(path).unwrap()))
                .collect::<BTreeMap<_, _>>()
        };
        let before = files();
        for target in targets {
            let case = format!("{what}, {lockfile:?}, {target}");
            let said = one_line(&project.nub_fails(&["pm", "use", target]));
            assert!(said.contains("`tool` from `work`"), "{case}:\n{said}");
            assert!(
                said.contains("the address of the archive"),
                "{case}:\n{said}"
            );
            assert_eq!(files(), before, "{case}");
        }
    }

    // The way out that the message names first.
    let project = public.project();
    let address = format!("{}tool/-/tool-1.0.0.tgz", own.url);
    let manifest = json!({ "name": "app", "packageManager": "pnpm@11.29.1",
        "dependencies": { "tool": address } });
    project.write("package.json", &manifest.to_string());
    let yaml = format!("namedRegistries:\n  work: {}\n", own.url);
    project.write("pnpm-workspace.yaml", &yaml);
    project.nub(&["install"]);
    project.nub_outside_ci(&["pm", "use", "nub"]);
    project.nub_outside_ci(&["add", "wants@1.0.0"]);
    assert_eq!(project.load("tool"), "own");
}

/// pnpm sends a scope where its yaml says, whatever `.npmrc` has for it. The others don't
/// read the yaml.
#[test]
fn a_scope_keeps_its_registry_in_a_switch_from_pnpm() {
    let package = |spec, source| Package {
        spec,
        source,
        ..Default::default()
    };
    let both = ["@own/lib@1.0.0", "@own/later@1.0.0"];
    let managers = ["npm@11.21.3", "bun@1.3.0", "yarn@1.22.22"].map(|spec| Package {
        runs: true,
        ..package(spec, "")
    });
    let packages = both.map(|spec| package(spec, "module.exports = 'public';"));
    let public = Registry::start(&[&packages[..], &managers].concat());
    let own = Registry::start(&both.map(|spec| package(spec, "module.exports = 'own';")));
    let map = format!("'@own': {}", own.url);
    let entry = format!("{}: {{ scopes: ['@own'] }}", own.url);
    for (target, registries) in [
        ("nub", &map),
        ("nub", &entry),
        ("npm@11.21.3", &map),
        ("npm@11.21.3", &entry),
        ("bun@1.3.0", &map),
        ("yarn@1.22.22", &map),
    ] {
        let case = format!("{target}, {registries}");
        let project = public.project();
        let manifest = json!({ "name": "app", "packageManager": "pnpm@11.29.1",
            "dependencies": { "@own/lib": "1.0.0" } });
        project.write("package.json", &manifest.to_string());
        let npmrc = project.read(".npmrc");
        let scope = |url: &str| format!("# ours\n@own:registry={url}\n");
        project.write(".npmrc", &format!("{}{npmrc}", scope(&public.url)));
        let yaml = format!("registries:\n  {registries}\n");
        project.write("pnpm-workspace.yaml", &yaml);
        project.nub(&["install"]);
        assert_eq!(project.load("@own/lib"), "own", "{case}");

        project.nub_outside_ci(&["pm", "use", target]);
        let expected = format!("{}{npmrc}", scope(&own.url));
        assert_eq!(project.read(".npmrc"), expected, "{case}");
        // Nub doesn't write the lockfile of Yarn 1.
        if target.starts_with("yarn") {
            continue;
        }
        project.nub_outside_ci(&["add", "@own/later@1.0.0"]);
        for name in ["@own/lib", "@own/later"] {
            assert_eq!(project.load(name), "own", "{case}: {name}");
        }
    }
}

/// pnpm 11.23 took `namedRegistries` into `registries`, where a registry has its
/// name beside the scopes that go to it.
#[test]
fn a_registry_can_get_its_name_from_its_entry() {
    let package = |spec, source| Package {
        spec,
        source,
        ..Default::default()
    };
    let public = Registry::start(&[package("tool@1.0.0", "module.exports = 'public';")]);
    let own = Registry::start(&[
        package("tool@1.0.0", "module.exports = 'own';"),
        package("@own/lib@1.0.0", "module.exports = 'own';"),
    ]);
    let project = public.project();
    let manifest = json!({ "name": "app", "packageManager": "pnpm@11.29.1",
        "dependencies": { "tool": "work:^1.0.0", "@own/lib": "^1.0.0", "public": "npm:tool@^1.0.0" } });
    project.write("package.json", &manifest.to_string());
    let yaml = format!(
        "registries:\n  {}: {{ prefix: work, scopes: ['@own'] }}\n",
        own.url
    );
    project.write("pnpm-workspace.yaml", &yaml);
    project.nub(&["install"]);
    for (name, gets) in [("tool", "own"), ("@own/lib", "own"), ("public", "public")] {
        assert_eq!(project.load(name), gets, "{name}");
    }
    let lockfile = project.read("pnpm-lock.yaml");
    for key in [
        "\n  tool@work:1.0.0:",
        "\n  tool@1.0.0:",
        "\n  '@own/lib@work:1.0.0':",
    ] {
        assert!(lockfile.contains(key), "{key}\n{lockfile}");
    }
    assert!(!lockfile.contains("/tool/-/"), "{lockfile}");
}

/// pnpm 11.28.9 and 12.16 name a registry in a key by its address: with the first name
/// that the project has for it, whichever a dependency says, also for a scope that
/// `.npmrc` sends there. The default registry has none. A resolve keeps such keys, and
/// spells those of an older pnpm that way too, with the versions they have.
#[test]
fn a_key_has_one_name_for_a_registry() {
    let package = |spec| Package {
        spec,
        source: "module.exports = 'public';",
        ..Default::default()
    };
    let public = Registry::start(&[
        package("later@1.0.0"),
        package("other@1.0.0"),
        package("other@1.1.0"),
        Package {
            peers: &["@own/lib@^1.0.0"],
            source: "module.exports = require('@own/lib');",
            ..package("page@1.0.0")
        },
    ]);
    let own = Registry::start(&["@own/lib@1.0.0", "@own/lib@1.1.0"].map(|spec| Package {
        source: "module.exports = 'own';",
        ..package(spec)
    }));
    let keys = |project: &Project| {
        let lockfile = project.read("pnpm-lock.yaml");
        let (_, snapshots) = lockfile.split_once("\nsnapshots:\n").unwrap();
        let keys = snapshots.lines().filter(|line| {
            line.starts_with("  ") && !line.starts_with("   ") && !line.contains("later")
        });
        let keys = keys.map(|line| {
            line.trim()
                .trim_end_matches(" {}")
                .trim_matches([':', '\''])
        });
        keys.map(|key| key.trim_end_matches('\'').to_string())
            .collect::<Vec<_>>()
    };
    let start = |manager: &str, lib: &str| {
        let project = public.project();
        let npmrc = format!("{}\n@own:registry={}\n", project.read(".npmrc"), own.url);
        project.write(".npmrc", &npmrc);
        let yaml = format!(
            "namedRegistries:\n  zed: {0}\n  work: {0}\n  main: {1}\n",
            own.url, public.url
        );
        project.write("pnpm-workspace.yaml", &yaml);
        let manifest = json!({ "name": "app", "packageManager": manager, "dependencies": {
            "@own/lib": lib, "mine": format!("zed:@own/lib@{lib}"),
            "other": format!("main:{lib}"), "page": "1.0.0",
        } });
        project.write("package.json", &manifest.to_string());
        project
    };
    let by_address = |lib: &str| {
        [
            format!("@own/lib@work:{lib}"),
            format!("other@{lib}"),
            format!("page@1.0.0(@own/lib@work:{lib})"),
        ]
    };
    let as_asked = |lib: &str| {
        [
            format!("@own/lib@{lib}"),
            format!("@own/lib@zed:{lib}"),
            format!("other@main:{lib}"),
            format!("page@1.0.0(@own/lib@{lib})"),
        ]
    };
    let gets_own = |project: &Project, case: &str| {
        for name in ["@own/lib", "mine", "page"] {
            assert_eq!(project.load(name), "own", "{case}, {name}");
        }
    };
    for (manager, is_by_address) in [
        ("pnpm@11.28.8", false),
        ("pnpm@11.28.9", true),
        ("pnpm@11.29.1", true),
        ("pnpm@12.8.0", false),
        ("pnpm@12.30.1", true),
    ] {
        let expected = match is_by_address {
            true => by_address("1.1.0").to_vec(),
            false => as_asked("1.1.0").to_vec(),
        };
        let project = start(manager, "^1.0.0");
        project.nub(&["install"]);
        assert_eq!(keys(&project), expected, "{manager}");
        // The registry has to give the archives only, whichever name is asked.
        let fresh = public.project_at_home(&manager.replace('@', "-"));
        for file in [
            ".npmrc",
            "package.json",
            "pnpm-workspace.yaml",
            "pnpm-lock.yaml",
        ] {
            fresh.write(file, &project.read(file));
        }
        own.asked();
        fresh.nub(&["install", "--frozen-lockfile"]);
        let asked = own.asked();
        let archives_only = asked.iter().all(|path| path.ends_with(".tgz"));
        assert!(archives_only && !asked.is_empty(), "{manager}: {asked:?}");
        gets_own(&fresh, manager);
        project.nub_outside_ci(&["add", "later@1.0.0"]);
        assert_eq!(keys(&project), expected, "{manager}, add");
        gets_own(&project, manager);
    }

    let old = start("pnpm@11.28.8", "1.0.0");
    old.nub(&["install", "--lockfile-only"]);
    let lockfile = old.read("pnpm-lock.yaml");
    let lockfile = lockfile.replace(
        "specifier: 1.0.0\n        version: 1.0.0\n      mine",
        "specifier: ^1.0.0\n        version: 1.0.0\n      mine",
    );
    let lockfile = lockfile.replace("zed:@own/lib@1.0.0", "zed:@own/lib@^1.0.0");
    let lockfile = lockfile.replace("specifier: main:1.0.0", "specifier: main:^1.0.0");
    let project = start("pnpm@11.29.1", "^1.0.0");
    project.write("pnpm-lock.yaml", &lockfile);
    project.nub(&["install", "--frozen-lockfile"]);
    assert_eq!(project.read("pnpm-lock.yaml"), lockfile);
    gets_own(&project, "frozen");
    for spec in ["later@1.0.0", "@own/lib@^1.0.0"] {
        project.nub_outside_ci(&["add", spec]);
        assert_eq!(keys(&project), by_address("1.0.0"), "{spec}");
        gets_own(&project, spec);
    }

    // Without a declared pnpm the keys stay as they are.
    let manifest = project.read("package.json");
    let undeclared = manifest.replace("pnpm@11.29.1", "");
    let undeclared = undeclared.replace("\"packageManager\": \"\",", "");
    assert!(!undeclared.contains("packageManager"), "{undeclared}");
    project.write("package.json", &undeclared);
    for args in [["remove", "later"], ["add", "later@1.0.0"]] {
        project.nub_outside_ci(&args);
        assert_eq!(keys(&project), by_address("1.0.0"), "{args:?}");
    }
}

/// The others read a scope in `.npmrc` as pnpm does, whatever name its registry has.
#[test]
fn a_switch_from_pnpm_converts_a_scope_with_a_named_registry() {
    let package = |spec| Package {
        spec,
        source: "module.exports = 'public';",
        ..Default::default()
    };
    let manager = |spec| Package {
        spec,
        runs: true,
        ..Default::default()
    };
    let public = Registry::start(&[
        package("@own/lib@1.0.0"),
        Package {
            dependencies: &["@own/lib@work:^1.0.0"],
            source: "module.exports = require('@own/lib');",
            ..package("asks@1.0.0")
        },
        manager("npm@11.21.3"),
        manager("bun@1.3.0"),
        manager("yarn@1.22.22"),
    ]);
    let own = Registry::start(&[Package {
        source: "module.exports = 'own';",
        ..package("@own/lib@1.0.0")
    }]);
    let project = |manifest: &str, scope: &str| {
        let project = public.project();
        project.write(".npmrc", &(project.read(".npmrc") + scope));
        let yaml = format!("namedRegistries:\n  work: {}\n", own.url);
        project.write("pnpm-workspace.yaml", &yaml);
        let manifest = manifest.replace("PNPM", "\"packageManager\": \"pnpm@11.29.1\"");
        project.write("package.json", &manifest);
        project.nub(&["install", "--lockfile-only"]);
        project
    };
    let scope = format!("\n@own:registry={}\n", own.url);
    for (target, lockfile) in [
        ("npm@11.21.3", "package-lock.json"),
        ("bun@1.3.0", "bun.lock"),
        ("yarn@1.22.22", "yarn.lock"),
        ("nub", "nub.lock"),
    ] {
        let plain = r#"{ "name": "app", PNPM, "dependencies": { "@own/lib": "^1.0.0" } }"#;
        let plain = project(plain, &scope);
        plain.nub_outside_ci(&["pm", "use", target]);
        let converted = plain.read(lockfile);
        assert!(!converted.contains("work:"), "{target}:\n{converted}");
        if lockfile != "yarn.lock" {
            plain.nub(&["install", "--frozen-lockfile"]);
            assert_eq!(plain.load("@own/lib"), "own", "{target}");
        }
        // Another package's dependency names the registry too.
        for (asked, scope) in [
            (r#""@own/lib": "work:^1.0.0""#, &*scope),
            (r#""asks": "1.0.0""#, ""),
        ] {
            let manifest = format!(r#"{{ "name": "app", PNPM, "dependencies": {{ {asked} }} }}"#);
            let project = project(&manifest, scope);
            let said = one_line(&project.nub_fails(&["pm", "use", target]));
            assert!(
                said.contains("`@own/lib` from `work`"),
                "{target}, {asked}:\n{said}"
            );
            assert!(!project.dir.join(lockfile).exists(), "{target}, {asked}");
        }
    }
}

/// The name of a scope's registry in a key doesn't mean that a dependency asks for that
/// registry.
#[test]
fn a_scope_with_a_named_registry_still_links_a_sibling() {
    let package = |spec| Package {
        spec,
        ..Default::default()
    };
    let public = Registry::start(&[package("later@1.0.0")]);
    let own = Registry::start(&[package("@own/ui@1.0.0")]);
    for manager in ["pnpm@11.29.1", "pnpm@12.30.1"] {
        let project = public.project();
        let npmrc = format!("{}\n@own:registry={}\n", project.read(".npmrc"), own.url);
        project.write(".npmrc", &npmrc);
        let yaml = format!(
            "packages: [ui]\nlinkWorkspacePackages: true\nnamedRegistries:\n  work: {}\n",
            own.url
        );
        project.write("pnpm-workspace.yaml", &yaml);
        let ui = json!({ "name": "@own/ui", "version": "1.0.0" });
        project.write("ui/package.json", &ui.to_string());
        let manifest = json!({ "name": "app", "packageManager": manager,
            "dependencies": { "@own/ui": "^1.0.0" } });
        project.write("package.json", &manifest.to_string());
        project.nub(&["install"]);
        project.nub_outside_ci(&["add", "-w", "later@1.0.0"]);
        let lockfile = project.read("pnpm-lock.yaml");
        assert!(
            lockfile.contains("version: link:ui"),
            "{manager}:\n{lockfile}"
        );
    }
}

/// An override that doesn't apply to a dependency says nothing about its registry,
/// and each project of a workspace gets the package it asks for.
#[test]
fn a_named_registry_answers_for_the_project_that_asks_it() {
    let package = |spec, source| Package {
        spec,
        source,
        ..Default::default()
    };
    let public = Registry::start(&[
        package("before@1.0.0", ""),
        package("tool@1.0.0", "module.exports = 'public';"),
    ]);
    let own = Registry::start(&[package("tool@1.0.0", "module.exports = 'own';")]);
    let third = Registry::start(&[package("tool@1.0.0", "module.exports = 'third';")]);
    for rule in ["other>tool", "tool@2"] {
        let project = public.project();
        let manifest = |name: &str, spec: &str| {
            json!({ "name": name, "version": "1.0.0", "packageManager": "pnpm@11.29.1",
                "dependencies": { "before": "1.0.0", "tool": spec } })
            .to_string()
        };
        project.write("package.json", &manifest("app", "work:^1.0.0"));
        project.write("a/package.json", &manifest("a", "^1.0.0"));
        project.write("b/package.json", &manifest("b", "third:^1.0.0"));
        let yaml = format!(
            "packages: [a, b]\nnamedRegistries:\n  work: {}\n  third: {}\n\
             overrides:\n  {rule}: 1.0.0\n",
            own.url, third.url
        );
        project.write("pnpm-workspace.yaml", &yaml);
        project.nub(&["install"]);
        assert_eq!(project.load("tool"), "own", "{rule}");
        for (member, gets) in [("a", "public"), ("b", "third")] {
            let tool = project.dir.join(member).join("node_modules/tool");
            assert_eq!(project.load(tool.to_str().unwrap()), gets, "{rule}");
        }
    }
}

/// pnpm names the registry in the package's key from 11.20 on, and before that gives
/// the package's address. Nub reads both and writes what the project's pnpm does.
#[test]
fn a_lockfile_names_a_registry_as_the_projects_pnpm_does() {
    let package = |spec| Package {
        spec,
        ..Default::default()
    };
    let public = Registry::start(&[
        package("before@1.0.0"),
        Package {
            peers: &["tool@^1.0.0"],
            source: "module.exports = require('tool');",
            ..package("page@1.0.0")
        },
    ]);
    let own = Registry::start(&[Package {
        source: "module.exports = 'own';",
        ..package("tool@1.1.0")
    }]);
    let project = |manager: Option<&str>| {
        let project = public.project();
        let mut manifest = json!({ "name": "app", "dependencies": {
            "before": "1.0.0", "page": "1.0.0", "renamed": "work:tool@^1.0.0", "tool": "work:^1.0.0",
        } });
        if let Some(manager) = manager {
            manifest["packageManager"] = manager.into();
        }
        project.write("package.json", &manifest.to_string());
        let yaml = format!("namedRegistries:\n  work: {}\n", own.url);
        project.write("pnpm-workspace.yaml", &yaml);
        project
    };
    let by_key = [
        "        version: tool@work:1.1.0\n",
        "        version: work:1.1.0\n",
        "        version: 1.0.0(tool@work:1.1.0)\n",
        "\n  tool@work:1.1.0:\n    resolution: {integrity: ",
        "\n  tool@work:1.1.0: {}\n",
        "\n  page@1.0.0(tool@work:1.1.0):\n    dependencies:\n      tool: work:1.1.0\n",
    ];
    let by_address = by_key.map(|part| part.replace("work:", ""));
    let address = format!("tarball: {}tool/-/tool-1.1.0.tgz}}", own.url);
    let is_by_key = |lockfile: &str| {
        let named = by_key.iter().all(|part| lockfile.contains(part));
        let unnamed = by_address.iter().all(|part| lockfile.contains(part));
        assert!(named != unnamed, "{lockfile}");
        assert_eq!(lockfile.contains(&address), unnamed, "{lockfile}");
        // `page`, whose key has a colon because of its peer.
        let versions = lockfile.matches("\n    version: 1.0.0\n").count();
        assert_eq!(versions, usize::from(named), "{lockfile}");
        named
    };

    let written = |manager| {
        let project = project(manager);
        project.nub(&["install", "--lockfile-only"]);
        project.read("pnpm-lock.yaml")
    };
    let (old, new) = (written(Some("pnpm@11.15.0")), written(Some("pnpm@11.20.0")));
    assert!(!is_by_key(&old) && is_by_key(&new));
    for (manager, writes_key) in [
        (Some("pnpm@10.34.4"), false),
        (Some("pnpm@11.29.1"), true),
        (Some("pnpm@12.30.1"), true),
    ] {
        assert_eq!(is_by_key(&written(manager)), writes_key, "{manager:?}");
    }

    // A suffix over the limit is a hash of what the file would say there.
    for (manager, hash) in [
        ("pnpm@11.15.0", "de3fd801570df73d2a6d4e2f992e38ae"),
        ("pnpm@11.29.1", "570fac501f8d10c83aea812c9224f922"),
    ] {
        let project = project(Some(manager));
        let yaml = project.read("pnpm-workspace.yaml") + "peersSuffixMaxLength: 9\n";
        project.write("pnpm-workspace.yaml", &yaml);
        project.nub(&["install", "--lockfile-only"]);
        let lockfile = project.read("pnpm-lock.yaml");
        let page = format!("\n  page@1.0.0({hash}):\n");
        assert!(lockfile.contains(&page), "{manager}:\n{lockfile}");
    }

    // Neither form is a reason to write the file, and the next change of it brings the
    // project's own. Without a declared pnpm, the file says which one reads it.
    for (manager, given, becomes) in [
        (Some("pnpm@11.29.1"), &old, &new),
        (Some("pnpm@12.30.1"), &old, &new),
        (Some("pnpm@11.15.0"), &new, &old),
        (None, &old, &old),
        (None, &new, &new),
    ] {
        let project = project(manager);
        project.write("pnpm-lock.yaml", given);
        for args in [&["install", "--frozen-lockfile"][..], &["install"]] {
            project.nub_outside_ci(args);
            assert_eq!(
                &project.read("pnpm-lock.yaml"),
                given,
                "{manager:?} {args:?}"
            );
            assert_eq!(project.load("page"), "own", "{manager:?} {args:?}");
            assert_eq!(project.load("renamed"), "own", "{manager:?} {args:?}");
        }
        for args in [&["peers", "check"][..], &["list", "--depth", "1", "--json"]] {
            let said = project.nub(args);
            assert!(!said.contains("work:"), "{manager:?} {args:?}:\n{said}");
        }
        project.nub_outside_ci(&["remove", "before"]);
        let after = project.read("pnpm-lock.yaml");
        assert_eq!(is_by_key(&after), is_by_key(becomes), "{manager:?}");
    }
}

/// The key of a package names a registry that only the settings have the address of.
#[test]
fn a_registry_that_a_lockfile_names_has_to_be_declared() {
    let public = Registry::start(&[
        Package {
            spec: "before@1.0.0",
            ..Default::default()
        },
        Package {
            spec: "page@1.0.0",
            peers: &["tool@^1.0.0"],
            source: "module.exports = require('tool');",
            ..Default::default()
        },
        Package {
            spec: "wants@1.0.0",
            dependencies: &["tool@^1.0.0"],
            source: "module.exports = require('tool');",
            ..Default::default()
        },
    ]);
    let own = Registry::start(&[Package {
        spec: "tool@1.0.0",
        source: "module.exports = 'own';",
        ..Default::default()
    }]);
    let project = public.project();
    let declare = |alias: &str, asks: &str| {
        let manifest = json!({ "name": "app", "packageManager": "pnpm@11.29.1",
            "dependencies": { "before": "1.0.0", "page": "1.0.0", "wants": "1.0.0",
                "tool": format!("{asks}:^1.0.0") } });
        project.write("package.json", &manifest.to_string());
        let yaml = format!(
            "namedRegistries:\n  {alias}: {}\noverrides:\n  wants>tool: '{asks}:^1.0.0'\n",
            own.url
        );
        project.write("pnpm-workspace.yaml", &yaml);
    };
    declare("work", "work");
    project.nub(&["install"]);
    let lockfile = project.read("pnpm-lock.yaml");

    // The store has the package, which doesn't say that it's from there.
    declare("own", "work");
    for args in [
        &["install", "--frozen-lockfile"][..],
        &["install", "--no-frozen-lockfile"],
        &["update"],
        &["add", "before@1.0.0"],
    ] {
        std::fs::remove_dir_all(project.dir.join("node_modules")).ok();
        let refused = project.nub_fails(args);
        for part in ["ERR_NUB_MISSING_NAMED_REGISTRY", "`tool`", "`work`"] {
            assert!(refused.contains(part), "{args:?}:\n{refused}");
        }
        assert_eq!(project.read("pnpm-lock.yaml"), lockfile, "{args:?}");
    }
    for args in [&["list"][..], &["why", "tool"]] {
        assert!(project.nub(args).contains("tool"), "{args:?}");
    }

    // Renamed everywhere but in the lockfile.
    declare("own", "own");
    project.nub_fails(&["install", "--frozen-lockfile"]);
    project.nub_outside_ci(&["install"]);
    for name in ["tool", "page", "wants"] {
        assert_eq!(project.load(name), "own", "{name}");
    }
    let renamed = lockfile.replace("work:", "own:");
    assert_eq!(project.read("pnpm-lock.yaml"), renamed);
}

/// pnpm 12 takes a package's name for the configured registry's. One from another
/// registry is approved by its key. A denial by name holds for both.
#[test]
fn a_build_from_a_named_registry_is_approved_as_the_projects_pnpm_does() {
    let addon = Package {
        spec: "addon@1.0.0",
        builds: true,
        ..Default::default()
    };
    let public = Registry::start(&[addon]);
    let own = Registry::start(&[addon]);
    let project = |pnpm: &str, settings: &str| {
        let project = public.project();
        let manifest = json!({ "name": "app", "packageManager": pnpm,
            "dependencies": { "addon": "work:1.0.0", "public": "npm:addon@1.0.0" } });
        project.write("package.json", &manifest.to_string());
        let yaml = format!("namedRegistries:\n  work: {}\n{settings}\n", own.url);
        project.write("pnpm-workspace.yaml", &yaml);
        project
    };
    let built = |project: &Project| {
        ["addon", "public"].map(|name| {
            let package = project.dir.join("node_modules").join(name);
            package.join("built").exists()
        })
    };
    let (pnpm_11, pnpm_12) = ("pnpm@11.29.1", "pnpm@12.30.1");
    let all = "dangerouslyAllowAllBuilds: true\n";
    for (pnpm, settings, builds) in [
        (pnpm_11, "allowBuilds: { addon: true }", [true, true]),
        (pnpm_12, "allowBuilds: { addon: true }", [false, true]),
        (pnpm_11, "allowBuilds: { addon@1.0.0: true }", [true, true]),
        (pnpm_12, "allowBuilds: { addon@1.0.0: true }", [false, true]),
        (
            pnpm_11,
            "allowBuilds: { 'addon@work:1.0.0': true }",
            [false, false],
        ),
        (
            pnpm_12,
            "allowBuilds: { 'addon@work:1.0.0': true }",
            [true, false],
        ),
        (
            pnpm_12,
            "allowBuilds: { 'addon@work:2.0.0': true }",
            [false, false],
        ),
        (
            pnpm_11,
            &format!("{all}allowBuilds: {{ addon: false }}"),
            [false, false],
        ),
        (
            pnpm_12,
            &format!("{all}allowBuilds: {{ addon: false }}"),
            [false, false],
        ),
        (
            pnpm_12,
            &format!("{all}allowBuilds: {{ addon@1.0.0: false }}"),
            [false, false],
        ),
        (
            pnpm_12,
            &format!("{all}allowBuilds: {{ 'addon@work:1.0.0': false }}"),
            [false, true],
        ),
    ] {
        let project = project(pnpm, &format!("strictDepBuilds: false\n{settings}"));
        project.nub(&["install"]);
        assert_eq!(built(&project), builds, "{pnpm}, {settings}");
    }

    for (pnpm, names, writes, builds) in [
        (pnpm_11, &["--all"][..], &["addon: true"][..], [true, true]),
        (
            pnpm_12,
            &["--all"],
            &["addon: true", "addon@work:1.0.0"],
            [true, true],
        ),
        (pnpm_12, &["addon"], &["addon: true"], [false, true]),
        (
            pnpm_12,
            &["addon@work:1.0.0"],
            &["addon@work:1.0.0"],
            [true, false],
        ),
    ] {
        let project = project(pnpm, "strictDepBuilds: false");
        let said = project.nub_outside_ci(&["install"]);
        let key = if pnpm == pnpm_12 {
            "addon@work:1.0.0"
        } else {
            "addon@1.0.0"
        };
        assert!(said.contains(key), "{pnpm}:\n{said}");
        assert_eq!(built(&project), [false, false], "{pnpm}");
        project.nub(&[&["approve-builds"], names].concat());
        let yaml = project.read("pnpm-workspace.yaml");
        let approved = yaml.split_once("allowBuilds:").unwrap().1;
        for key in writes {
            assert!(approved.contains(key), "{pnpm}, {names:?}:\n{yaml}");
        }
        assert_eq!(approved.matches("addon").count(), writes.len(), "{yaml}");
        assert_eq!(built(&project), builds, "{pnpm}, {names:?}");
        std::fs::remove_dir_all(project.dir.join("node_modules")).unwrap();
        project.nub(&["install", "--frozen-lockfile"]);
        assert_eq!(built(&project), builds, "{pnpm}, {names:?}, again");
    }
}

/// `add` gives a bare name the registry that the project or its catalog names.
#[test]
fn an_added_package_comes_from_the_registry_the_project_names() {
    let package = |spec, source| Package {
        spec,
        source,
        ..Default::default()
    };
    let public = Registry::start(&[
        package("tool@1.0.0", "module.exports = 'public 1.0.0';"),
        package("tool@3.0.0", "module.exports = 'public 3.0.0';"),
    ]);
    let own = Registry::start(&[
        package("tool@1.0.0", "module.exports = 'own 1.0.0';"),
        package("tool@2.0.0", "module.exports = 'own 2.0.0';"),
    ]);
    let catalog = "catalog:\n  tool: work:^1.0.0";
    for (has, settings, add, saved, gets) in [
        ("", "", "tool@work:^1.0.0", "work:^1.0.0", "own 1.0.0"),
        ("", "", "tool@work:tool", "work:tool@^2.0.0", "own 2.0.0"),
        ("", "", "work:tool", "work:^2.0.0", "own 2.0.0"),
        ("", "", "work:tool@1.0.0", "work:1.0.0", "own 1.0.0"),
        ("^1.0.0", "", "work:tool@latest", "work:^2.0.0", "own 2.0.0"),
        ("work:~1.0.0", "", "work:tool", "work:^2.0.0", "own 2.0.0"),
        ("", "", "tool@^3.0.0", "^3.0.0", "public 3.0.0"),
        ("work:^1.0.0", "", "tool", "work:^1.0.0", "own 1.0.0"),
        ("catalog:", catalog, "tool", "catalog:", "own 1.0.0"),
        ("", catalog, "tool", "catalog:", "own 1.0.0"),
    ] {
        let project = public.project();
        let mut manifest = json!({ "name": "app", "packageManager": "pnpm@11.29.1",
            "dependencies": {} });
        if !has.is_empty() {
            manifest["dependencies"]["tool"] = has.into();
        }
        project.write("package.json", &manifest.to_string());
        let yaml = format!("namedRegistries:\n  work: {}\n{settings}\n", own.url);
        project.write("pnpm-workspace.yaml", &yaml);
        project.nub(&["add", add]);
        let manifest = std::fs::read_to_string(project.dir.join("package.json")).unwrap();
        let manifest: Value = serde_json::from_str(&manifest).unwrap();
        assert_eq!(manifest["dependencies"]["tool"], saved, "{add} on {has:?}");
        assert_eq!(project.load("tool"), gets, "{add} on {has:?}");
    }
}

/// npm and pnpm leave out an optional package whose `engines.node` the running
/// Node doesn't meet, `engine-strict` or not, and lock it all the same. Bun
/// installs it. A pinned Node that isn't downloaded answers for the running one,
/// so only its version changes between installs, and not its major.
#[test]
fn an_optional_dependency_waits_for_a_node_it_runs_on() {
    let registry = Registry::start(&[
        Package {
            spec: "tool@1.0.0",
            optional: &["binding@1.0.0"],
            source: "try { module.exports = require('binding'); } catch { module.exports = 'no binding'; }",
            ..Default::default()
        },
        Package {
            spec: "binding@1.0.0",
            dependencies: &["leaf@1.0.0"],
            engine: ">=30.2.0",
            source: "module.exports = 'binding ' + require('leaf');",
            ..Default::default()
        },
        Package {
            spec: "leaf@1.0.0",
            source: "module.exports = 'leaf';",
            ..Default::default()
        },
    ]);
    let project = |manager: Option<&str>, strict: bool| {
        let project = registry.project();
        let url = &registry.url;
        project.write(
            ".npmrc",
            &format!("registry={url}\nfetch-retries=0\nengine-strict={strict}\n"),
        );
        let mut manifest = json!({
            "name": "app", "version": "1.0.0", "private": true,
            "dependencies": { "tool": "1.0.0" },
            "optionalDependencies": { "binding": "1.0.0" },
        });
        if let Some(manager) = manager {
            manifest["packageManager"] = manager.into();
        }
        project.write("package.json", &manifest.to_string());
        project
    };
    let run_on = |project: &Project, node: &str| project.write(".node-version", node);
    // What an install by a Nub without this rule left behind.
    let forget_engines = |project: &Project| {
        let states = ["node_modules/.nub-state", "node_modules/.store/.nub-state"];
        let state = states.iter().find(|state| project.dir.join(state).is_dir());
        for file in ["state.json", "fresh.json"] {
            let file = format!("{}/{file}", state.expect("an install state"));
            let text = std::fs::read_to_string(project.dir.join(&file)).unwrap();
            let mut state: Value = serde_json::from_str(&text).unwrap();
            let recorded = state.as_object_mut().unwrap().remove("optional_engines");
            assert_eq!(recorded, Some(json!({ ">=30.2.0": true })), "{file}");
            project.write(&file, &state.to_string());
        }
    };

    for (manager, lockfile) in [
        (None, "nub.lock"),
        (Some("pnpm@10.0.0"), "pnpm-lock.yaml"),
        (Some("npm@10.0.0"), "package-lock.json"),
    ] {
        for shared_store in [false, true] {
            let context = format!("{lockfile}, shared store {shared_store}");
            let project = project(manager, true);
            let nub = |args: &[&str]| match shared_store {
                true => project.nub_shared_store(args),
                false => drop(project.nub(args)),
            };
            let binding = project.dir.join("node_modules/binding");

            run_on(&project, "30.1.0");
            nub(&["install"]);
            assert_eq!(project.load("tool"), "no binding", "{context}");
            assert!(!binding.exists(), "{context}");
            let locked = std::fs::read_to_string(project.dir.join(lockfile)).unwrap();
            assert!(
                locked.contains("binding") && locked.contains(">=30.2.0"),
                "{locked}"
            );

            std::fs::remove_dir_all(project.dir.join("node_modules")).unwrap();
            nub(&["install", "--frozen-lockfile"]);
            assert_eq!(project.load("tool"), "no binding", "{context}, frozen");

            for older_state in [false, true] {
                run_on(&project, "30.2.0");
                nub(&["install"]);
                let context = format!("{context}, older state {older_state}");
                assert_eq!(project.load("tool"), "binding leaf", "{context}");
                assert!(binding.exists(), "{context}");

                run_on(&project, "30.1.0");
                if older_state {
                    forget_engines(&project);
                }
                nub(&["install"]);
                assert_eq!(project.load("tool"), "no binding", "{context}");
                assert!(!binding.exists(), "{context}");
            }
        }
    }

    let project = project(Some("bun@1.2.0"), false);
    run_on(&project, "30.1.0");
    project.nub(&["install"]);
    assert_eq!(project.load("tool"), "binding leaf", "bun.lock");
}

/// A project runs on the Node it pins, so that Node answers for `engines` before
/// it is downloaded too, and not the one on `PATH`. A range names no version
/// until then, so nothing is left out or refused over it.
#[test]
fn engines_are_checked_against_a_pinned_node_that_is_not_here_yet() {
    let registry = Registry::start(&[Package {
        spec: "tool@1.0.0",
        engine: ">=30.2.0",
        source: "module.exports = 'tool';",
        ..Default::default()
    }]);
    let url = &registry.url;
    let npmrc = format!("registry={url}\nfetch-retries=0\nengine-strict=true\n");
    let project = |field: &str| {
        let project = registry.project();
        project.write(".npmrc", &npmrc);
        let mut manifest = json!({ "name": "app", "version": "1.0.0", "private": true });
        manifest[field] = json!({ "tool": "1.0.0" });
        project.write("package.json", &manifest.to_string());
        project
    };

    let required = project("dependencies");
    required.write(".node-version", "30.1.0\n");
    let stderr = required.nub_fails(&["install"]);
    assert!(stderr.contains("got 30.1.0"), "{stderr}");
    for pin in ["30.2.0\n", "30\n"] {
        let project = project("dependencies");
        project.write(".node-version", pin);
        project.nub(&["install"]);
    }

    for pin in ["30.2.0\n", "30\n"] {
        let project = project("optionalDependencies");
        let tool = project.dir.join("node_modules/tool");
        project.write(".node-version", "30.1.0\n");
        project.nub(&["install"]);
        assert!(!tool.exists(), "{pin:?}");
        project.write(".node-version", pin);
        project.nub(&["install"]);
        assert_eq!(project.load("tool"), "tool", "{pin:?}");
    }
}

/// npm and pnpm have `engine-strict`, and Yarn 1 refuses without it. Bun and Yarn 2 and
/// later never compare `engines`, so an `.npmrc` that still sets it stops nothing there.
#[test]
fn engine_strict_stops_an_install_only_where_the_package_manager_would() {
    let spec = "tool@1.0.0";
    let registry = Registry::start(&[Package {
        spec,
        engine: ">=30.2.0",
        source: "module.exports = 'tool';",
        ..Default::default()
    }]);
    for (manager, kind, refused) in [
        ("npm@11.21.3", LockfileKind::Npm, true),
        ("pnpm@10.34.10", LockfileKind::Pnpm, true),
        ("yarn@1.22.22", LockfileKind::Yarn, true),
        ("yarn@4.19.0", LockfileKind::YarnBerry, false),
        ("bun@1.5.0", LockfileKind::Bun, false),
    ] {
        let project = registry.project();
        let npmrc = project.read(".npmrc") + "engine-strict=true\n";
        project.write(".npmrc", &npmrc);
        project.write(".yarnrc.yml", "nodeLinker: node-modules\n");
        project.write(".node-version", "30.1.0\n");
        let manifest = json!({
            "name": "app", "version": "1.0.0", "private": true, "packageManager": manager,
            "dependencies": { "tool": "1.0.0" },
        });
        project.write("package.json", &manifest.to_string());
        if kind != LockfileKind::Bun {
            let lockfile = registry.lockfile(kind, &[spec], &[spec]);
            project.write(kind.filename(), &lockfile);
        }
        for command in ["install", "ci"] {
            let out = project.run(&[command]);
            let stderr = String::from_utf8_lossy(&out.stderr);
            let mismatch = "wanted node >=30.2.0, got 30.1.0";
            assert!(stderr.contains(mismatch), "{manager}, {command}: {stderr}");
            let stopped = stderr.contains("ERR_NUB_UNSUPPORTED_ENGINE");
            assert_eq!(stopped, refused, "{manager}, {command}: {stderr}");
            assert_eq!(
                out.status.success(),
                !refused,
                "{manager}, {command}: {stderr}"
            );
            if !refused {
                assert_eq!(project.load("tool"), "tool", "{manager}, {command}");
            }
        }
    }
}

/// `engines` leave out optional dependencies alone. A local package has no
/// tarball to fetch, so a resolve and a frozen install bring it in differently.
#[test]
fn a_required_local_package_is_installed_whatever_its_engines() {
    let registry = Registry::start(&[Package {
        spec: "leaf@1.0.0",
        ..Default::default()
    }]);
    let project = registry.project();
    let local = r#"{ "name": "local", "version": "1.0.0", "engines": { "node": ">=99" } }"#;
    std::fs::create_dir(project.dir.join("local")).unwrap();
    project.write("local/package.json", local);
    project.write("local/index.js", "module.exports = 'local';");
    let depend = |dependencies: Value| {
        let manifest = json!({
            "name": "app", "version": "1.0.0", "private": true,
            "packageManager": "pnpm@10.34.10", "dependencies": dependencies,
        });
        project.write("package.json", &manifest.to_string());
    };

    depend(json!({ "local": "file:./local" }));
    project.nub(&["install"]);
    assert_eq!(project.load("local"), "local");
    depend(json!({ "local": "file:./local", "leaf": "1.0.0" }));
    project.nub(&["install", "--no-frozen-lockfile"]);
    assert_eq!(project.load("local"), "local", "after an unrelated edit");
    std::fs::remove_dir_all(project.dir.join("node_modules")).unwrap();
    project.nub(&["install", "--frozen-lockfile"]);
    assert_eq!(project.load("local"), "local", "from the lockfile");
}

/// pnpm 11 reads both settings from this file alone.
#[test]
fn engine_strict_is_read_from_the_workspace_yaml() {
    let registry = Registry::start(&[Package {
        spec: "tool@1.0.0",
        engine: ">=30.2.0",
        ..Default::default()
    }]);
    for manager in ["pnpm@10.34.10", "pnpm@11.29.1"] {
        let project = registry.project();
        let manifest = json!({
            "name": "app", "version": "1.0.0", "private": true, "packageManager": manager,
            "dependencies": { "tool": "1.0.0" },
        });
        project.write("package.json", &manifest.to_string());
        let run_on = |node: &str| {
            let yaml = format!("engineStrict: true\nnodeVersion: {node}\n");
            project.write("pnpm-workspace.yaml", &yaml);
        };
        run_on("30.1.0");
        let stderr = project.nub_fails(&["install"]);
        assert!(
            stderr.contains("ERR_NUB_UNSUPPORTED_ENGINE"),
            "{manager}: {stderr}"
        );
        assert!(stderr.contains("got 30.1.0"), "{manager}: {stderr}");
        run_on("30.2.0");
        project.nub(&["install"]);
    }
}

/// `cache` and the store's lookups find what an install has written.
#[test]
fn what_an_install_stored_is_found_by_the_commands_that_look_it_up() {
    let registry = Registry::start(&["dep@1.0.0", "@acme/dep@1.0.0"].map(|spec| Package {
        spec,
        source: "module.exports = 'stored';",
        ..Default::default()
    }));
    let project = registry.project();
    project.write(
        "package.json",
        r#"{ "name": "app", "dependencies": { "dep": "1.0.0", "@acme/dep": "1.0.0" } }"#,
    );
    // With this the install asks for the short metadata, and `view` for the whole.
    let npmrc = project.read(".npmrc") + "registry-supports-time-field=true\n";
    project.write(".npmrc", &npmrc);
    project.nub_outside_ci(&["install"]);

    assert_eq!(project.nub(&["cache", "list"]), "@acme/dep\ndep\n");
    assert_eq!(project.nub(&["cache", "list", "@acme/*"]), "@acme/dep\n");
    project.nub(&["view", "dep"]);
    let cached = project.nub(&["cache", "view", "dep", "--json"]);
    let cached: BTreeMap<PathBuf, Value> = serde_json::from_str(&cached).unwrap();
    assert_eq!(cached.len(), 2, "{cached:?}");
    for (file, entry) in cached {
        assert!(file.is_file(), "{}", file.display());
        assert_eq!(entry["packument"]["name"], "dep", "{entry}");
    }
    project.nub(&["cache", "delete", "@acme/*"]);
    assert_eq!(project.nub(&["cache", "list"]), "dep\n");

    let index: Value = serde_json::from_str(&project.nub(&["cat-index", "dep@1.0.0"])).unwrap();
    let hash = index["index.js"]["hex_hash"].as_str().unwrap();
    let file = project.nub(&["cat-file", hash]);
    assert!(file.contains("'stored'"), "{file}");
    let packages = project.nub(&["find-hash", hash]);
    assert!(packages.contains("dep@1.0.0\tindex.js"), "{packages}");
    for command in ["cat-file", "find-hash"] {
        let error = project.nub_fails(&[command, "sha512-AAAA"]);
        assert!(error.contains("nub cat-index"), "{command}: {error}");
    }
}

/// pnpm 12's `write: false` reads the cache and leaves nothing in it.
#[test]
fn a_side_effects_cache_that_is_not_written_saves_no_build() {
    for (saves, yaml) in [
        (true, "sideEffectsCache: true\n"),
        (false, "sideEffectsCache:\n  read: true\n  write: false\n"),
    ] {
        let registry = Registry::start(&[Package {
            spec: "addon@1.0.0",
            postinstall: "require('fs').appendFileSync(process.env.BUILDS, 'built ');",
            ..Default::default()
        }]);
        let log = registry.root.join("builds.log");
        let project = registry.project();
        project.write("package.json", APP_WITH_ADDON);
        project.write(
            "pnpm-workspace.yaml",
            &format!("allowBuilds:\n  addon: true\n{yaml}"),
        );
        for _ in 0..2 {
            let _ = std::fs::remove_dir_all(project.dir.join("node_modules"));
            let install = project
                .command(&["install"])
                .env("CI", "true")
                .env("BUILDS", &log)
                .output()
                .unwrap();
            let stderr = String::from_utf8_lossy(&install.stderr);
            assert!(install.status.success(), "{stderr}");
        }
        let builds = if saves { "built " } else { "built built " };
        assert_eq!(std::fs::read_to_string(&log).unwrap(), builds, "{yaml}");
    }
}

/// The lockfile records the pnpmfile's checksum, so an install takes one that any
/// command wrote as made with its hooks.
#[test]
fn every_command_that_rewrites_the_lockfile_runs_the_pnpmfiles_hooks() {
    let registry = Registry::start(&[
        Package {
            spec: "dep@1.0.0",
            vulnerable: "<1.1.0",
            ..Default::default()
        },
        Package {
            spec: "dep@1.1.0",
            ..Default::default()
        },
        Package {
            spec: "hooked@1.0.0",
            ..Default::default()
        },
    ]);
    let project = registry.project();
    let manifest = json!({ "name": "app", "version": "1.0.0", "packageManager": "pnpm@11.0.0",
        "dependencies": { "dep": "1.0.0" } });
    project.write("package.json", &manifest.to_string());
    project.write(
        ".pnpmfile.cjs",
        "module.exports = { hooks: { readPackage(pkg) {
          if (pkg.name === 'app') pkg.dependencies.hooked = '1.0.0'
          return pkg
        } } }\n",
    );
    project.nub(&["install", "--lockfile-only"]);
    for args in [
        &["dedupe", "--check"][..],
        &["audit", "--fix=update"],
        &["update"],
    ] {
        project.nub(args);
        let lockfile = std::fs::read_to_string(project.dir.join("pnpm-lock.yaml")).unwrap();
        assert!(lockfile.contains("hooked@1.0.0"), "{args:?}:\n{lockfile}");
    }
    project.nub(&["install", "--frozen-lockfile"]);
}

/// `pnpm-workspace.yaml` sits at the workspace root alone, and what it says
/// holds for a command in a member too.
#[test]
fn a_command_in_a_member_follows_the_workspace_yaml() {
    let registry = Registry::start(&[
        Package {
            spec: "leaf@1.0.0",
            ..Default::default()
        },
        Package {
            spec: "other@1.0.0",
            ..Default::default()
        },
    ]);
    let project = registry.project();
    project.write(
        "package.json",
        r#"{"name":"root","version":"1.0.0","private":true,"packageManager":"pnpm@11.29.1"}"#,
    );
    project.write(
        "pnpm-workspace.yaml",
        "packages: [packages/*]\nsaveExact: true\n",
    );
    let member = project.dir.join("packages/app");
    std::fs::create_dir_all(&member).unwrap();
    std::fs::write(
        member.join("package.json"),
        r#"{"name":"app","version":"1.0.0"}"#,
    )
    .unwrap();
    let add = |name: &str| {
        project
            .command(&["add", name])
            .current_dir(&member)
            .env("CI", "true")
            .output()
            .expect("spawn nub")
    };
    let added = add("leaf");
    let stderr = String::from_utf8_lossy(&added.stderr);
    assert!(added.status.success(), "{stderr}");
    let saved = || -> Value {
        serde_json::from_str(&std::fs::read_to_string(member.join("package.json")).unwrap())
            .unwrap()
    };
    assert_eq!(saved()["dependencies"], json!({ "leaf": "1.0.0" }));

    // The registry's releases are from 2020, so only a window that long, read
    // from the root, turns one down.
    project.write(
        "pnpm-workspace.yaml",
        "packages: [packages/*]\nminimumReleaseAge: 52560000\nminimumReleaseAgeStrict: true\n",
    );
    let added = add("other");
    assert!(!added.status.success(), "a release too new was added");
    assert_eq!(saved()["dependencies"], json!({ "leaf": "1.0.0" }));
}

/// `catalogPrune` drops what nothing refers to. An override's value and a peer
/// refer to an entry without a project taking its range from it, and the next
/// install fails when the entry is gone.
#[test]
fn catalog_prune_keeps_what_an_override_or_a_peer_refers_to() {
    let registry = Registry::start(
        &["ranged@1.0.0", "over@1.0.0", "peer@1.0.0", "stale@1.0.0"].map(|spec| Package {
            spec,
            ..Default::default()
        }),
    );
    let project = registry.project();
    project.write(
        "package.json",
        &json!({
            "name": "app", "version": "1.0.0", "private": true,
            "packageManager": "pnpm@11.29.1",
            "dependencies": { "ranged": "catalog:tools", "over": "^1.0.0" },
            "peerDependencies": { "peer": "catalog:" },
        })
        .to_string(),
    );
    let settings = |stale: &str| {
        format!(
            "catalogPrune: true\ncatalog:\n  over: 1.0.0\n  peer: ^1.0.0\n{stale}catalogs:\n  tools:\n    ranged: 1.0.0\n    over: 1.0.0\noverrides:\n  over@^1: 'catalog:'\n"
        )
    };
    project.write("pnpm-workspace.yaml", &settings("  stale: 1.0.0\n"));
    project.nub(&["install", "--no-frozen-lockfile"]);
    let left = std::fs::read_to_string(project.dir.join("pnpm-workspace.yaml")).unwrap();
    assert_eq!(left, settings(""));
    project.nub(&["install", "--frozen-lockfile"]);
}

/// Yarn keys a package by the range of its catalog entry and never by the
/// `catalog:` reference. A frozen install finds it by that, in the Yarn project
/// and after a switch, and gets the locked version. Bun records an entry that
/// nothing uses as well.
#[test]
fn a_yarn_lockfile_keeps_the_versions_of_its_catalogs() {
    let specs = ["bun@1.3.0", "pnpm@10.34.9", "lib@1.0.0", "lib@1.1.0"];
    let registry = Registry::start(&specs.map(|spec| Package {
        spec,
        source: "module.exports = require('./package.json').version;",
        runs: true,
        ..Default::default()
    }));
    let lockfile = registry
        .lockfile(LockfileKind::YarnBerry, &[], &["lib@1.0.0"])
        .replace("\"lib@npm:1.0.0\":", "\"lib@npm:^1.0.0\":");
    let manifest = json!({
        "name": "app", "version": "1.0.0", "private": true,
        "packageManager": "yarn@4.10.0",
        "dependencies": { "lib": "catalog:old" },
    });
    for target in ["yarn", "nub", "pnpm@10.34.9", "bun@1.3.0"] {
        let project = registry.project();
        project.write("package.json", &manifest.to_string());
        project.write("yarn.lock", &lockfile);
        let yarnrc = "nodeLinker: node-modules\ncatalog:\n  lib: ^2.0.0\ncatalogs:\n  old:\n    lib: ^1.0.0\n";
        project.write(".yarnrc.yml", yarnrc);
        if target != "yarn" {
            project.nub(&["pm", "use", target]);
        }
        if target.starts_with("bun") {
            let written = std::fs::read_to_string(project.dir.join("bun.lock")).unwrap();
            assert!(written.contains("\"lib\": \"^2.0.0\""), "{written}");
        }
        project.nub(&["install", "--frozen-lockfile"]);
        assert_eq!(project.load("lib"), "1.0.0", "{target}");
    }
}

/// Yarn keeps `catalog:` and `catalog:default` apart, and Nub takes each range from
/// its own. Everywhere else the two are one catalog, so with two ranges for a
/// package the project can't move to another package manager or its lockfile.
#[test]
fn a_yarn_project_keeps_its_two_default_catalogs_apart() {
    let specs = ["lib@1.0.0", "lib@2.0.0"];
    let registry = Registry::start(&specs.map(|spec| Package {
        spec,
        source: "module.exports = require('./package.json').version;",
        ..Default::default()
    }));
    let lockfile = registry
        .lockfile(LockfileKind::YarnBerry, &[], &specs)
        .replace("\"lib@npm:1.0.0\":", "\"lib@npm:^1.0.0\":")
        .replace("\"lib@npm:2.0.0\":", "\"lib@npm:^2.0.0\":");
    let manifest = |name: &str, spec: &str| {
        json!({
            "name": name, "version": "1.0.0", "scripts": { "show": "echo ran" },
            "dependencies": { "lib": spec },
        })
    };
    let mut root = manifest("app", "catalog:");
    root["packageManager"] = "yarn@4.10.0".into();
    root["workspaces"] = json!(["packages/*"]);
    let yarnrc = "nodeLinker: node-modules\ncatalog:\n  lib: ^2.0.0\ncatalogs:\n  default:\n    lib: ^1.0.0\n";
    let files = [
        ("package.json", root.to_string()),
        (
            "packages/a/package.json",
            manifest("a", "catalog:default").to_string(),
        ),
        ("yarn.lock", lockfile),
        (".yarnrc.yml", yarnrc.to_string()),
    ];
    let project = registry.project();
    for (name, text) in &files {
        project.write(name, text);
    }
    for args in [&["install"][..], &["install", "--frozen-lockfile"], &["ci"]] {
        project.nub(args);
        assert_eq!(project.load("lib"), "2.0.0", "{args:?}");
        assert_eq!(project.member("a").load("lib"), "1.0.0", "{args:?}");
    }
    for (packed, name, range) in [
        (&project, "app", "^2.0.0"),
        (&project.member("a"), "a", "^1.0.0"),
    ] {
        packed.nub(&["pack"]);
        let out = scratch::command("tar")
            .args([
                "-xzOf",
                &format!("{name}-1.0.0.tgz"),
                "package/package.json",
            ])
            .current_dir(&packed.dir)
            .output()
            .expect("spawn tar");
        let manifest: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(manifest["dependencies"], json!({ "lib": range }), "{name}");
    }

    project.write("pnpm-lock.yaml", "lockfileVersion: '9.0'\n");
    for args in [
        &["pm", "use", "nub"][..],
        &["pm", "use", "bun"],
        &["pm", "use", "pnpm"],
        &["import", "--force"],
    ] {
        let told = project.nub_fails(args);
        assert!(told.contains("gives lib two ranges"), "{args:?}: {told}");
    }
    assert_eq!(project.read("pnpm-lock.yaml"), "lockfileVersion: '9.0'\n");
    for (name, text) in &files {
        assert_eq!(project.read(name), *text, "{name}");
    }

    // One of the two can name a project of the workspace.
    let yarnrc = "catalog:\n  lib: workspace:*\ncatalogs:\n  default:\n    lib: ^2.0.0\n";
    project.write(".yarnrc.yml", yarnrc);
    for (name, dependencies) in [
        ("lib", json!({})),
        ("a", json!({ "lib": "catalog:default" })),
        ("b", json!({ "lib": "catalog:" })),
    ] {
        let manifest = json!({ "name": name, "version": "1.0.0", "dependencies": dependencies,
            "scripts": { "show": format!("echo ran-{name}") } });
        project.write(
            &format!("packages/{name}/package.json"),
            &manifest.to_string(),
        );
    }
    for (filter, also_lib) in [("a...", false), ("b...", true)] {
        let shown = project.nub(&["run", "--filter", filter, "show"]);
        assert_eq!(shown.contains("ran-lib"), also_lib, "{filter}: {shown}");
    }
}

/// Which dependency goes where has its table in the engine's `catalog_saving`.
#[test]
fn add_and_update_save_in_the_catalog_that_the_settings_name() {
    let specs = [
        "lib@1.0.0",
        "lib@1.1.0",
        "lib@1.2.0",
        "lib@2.0.0",
        "more@1.0.0",
        "more@2.0.0",
    ];
    let registry = Registry::start(&specs.map(|spec| Package {
        spec,
        ..Default::default()
    }));
    let project = registry.project();
    let yaml = |mode: &str, rest: &str| format!("packages: [a, b]\ncatalogMode: {mode}\n{rest}");
    let write_member = |name: &str, dependencies: Value| {
        let manifest = json!({ "name": name, "version": "1.0.0", "dependencies": dependencies });
        project.write(&format!("{name}/package.json"), &manifest.to_string());
    };
    let dependencies = |name: &str| {
        let manifest = project.read(&format!("{name}/package.json"));
        serde_json::from_str::<Value>(&manifest).unwrap()["dependencies"].clone()
    };
    let locked = |name: &str| {
        let lockfile = project.read("pnpm-lock.yaml");
        let versions = specs
            .iter()
            .filter(|spec| lockfile.contains(&format!("{spec}:\n")));
        Vec::from_iter(
            versions
                .filter_map(|spec| spec.strip_prefix(name))
                .map(str::to_string),
        )
    };

    // Without a version, a listed package takes the entry in every mode.
    project.write(
        "package.json",
        r#"{ "name": "app", "private": true, "packageManager": "pnpm@11.29.1" }"#,
    );
    let shared = "# shared\ncatalog:\n  lib: ^1.0.0\n";
    project.write("pnpm-workspace.yaml", &yaml("manual", shared));
    write_member("a", json!({}));
    project.nub(&["--filter", "a", "add", "lib"]);
    assert_eq!(dependencies("a"), json!({ "lib": "catalog:" }));
    assert_eq!(project.read("pnpm-workspace.yaml"), yaml("manual", shared));

    // The version named moves the entry, and the other project that uses it.
    project.write("pnpm-workspace.yaml", &yaml("strict", shared));
    write_member("a", json!({}));
    write_member("b", json!({ "lib": "catalog:" }));
    project.nub(&["install", "--no-frozen-lockfile"]);
    assert_eq!(locked("lib@"), ["1.2.0"]);
    project.nub(&["--filter", "a", "add", "lib@1.1.0"]);
    assert_eq!(dependencies("a"), json!({ "lib": "catalog:" }));
    let moved = yaml("strict", "# shared\ncatalog:\n  lib: ^1.1.0\n");
    assert_eq!(project.read("pnpm-workspace.yaml"), moved);
    assert_eq!(locked("lib@"), ["1.1.0"]);
    project.nub(&["install", "--frozen-lockfile"]);

    // Another range is refused, or stays out of the catalog.
    let before = project.read("pnpm-lock.yaml");
    let out = project.nub_fails(&["--filter", "a", "add", "lib@2.0.0"]);
    assert!(out.contains("lib@2.0.0"), "{out}");
    assert_eq!(dependencies("a"), json!({ "lib": "catalog:" }));
    assert_eq!(project.read("pnpm-workspace.yaml"), moved);
    assert_eq!(project.read("pnpm-lock.yaml"), before);
    let prefer = yaml("prefer", "catalog:\n  lib: ^1.1.0\n");
    project.write("pnpm-workspace.yaml", &prefer);
    let out = project.run(&["--filter", "a", "add", "lib@2.0.0"]);
    let out = String::from_utf8_lossy(&out.stderr);
    assert!(out.contains("default catalog has ^1.1.0"), "{out}");
    assert_eq!(dependencies("a"), json!({ "lib": "2.0.0" }));
    assert_eq!(project.read("pnpm-workspace.yaml"), prefer);

    // A package in no catalog gets an entry, but not from `--no-save`.
    project.nub(&["--filter", "b", "add", "--no-save", "more"]);
    assert_eq!(project.read("pnpm-workspace.yaml"), prefer);
    write_member("a", json!({ "more": "^1.0.0" }));
    project.nub(&["install", "--no-frozen-lockfile"]);
    for command in [
        &["--filter", "a", "update", "--latest", "more"][..],
        &["--filter", "b", "add", "more"],
    ] {
        project.nub(command);
        let saved = yaml("prefer", "catalog:\n  lib: ^1.1.0\n  more: ^2.0.0\n");
        assert_eq!(project.read("pnpm-workspace.yaml"), saved, "{command:?}");
        project.nub(&["install", "--frozen-lockfile"]);
    }
    assert_eq!(dependencies("a"), json!({ "more": "catalog:" }));
    assert_eq!(
        dependencies("b"),
        json!({ "lib": "catalog:", "more": "catalog:" })
    );
    assert_eq!(locked("more@"), ["2.0.0"]);

    // pnpm 12 has the settings and the packages in one section.
    project.write(
        "package.json",
        r#"{ "name": "app", "private": true, "packageManager": "pnpm@12.30.1" }"#,
    );
    project.write(
        "pnpm-workspace.yaml",
        "packages: [a, b]\ncatalog:\n  defaultSaveTarget: front\n  entries:\n    lib: ^1.1.0\n",
    );
    write_member("b", json!({ "lib": "catalog:" }));
    write_member("a", json!({}));
    project.nub(&["--filter", "a", "add", "more@1.0.0"]);
    assert_eq!(dependencies("a"), json!({ "more": "catalog:front" }));
    assert_eq!(
        project.read("pnpm-workspace.yaml"),
        "packages: [a, b]\ncatalog:\n  defaultSaveTarget: front\n  entries:\n    lib: ^1.1.0\n\
         catalogs:\n  front:\n    more: 1.0.0\n"
    );
}

/// `catalogPrune` writes for the commands that prune in pnpm, also when the
/// lockfile needs no change, and never for one that fails or only checks.
#[test]
fn catalog_prune_writes_for_the_commands_that_prune_in_pnpm() {
    let specs = ["kept@1.0.0", "gone@1.0.0", "stale@1.0.0"];
    let registry = Registry::start(&specs.map(|spec| Package {
        spec,
        ..Default::default()
    }));
    let project = registry.project();
    let write_manifest = |dependencies: serde_json::Value| {
        let manifest = json!({
            "name": "app", "version": "1.0.0", "private": true,
            "packageManager": "pnpm@11.29.1", "dependencies": dependencies,
        });
        project.write("package.json", &manifest.to_string());
    };
    let catalog = |names: &[&str]| {
        let entries = names.iter().map(|name| format!("  {name}: 1.0.0\n"));
        format!(
            "catalogPrune: true\ncatalog:\n{}",
            String::from_iter(entries)
        )
    };
    let yaml = || project.read("pnpm-workspace.yaml");
    let all = catalog(&["kept", "gone", "stale"]);
    let used = catalog(&["kept", "gone"]);
    let frozen: [&[&str]; 2] = [
        &["install", "--frozen-lockfile"],
        &["install", "--frozen-lockfile", "--lockfile-only"],
    ];

    write_manifest(json!({ "kept": "catalog:", "gone": "catalog:" }));
    project.write("pnpm-workspace.yaml", &all);
    for command in frozen {
        project.nub_fails(command);
        assert_eq!(yaml(), all, "{command:?} without a lockfile");
        assert!(!project.dir.join("pnpm-lock.yaml").exists(), "{command:?}");
    }
    project.nub(&["install", "--no-frozen-lockfile"]);
    let locked = project.read("pnpm-lock.yaml");

    project.write("pnpm-workspace.yaml", &all);
    project.nub(&["dedupe", "--check"]);
    assert_eq!(yaml(), all, "dedupe --check");
    let others: [&[&str]; 4] = [
        &["install", "--lockfile-only"],
        &["update", "--lockfile-only"],
        &["dedupe"],
        &["prune"],
    ];
    for command in frozen.into_iter().chain(others) {
        project.write("pnpm-workspace.yaml", &all);
        project.nub(command);
        assert_eq!(yaml(), used, "{command:?}");
        assert_eq!(project.read("pnpm-lock.yaml"), locked, "{command:?}");
    }

    // The last use of an entry goes away. The lockfile still records it, and
    // is out of date.
    write_manifest(json!({ "kept": "catalog:" }));
    for command in frozen {
        project.nub_fails(command);
        assert_eq!(yaml(), used, "{command:?} with an outdated lockfile");
        assert_eq!(project.read("pnpm-lock.yaml"), locked, "{command:?}");
    }
    let last_use: [&[&str]; 3] = [
        &["update"],
        &["update", "--lockfile-only"],
        &["remove", "gone"],
    ];
    for command in last_use {
        if command[0] == "remove" {
            write_manifest(json!({ "kept": "catalog:", "gone": "catalog:" }));
        }
        project.write("pnpm-workspace.yaml", &used);
        project.write("pnpm-lock.yaml", &locked);
        project.nub(command);
        assert_eq!(yaml(), catalog(&["kept"]), "{command:?}");
        let locked = project.read("pnpm-lock.yaml");
        assert!(!locked.contains("gone"), "{command:?}\n{locked}");
    }
}

/// Yarn reads catalogs from `.yarnrc.yml` and Bun from `workspaces`, so
/// `nub pm use bun` moves them. `nub pm use nub` has its test in
/// `pm_two_mode.rs`; this switch asks the registry for Bun. No package manager of a
/// Yarn project reads its `pnpm-workspace.yaml`, so that file stays out of it.
#[test]
fn use_bun_moves_the_catalogs_out_of_yarnrc() {
    let registry = Registry::start(
        &["bun@1.3.0", "lib@1.0.0", "lib@2.0.0"].map(|spec| Package {
            spec,
            runs: true,
            ..Default::default()
        }),
    );
    let project = registry.project();
    project.write(
        "package.json",
        &json!({
            "name": "app", "version": "1.0.0", "private": true,
            "packageManager": "yarn@4.10.0", "workspaces": ["packages/*"],
            "dependencies": { "lib": "catalog:old" },
        })
        .to_string(),
    );
    project.write(
        ".yarnrc.yml",
        "# flat\nnodeLinker: node-modules\ncatalog:\n  lib: 2.0.0\ncatalogs:\n  old:\n    lib: 1.0.0\n",
    );
    let stale = "packages: [old]\ncatalog:\n  lib: 1.0.0\n";
    project.write("pnpm-workspace.yaml", stale);
    let out = project.nub(&["pm", "use", "bun@1.3.0"]);
    assert!(out.contains(".yarnrc.yml: catalogs moved"), "{out}");
    let read = |file: &str| std::fs::read_to_string(project.dir.join(file)).unwrap();
    assert_eq!(read("pnpm-workspace.yaml"), stale);
    let manifest: Value = serde_json::from_str(&read("package.json")).unwrap();
    assert_eq!(
        manifest["workspaces"],
        json!({
            "packages": ["packages/*"],
            "catalog": { "lib": "2.0.0" },
            "catalogs": { "old": { "lib": "1.0.0" } },
        })
    );
    assert_eq!(read(".yarnrc.yml"), "# flat\nnodeLinker: node-modules\n");
    project.nub(&["install", "--no-frozen-lockfile"]);
    project.nub(&["install", "--frozen-lockfile"]);
    assert!(read("node_modules/lib/package.json").contains("1.0.0"));
}

/// pnpm's frozen install refuses a lockfile that differs from its own in the
/// settings of the header, or that leaves out a peer the project declares. An
/// install that always resolves writes both as pnpm does, and a plain one
/// brings an older file up to date.
#[test]
fn a_pnpm_lockfile_records_peers_as_pnpm_does() {
    let registry = Registry::start(&[
        Package {
            spec: "consumer@1.0.0",
            peers: &["provider@1.0.0"],
            ..Default::default()
        },
        Package {
            spec: "provider@1.0.0",
            peers: &["host@1.0.0"],
            ..Default::default()
        },
        Package {
            spec: "host@1.0.0",
            ..Default::default()
        },
        Package {
            spec: "extra@1.0.0",
            ..Default::default()
        },
    ]);
    let project = registry.project();
    let manifest = json!({
        "name": "app", "version": "1.0.0", "private": true, "packageManager": "pnpm@11.29.1",
        "dependencies": ranges(&["consumer@1.0.0", "provider@1.0.0", "host@1.0.0"]),
        "peerDependencies": ranges(&["extra@1.0.0"]),
        "peerDependenciesMeta": optional(&["extra"]),
    });
    project.write("package.json", &manifest.to_string());
    let lockfile = || std::fs::read_to_string(project.dir.join("pnpm-lock.yaml")).unwrap();
    let nested = "consumer@1.0.0(provider@1.0.0(host@1.0.0)):";
    let row = "      extra:\n        specifier: 1.0.0\n        version: 1.0.0\n";

    project.write("pnpm-workspace.yaml", "dedupePeers: true\n");
    project.nub(&["install", "--no-frozen-lockfile"]);
    let deduped = lockfile();
    assert!(deduped.contains("\n  dedupePeers: true\n"), "{deduped}");
    assert!(
        deduped.contains("consumer@1.0.0(provider@1.0.0):"),
        "{deduped}"
    );
    assert!(deduped.contains(row), "{deduped}");

    project.write("pnpm-workspace.yaml", "dedupePeers: false\n");
    project.nub_shared_store(&["install"]);
    let plain = lockfile();
    assert!(!plain.contains("dedupePeers"), "{plain}");
    assert!(plain.contains(nested), "{plain}");
    let older = plain.replace(row, "");
    project.write("pnpm-lock.yaml", &older);
    project.nub_shared_store(&["install"]);
    assert_eq!(lockfile(), plain);

    // A frozen install takes a file from before either was written.
    project.write("pnpm-workspace.yaml", "dedupePeers: true\n");
    project.write("pnpm-lock.yaml", &older);
    project.nub(&["install", "--frozen-lockfile"]);
    assert_eq!(lockfile(), older);
}

/// pnpm records `injectWorkspacePackages`, and its frozen install refuses a
/// lockfile without the line.
#[test]
fn a_pnpm_lockfile_has_the_line_for_injected_projects_as_long_as_the_setting_is_on() {
    let registry = peers_and_takers();
    let app = json!({ "dependencies": { "ui": "workspace:*", "peer": "1.0.0" } });
    let members = [("app", app), ("ui", ui_with_a_peer("2.0.0"))];
    let project = registry.workspace("pnpm@11.29.1", &json!({}), &members);
    let line = "\n  excludeLinksFromLockfile: false\n  injectWorkspacePackages: true\n";
    for (yaml, version) in [
        ("", "link:../ui"),
        (
            "injectWorkspacePackages: true\n",
            "file:packages/ui(peer@1.0.0)",
        ),
        ("", "link:../ui"),
    ] {
        project.write(
            "pnpm-workspace.yaml",
            &format!("packages: ['packages/*']\n{yaml}"),
        );
        project.nub_outside_ci(&["install"]);
        let lockfile = project.read("pnpm-lock.yaml");
        assert_eq!(lockfile.contains(line), !yaml.is_empty(), "{lockfile}");
        assert!(
            lockfile.contains(&format!("version: {version}\n")),
            "{yaml:?}:\n{lockfile}"
        );
    }
}

/// pnpm 12's `lockfile.includeResolutionSettings`: its frozen install refuses a
/// lockfile without the four values, or with others than the project sets.
#[test]
fn a_pnpm_lockfile_records_the_resolution_settings_the_project_asks_for() {
    let registry = Registry::start(&[Package {
        spec: "lib@1.0.0",
        ..Default::default()
    }]);
    let project = registry.project();
    let root = json!({
        "name": "root", "version": "1.0.0", "private": true, "packageManager": "pnpm@12.30.1",
        "dependencies": ranges(&["lib@1.0.0"]),
    });
    project.write("package.json", &root.to_string());
    let lockfile = || std::fs::read_to_string(project.dir.join("pnpm-lock.yaml")).unwrap();
    let install = |settings: &str| {
        let settings = format!("packages: [\".\"]\n{settings}");
        project.write("pnpm-workspace.yaml", &settings);
        project.nub_shared_store(&["install"]);
        lockfile()
    };
    let header = |lines: &str| format!("settings:\n{lines}\nimporters:\n");
    let asked = "lockfile:\n  includeResolutionSettings: true\n";
    let unasked = "  autoInstallPeers: true\n  excludeLinksFromLockfile: false\n";

    let plain = install("autoDedupe: true\n");
    assert!(plain.contains(&header(unasked)), "{plain}");

    let recorded = install(asked);
    let defaults = "  autoDedupe: false\n  autoInstallPeers: true\n  dedupeInjectedDeps: true\n  \
                    dedupePeerDependents: true\n  excludeLinksFromLockfile: false\n  \
                    linkWorkspacePackages: false\n";
    assert!(recorded.contains(&header(defaults)), "{recorded}");
    assert_eq!(recorded.replace(defaults, unasked), plain);

    let changed = install(&format!(
        "{asked}autoDedupe: true\ndedupeInjectedDeps: false\nlinkWorkspacePackages: deep\n"
    ));
    let changed_lines = defaults
        .replace("autoDedupe: false", "autoDedupe: true")
        .replace("InjectedDeps: true", "InjectedDeps: false")
        .replace("Packages: false", "Packages: deep");
    assert!(changed.contains(&header(&changed_lines)), "{changed}");

    // As pnpm, which compares nothing without the setting.
    assert_eq!(install(""), changed);
}

/// pnpm keys a local package by the name in its own `package.json`, and lists the
/// peers below each package whether or not something above provides them. A
/// lockfile that did neither came back rewritten from the next `pnpm install`.
#[test]
fn a_pnpm_lockfile_names_local_packages_and_peers_as_pnpm_does() {
    let registry = Registry::start(&[
        Package {
            spec: "core@1.0.0",
            ..Default::default()
        },
        Package {
            spec: "plugin@1.0.0",
            peers: &["core@1.0.0"],
            ..Default::default()
        },
        Package {
            spec: "preset@1.0.0",
            dependencies: &["plugin@1.0.0"],
            ..Default::default()
        },
        Package {
            spec: "bundler-plugin@1.0.0",
            peers: &["bundler@1.0.0"],
            ..Default::default()
        },
        Package {
            spec: "model@1.0.0",
            peers: &["db@1.0.0"],
            ..Default::default()
        },
        Package {
            spec: "loader@1.0.0",
            peers: &["packed@1.0.0"],
            ..Default::default()
        },
        Package {
            spec: "left@1.0.0",
            peers: &["other@1.0.0"],
            ..Default::default()
        },
    ]);
    // By an address on the registry itself, pnpm would record the version.
    let elsewhere = Registry::start(&[
        Package {
            spec: "plugin@1.0.0",
            peers: &["core@1.0.0"],
            ..Default::default()
        },
        Package {
            spec: "right@1.0.0",
            peers: &["left@1.0.0"],
            ..Default::default()
        },
    ]);
    let tarball = |name: &str| format!("{}{}", elsewhere.url, archive_path(name, "1.0.0"));
    let (plugin, right) = (tarball("plugin"), tarball("right"));
    let project = registry.project();
    std::fs::create_dir_all(project.dir.join("packages/database")).unwrap();
    project.write(
        "packages/database/package.json",
        r#"{"name":"@acme/database","version":"1.0.0","bin":"cli.js","engines":{"node":">=10"}}"#,
    );
    project.write("packages/database/index.js", "module.exports = 'db'");
    let mut dependencies = ranges(&[
        "core@1.0.0",
        "preset@1.0.0",
        "bundler-plugin@1.0.0",
        "model@1.0.0",
        "loader@1.0.0",
        "left@1.0.0",
    ]);
    dependencies.insert("db".to_string(), json!("file:./packages/database"));
    dependencies.insert("packed".to_string(), json!(plugin));
    dependencies.insert("other".to_string(), json!(right));
    dependencies.insert("bundler".to_string(), json!("npm:core@1.0.0"));
    let manifest = json!({
        "name": "app", "version": "1.0.0", "private": true, "packageManager": "pnpm@11.29.1",
        "dependencies": dependencies,
    });
    project.write("package.json", &manifest.to_string());

    project.nub(&["install", "--no-frozen-lockfile"]);
    let lockfile = std::fs::read_to_string(project.dir.join("pnpm-lock.yaml")).unwrap();
    for part in [
        "        version: '@acme/database@file:packages/database'\n",
        "  '@acme/database@file:packages/database':\n    resolution: {directory: packages/database, type: directory}\n    engines: {node: '>=10'}\n    hasBin: true\n",
        "  preset@1.0.0(core@1.0.0):\n    dependencies:\n      plugin: 1.0.0(core@1.0.0)\n    transitivePeerDependencies:\n      - core\n",
        "  bundler-plugin@1.0.0(core@1.0.0):\n    dependencies:\n      bundler: core@1.0.0\n",
        "  model@1.0.0(@acme/database@file:packages/database):\n    dependencies:\n      db: '@acme/database@file:packages/database'\n",
        &format!(
            "  loader@1.0.0(plugin@{plugin}(core@1.0.0)):\n    dependencies:\n      packed: plugin@{plugin}(core@1.0.0)\n"
        ),
        // On a cycle, the source without the peers of `right`.
        &format!("  left@1.0.0(right@{right}):\n    dependencies:\n      other: right@{right}"),
    ] {
        assert!(lockfile.contains(part), "lacks {part}\n{lockfile}");
    }

    // What the file says is what a fresh resolve finds, and it installs.
    project.nub(&["dedupe", "--check"]);
    std::fs::remove_dir_all(project.dir.join("node_modules")).unwrap();
    project.nub(&["install", "--frozen-lockfile"]);
    assert_eq!(project.load("db"), "db");
}

/// A range that admits a deprecated `latest` and an older version takes the older
/// one, but not in a project of a pnpm or Bun that takes `latest` regardless.
#[test]
fn a_deprecated_latest_is_taken_where_the_package_manager_takes_it() {
    let registry = Registry::start(&[
        Package {
            spec: "lib@1.0.0",
            source: "module.exports = 'older'",
            ..Default::default()
        },
        Package {
            spec: "lib@1.1.0",
            source: "module.exports = 'latest'",
            deprecated: true,
            ..Default::default()
        },
    ]);
    for (manager, taken) in [
        ("pnpm@10.34.9", "latest"),
        ("pnpm@11.27.1", "latest"),
        ("pnpm@11.28.0", "older"),
        ("bun@1.4.3", "latest"),
        ("bun@1.4.4", "older"),
        ("npm@11.0.0", "older"),
    ] {
        let project = registry.project();
        let manifest = json!({
            "name": "app", "version": "1.0.0", "private": true,
            "packageManager": manager, "dependencies": { "lib": "^1.0.0" },
        });
        project.write("package.json", &manifest.to_string());
        project.nub(&["install"]);
        assert_eq!(project.load("lib"), taken, "{manager}");
    }
}

/// `nub audit --fix` adds an override where the project's package manager reads
/// it. In a pnpm project it went to the top-level `overrides` of `package.json`,
/// which neither pnpm nor Nub applies there, and in a Yarn project too.
#[test]
fn an_audit_fix_goes_where_the_project_reads_overrides() {
    let registry = Registry::start(&[
        Package {
            spec: "lib@1.0.0",
            source: "module.exports = 'vulnerable'",
            vulnerable: "<1.1.0",
            ..Default::default()
        },
        Package {
            spec: "lib@1.1.0",
            source: "module.exports = 'patched'",
            ..Default::default()
        },
        Package {
            spec: "parent@1.0.0",
            dependencies: &["lib@1.0.0"],
            source: "module.exports = require('lib')",
            ..Default::default()
        },
    ]);
    let yaml = "overrides:\n  lib: 1.1.0\n";
    let other = "overrides:\n  other: 1.0.0\n";
    let own = json!({ "overrides": { "other": "1.0.0" } });
    for (manager, pnpm, workspace, home) in [
        ("", None, None, "/overrides/lib"),
        ("npm@11.0.0", None, None, "/overrides/lib"),
        ("bun@1.3.0", None, None, "/overrides/lib"),
        // Neither of these reads the map in the workspace file.
        ("pnpm@9.15.9", None, Some(other), "/pnpm/overrides/lib"),
        ("pnpm@10.5.0", None, Some(other), "/pnpm/overrides/lib"),
        ("pnpm@10.5.1", None, Some("saveExact: true\n"), ""),
        ("pnpm@10.34.9", None, None, "/pnpm/overrides/lib"),
        ("pnpm@10.34.9", None, Some("saveExact: true\n"), ""),
        ("pnpm@10.34.9", Some(own), Some(yaml), "/pnpm/overrides/lib"),
        ("pnpm@11.29.1", None, None, ""),
        ("pnpm@12.30.1", None, Some("saveExact: true\n"), ""),
    ] {
        let project = registry.project();
        let mut manifest = json!({
            "name": "app", "version": "1.0.0", "private": true,
            "dependencies": { "parent": "1.0.0" },
        });
        if !manager.is_empty() {
            manifest["packageManager"] = manager.into();
        }
        if let Some(pnpm) = pnpm {
            manifest["pnpm"] = pnpm;
        }
        project.write("package.json", &manifest.to_string());
        if let Some(workspace) = workspace {
            project.write("pnpm-workspace.yaml", workspace);
        }
        project.nub(&["install", "--no-frozen-lockfile"]);
        assert_eq!(project.load("parent"), "vulnerable", "{manager}");

        project.nub(&["audit", "--fix"]);
        let read = |file: &str| std::fs::read_to_string(project.dir.join(file)).unwrap();
        let manifest: Value = serde_json::from_str(&read("package.json")).unwrap();
        if home.is_empty() {
            assert!(read("pnpm-workspace.yaml").ends_with(yaml), "{manager}");
            assert_eq!(manifest.get("overrides"), None, "{manager}");
        } else {
            assert_eq!(manifest.pointer(home), Some(&json!("1.1.0")), "{manager}");
        }
        project.nub(&["install", "--no-frozen-lockfile"]);
        assert_eq!(project.load("parent"), "patched", "{manager}");
        project.nub(&["install", "--frozen-lockfile"]);
    }

    let project = registry.yarn_project(
        json!({
            "name": "app", "version": "1.0.0", "private": true,
            "packageManager": "yarn@1.22.22", "dependencies": { "parent": "1.0.0" },
        }),
        &["parent@1.0.0", "lib@1.0.0"],
    );
    project.nub(&["audit", "--fix"]);
    let manifest = std::fs::read_to_string(project.dir.join("package.json")).unwrap();
    let manifest: Value = serde_json::from_str(&manifest).unwrap();
    assert_eq!(manifest["resolutions"], json!({ "lib": "1.1.0" }));

    // Bun reads `resolutions` only as long as there is no `overrides`.
    let project = registry.project();
    let manifest = json!({
        "name": "app", "version": "1.0.0", "private": true,
        "packageManager": "bun@1.5.0", "dependencies": { "parent": "1.0.0" },
        "resolutions": { "other": "1.0.0" },
    });
    project.write("package.json", &manifest.to_string());
    project.nub(&["install"]);
    project.nub(&["audit", "--fix"]);
    let manifest = std::fs::read_to_string(project.dir.join("package.json")).unwrap();
    let manifest: Value = serde_json::from_str(&manifest).unwrap();
    let resolutions = json!({ "other": "1.0.0", "lib": "1.1.0" });
    assert_eq!(manifest["resolutions"], resolutions);
    assert_eq!(manifest.get("overrides"), None);
    project.nub(&["install", "--no-frozen-lockfile"]);
    assert_eq!(project.load("parent"), "patched");
}

/// A project with a lockfile of its own takes its overrides from the workspace,
/// whose root can do without a `package.json`.
#[test]
fn an_audit_fix_in_a_workspace_project_goes_to_the_workspace() {
    let lib = |spec, vulnerable| Package {
        spec,
        vulnerable,
        ..Default::default()
    };
    let registry = Registry::start(&[
        lib("lib@1.0.0", "<1.1.0"),
        lib("lib@1.1.0", ""),
        Package {
            spec: "parent@1.0.0",
            dependencies: &["lib@1.0.0"],
            source: "module.exports = require('lib/package.json').version",
            ..Default::default()
        },
    ]);
    for root in [
        Some(r#"{ "name": "root", "private": true, "packageManager": "pnpm@11.29.1" }"#),
        None,
    ] {
        let project = registry.project();
        if let Some(root) = root {
            project.write("package.json", root);
        }
        let settings = "packages: [\"packages/*\"]\nsharedWorkspaceLockfile: false\n";
        project.write("pnpm-workspace.yaml", settings);
        let app = project.dir.join("packages/app");
        std::fs::create_dir_all(&app).unwrap();
        project.write(
            "packages/app/package.json",
            r#"{ "name": "app", "version": "1.0.0", "packageManager": "pnpm@11.29.1",
                "dependencies": { "parent": "1.0.0" } }"#,
        );
        project.write(
            "packages/app/index.js",
            "module.exports = require('parent');",
        );
        let nub = |args: &[&str]| {
            let mut command = project.command(args);
            let out = command.current_dir(&app).env("CI", "true").output();
            let out = out.expect("spawn nub");
            let told = String::from_utf8_lossy(&out.stderr);
            assert!(out.status.success(), "{root:?} {args:?}: {told}");
        };
        nub(&["install", "--no-frozen-lockfile"]);
        assert_eq!(project.load("./packages/app"), "1.0.0", "{root:?}");

        nub(&["audit", "--fix"]);
        let written = std::fs::read_to_string(project.dir.join("pnpm-workspace.yaml")).unwrap();
        assert!(written.contains("overrides:\n  lib: 1.1.0"), "{written}");
        assert!(!app.join("pnpm-workspace.yaml").exists());
        nub(&["install", "--no-frozen-lockfile"]);
        assert_eq!(project.load("./packages/app"), "1.1.0", "{root:?}");
    }
}

/// npm refuses an override of a dependency that `package.json` declares
/// (`EOVERRIDE`), so its fix is a newer version in the lockfile, and a pinned one
/// stays for the user to raise.
#[test]
fn an_audit_fix_updates_a_dependency_npm_cannot_override() {
    let lib = |spec, vulnerable| Package {
        spec,
        vulnerable,
        source: "module.exports = require('./package.json').version",
        ..Default::default()
    };
    let registry = Registry::start(&[
        lib("lib@1.0.0", "<1.1.0"),
        lib("lib@1.1.0", ""),
        lib("lib@2.0.0", ""),
        Package {
            spec: "parent@1.0.0",
            dependencies: &["lib@^1.0.0"],
            source: "module.exports = require('lib')",
            ..Default::default()
        },
    ]);
    for (range, fixed) in [("^1.0.0", "1.1.0"), ("1.0.0", "1.0.0")] {
        let project = registry.project();
        let manifest = json!({
            "name": "app", "version": "1.0.0", "private": true,
            "packageManager": "npm@11.0.0",
            "dependencies": { "lib": range, "parent": "1.0.0" },
        });
        project.write("package.json", &manifest.to_string());
        let lock = registry.lockfile(
            LockfileKind::Npm,
            &[&format!("lib@{range}"), "parent@1.0.0"],
            &["lib@1.0.0", "parent@1.0.0"],
        );
        project.write("package-lock.json", &lock);

        let out = project.run(&["audit", "--fix"]);
        let told = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.success(), fixed == "1.1.0", "{range}: {told}");
        let written = std::fs::read_to_string(project.dir.join("package.json")).unwrap();
        assert_eq!(written, manifest.to_string());
        project.nub(&["install", "--frozen-lockfile"]);
        assert_eq!(project.load("lib"), fixed, "{range}");
        assert_eq!(project.load("parent"), "1.1.0", "{range}");
    }
}

/// A fix replaces a version by one its consumers can use: the newest patched
/// release of the same line, not of the package. Two lines get a fix each, but
/// under Bun, which has no selector for a line. A fix that would lower a copy
/// nothing is wrong with is not written, and the advisory counts as left.
#[test]
fn an_audit_fix_stays_in_the_line_it_replaces() {
    let lib = |spec, vulnerable| Package {
        spec,
        vulnerable,
        ..Default::default()
    };
    let user = |spec, dependencies| Package {
        spec,
        dependencies,
        source: "module.exports = require('lib/package.json').version",
        ..Default::default()
    };
    let registry = Registry::start(&[
        lib("lib@1.0.0", "<1.1.0 || >=2.0.0 <2.2.0"),
        lib("lib@1.1.0", ""),
        lib("lib@2.0.0", ""),
        lib("lib@2.2.0", ""),
        lib("lib@3.0.0", ""),
        user("one@1.0.0", &["lib@1.0.0"]),
        user("two@1.0.0", &["lib@2.0.0"]),
        user("three@1.0.0", &["lib@3.0.0"]),
        user("wide@1.0.0", &["lib@>1.0.0 <3"]),
        user("open@1.0.0", &["lib@>2.0.0"]),
    ]);
    let per_line = json!({ "lib@1": "1.1.0", "lib@2": "2.2.0" });
    let one = json!({ "lib@1": "1.1.0" });
    for (manager, overrides, loads) in [
        ("", json!({ "lib": "1.1.0" }), &[("one", "1.1.0")][..]),
        ("", per_line.clone(), &[("one", "1.1.0"), ("two", "2.2.0")]),
        (
            "npm@11.0.0",
            per_line.clone(),
            &[("one", "1.1.0"), ("two", "2.2.0"), ("wide", "2.2.0")],
        ),
        ("npm@11.0.0", one, &[("one", "1.1.0"), ("three", "3.0.0")]),
        (
            "npm@11.0.0",
            Value::Null,
            &[("one", "1.0.0"), ("wide", "2.2.0")],
        ),
        (
            "pnpm@10.34.9",
            per_line,
            &[("one", "1.1.0"), ("two", "2.2.0"), ("wide", "2.2.0")],
        ),
        (
            "pnpm@10.34.9",
            Value::Null,
            &[("one", "1.0.0"), ("wide", "2.2.0")],
        ),
        (
            "bun@1.3.0",
            json!({ "lib": "2.2.0" }),
            &[("one", "2.2.0"), ("two", "2.2.0")],
        ),
        (
            "bun@1.3.0",
            Value::Null,
            &[("one", "1.0.0"), ("three", "3.0.0")],
        ),
    ] {
        let project = registry.project();
        let depends: Map<String, Value> = loads
            .iter()
            .map(|(name, _)| (name.to_string(), "1.0.0".into()))
            .collect();
        let mut manifest = json!({
            "name": "app", "version": "1.0.0", "private": true, "dependencies": depends,
        });
        if !manager.is_empty() {
            manifest["packageManager"] = manager.into();
        }
        project.write("package.json", &manifest.to_string());
        project.nub(&["install", "--no-frozen-lockfile"]);
        if overrides.is_null() {
            let told = project.nub_fails(&["audit", "--fix"]);
            assert!(
                told.contains("0 vulnerabilities fixed, 1 remain."),
                "{told}"
            );
        } else {
            project.nub(&["audit", "--fix"]);
        }
        let manifest = std::fs::read_to_string(project.dir.join("package.json")).unwrap();
        let manifest: Value = serde_json::from_str(&manifest).unwrap();
        let written = manifest
            .pointer("/pnpm/overrides")
            .or(manifest.get("overrides"));
        let written = written.unwrap_or(&Value::Null);
        assert_eq!(*written, overrides, "{manager} {loads:?}");

        project.nub(&["install", "--no-frozen-lockfile"]);
        for (name, version) in loads {
            assert_eq!(project.load(name), *version, "{manager} {loads:?}");
        }
    }

    // The copy that stays is a dev dependency's, which `--prod` doesn't ask about.
    let project = registry.project();
    let manifest = json!({
        "name": "app", "version": "1.0.0", "private": true, "packageManager": "npm@11.0.0",
        "dependencies": { "one": "1.0.0" },
        "devDependencies": { "two": "1.0.0", "open": "1.0.0" },
    });
    project.write("package.json", &manifest.to_string());
    project.nub(&["install", "--no-frozen-lockfile"]);
    project.nub(&["audit", "--fix", "--prod"]);
    let told = project.nub_fails(&["audit", "--fix"]);
    assert!(
        told.contains("0 vulnerabilities fixed, 1 remain."),
        "{told}"
    );
}

/// `false` leaves a plain range to the registry, as pnpm does when nothing is
/// set, and `deep` links the member for an installed package too.
#[test]
fn link_workspace_packages_decides_what_a_plain_range_gets() {
    let registry = Registry::start(&[
        Package {
            spec: "ui@1.2.3",
            source: "module.exports = 'registry';",
            ..Default::default()
        },
        Package {
            spec: "tool@1.0.0",
            dependencies: &["ui@^1.0.0"],
            source: "module.exports = require('ui');",
            ..Default::default()
        },
    ]);
    for (setting, app, tool, pinned) in [
        ("", "registry", "registry", "member"),
        (
            "linkWorkspacePackages: true",
            "member",
            "registry",
            "member",
        ),
        ("linkWorkspacePackages: deep", "member", "member", "member"),
        (
            "linkWorkspacePackages: false",
            "registry",
            "registry",
            "member",
        ),
    ] {
        let project = registry.project();
        project.write(
            "package.json",
            r#"{ "name": "root", "private": true, "packageManager": "pnpm@10.34.10" }"#,
        );
        let yaml = format!("packages: [\"packages/*\"]\n{setting}\n");
        project.write("pnpm-workspace.yaml", &yaml);
        project.write(
            "packages/ui/package.json",
            r#"{ "name": "ui", "version": "1.2.3" }"#,
        );
        project.write("packages/ui/index.js", "module.exports = 'member';");
        for (dir, name, spec) in [
            ("app", "ui", "^1.0.0"),
            ("cli", "tool", "1.0.0"),
            ("pinned", "ui", "workspace:^1.0.0"),
        ] {
            let manifest =
                json!({ "name": dir, "version": "1.0.0", "dependencies": { name: spec } });
            project.write(
                &format!("packages/{dir}/package.json"),
                &manifest.to_string(),
            );
            let source = format!("module.exports = require({name:?});");
            project.write(&format!("packages/{dir}/index.js"), &source);
        }
        for args in [&["install"][..], &["install", "--frozen-lockfile"]] {
            project.nub(args);
            for (dir, gets) in [("app", app), ("cli", tool), ("pinned", pinned)] {
                let got = project.load(&format!("./packages/{dir}"));
                assert_eq!(got, gets, "{setting:?}, {dir}, {args:?}");
            }
        }
    }
}

/// A workspace whose `ui` is at `member`, with an `app` for one to depend on it.
fn ui_workspace(registry: &Registry, manager: &str, settings: &str, member: &str) -> Project {
    let project = registry.project();
    let mut root = json!({ "name": "root", "private": true, "packageManager": manager });
    if manager.starts_with("pnpm") {
        let yaml = format!("packages: [\"packages/*\"]\n{settings}\n");
        project.write("pnpm-workspace.yaml", &yaml);
    } else {
        root["workspaces"] = json!(["packages/*"]);
    }
    project.write("package.json", &root.to_string());
    let ui = json!({ "name": "ui", "version": member });
    project.write("packages/ui/package.json", &ui.to_string());
    project.write("packages/ui/index.js", "module.exports = 'member';");
    project.write("packages/app/index.js", "module.exports = require('ui');");
    project
}

/// pnpm gives a plain range the newer of the two, and the member on a tie.
/// Every other package manager links the member that meets the range.
#[test]
fn a_member_is_weighed_against_the_registry_in_a_pnpm_project() {
    let registry = Registry::start(&[Package {
        spec: "ui@1.2.3",
        source: "module.exports = 'registry';",
        ..Default::default()
    }]);
    let link = "linkWorkspacePackages: true";
    let unrecorded = "linkWorkspacePackages: true\nexcludeLinksFromLockfile: true";
    let prefer = "linkWorkspacePackages: true\npreferWorkspacePackages: true";
    let named = format!("{prefer}\nnamedRegistries:\n  work: {}", registry.url);
    let pnpm = "pnpm@11.29.1";
    for (manager, settings, member, spec, gets) in [
        (pnpm, link, "1.2.0", "^1.0.0", "registry"),
        (pnpm, link, "1.2.3", "^1.0.0", "member"),
        (pnpm, link, "1.3.0", "^1.0.0", "member"),
        (pnpm, link, "2.0.0", "^2.0.0", "member"),
        (pnpm, link, "1.2.0", "latest", "registry"),
        (pnpm, link, "1.3.0", "latest", "member"),
        (pnpm, link, "1.3.0", "npm:ui@^1.0.0", "member"),
        (pnpm, link, "1.2.0", "npm:ui", "registry"),
        (pnpm, unrecorded, "1.2.0", "^1.0.0", "registry"),
        (pnpm, unrecorded, "1.3.0", "^1.0.0", "member"),
        (pnpm, prefer, "1.2.0", "^1.0.0", "member"),
        (pnpm, prefer, "1.2.0", "latest", "member"),
        (pnpm, prefer, "1.2.0", "npm:ui", "member"),
        (pnpm, named.as_str(), "1.3.0", "work:^1.0.0", "registry"),
        ("pnpm@10.34.10", link, "1.2.0", "^1.0.0", "registry"),
        ("pnpm@12.30.1", link, "1.2.0", "^1.0.0", "registry"),
        ("nub@0.12.0", "", "1.2.0", "^1.0.0", "member"),
        ("npm@11.19.0", "", "1.2.0", "^1.0.0", "member"),
        ("bun@1.3.14", "", "1.2.0", "^1.0.0", "member"),
    ] {
        let project = ui_workspace(&registry, manager, settings, member);
        let app = json!({ "name": "app", "version": "1.0.0", "dependencies": { "ui": spec } });
        project.write("packages/app/package.json", &app.to_string());
        for args in [&["install"][..], &["install", "--frozen-lockfile"]] {
            project.nub(args);
            let got = project.load("./packages/app");
            assert_eq!(
                got, gets,
                "{manager}, {settings:?}, ui {member} for {spec}, {args:?}"
            );
        }
    }
}

/// `injected` copies a member into the project that depends on it. There is
/// none to copy where the registry's version won, or where the install leaves
/// the dependency out.
#[test]
fn injecting_copies_only_a_member_that_the_project_gets() {
    let registry = Registry::start(&[Package {
        spec: "ui@1.2.3",
        source: "module.exports = 'registry';",
        ..Default::default()
    }]);
    for (member, gets) in [("1.2.0", "registry"), ("1.3.0", "member")] {
        let project = ui_workspace(
            &registry,
            "pnpm@11.29.1",
            "linkWorkspacePackages: true",
            member,
        );
        let app = json!({ "name": "app", "version": "1.0.0",
            "dependencies": { "ui": "^1.0.0", "kit": "workspace:*" },
            "dependenciesMeta": { "ui": { "injected": true }, "kit": { "injected": true } } });
        project.write("packages/app/package.json", &app.to_string());
        project.write(
            "packages/app/index.js",
            "module.exports = `${require('ui')}, ${require('kit')} in kit`;",
        );
        let kit = json!({ "name": "kit", "version": "1.0.0", "dependencies": { "ui": "^1.0.0" } });
        project.write("packages/kit/package.json", &kit.to_string());
        project.write("packages/kit/index.js", "module.exports = require('ui');");
        for args in [&["install"][..], &["install", "--frozen-lockfile"]] {
            project.nub(args);
            let got = project.load("./packages/app");
            assert_eq!(
                got,
                format!("{gets}, {gets} in kit"),
                "ui {member}, {args:?}"
            );
        }
    }

    let project = ui_workspace(&registry, "pnpm@11.29.1", "", "1.2.0");
    let app = json!({ "name": "app", "version": "1.0.0",
        "devDependencies": { "ui": "workspace:*" },
        "dependenciesMeta": { "ui": { "injected": true } } });
    project.write("packages/app/package.json", &app.to_string());
    for (args, installed) in [(&["install", "--prod"][..], false), (&["install"], true)] {
        project.nub(args);
        let ui = project.dir.join("packages/app/node_modules/ui");
        assert_eq!(ui.exists(), installed, "{args:?}");
    }
}

/// The copy has what the member's own scripts built, and no longer what they
/// took away, before the next project's scripts run.
#[test]
fn an_injected_copy_follows_the_scripts_of_its_member() {
    let registry = Registry::start(&[]);
    let build = r#"
        const fs = require('fs');
        fs.mkdirSync('dist', { recursive: true });
        fs.writeFileSync('dist/index.js', `module.exports = '${fs.readFileSync('src.txt', 'utf8')}';`);
        fs.writeFileSync('dist/package.json', '{ "name": "ui", "version": "1.0.0", "bin": "index.js" }');
        fs.rmSync('old.js', { force: true });
    "#;
    let up_to_date = "Already up to date";
    for directory in [false, true] {
        let scripts = json!({ "prepare": "node build.js", "build": "node build.js" });
        let mut ui = json!({ "main": "dist/index.js", "scripts": scripts });
        if directory {
            ui["main"] = "index.js".into();
            ui["publishConfig"] = json!({ "directory": "dist" });
        }
        let app = json!({
            "dependencies": { "ui": "workspace:*" },
            "dependenciesMeta": { "ui": { "injected": true } },
            "scripts": { "prepare": "node -e \"require('fs').writeFileSync('seen', require('ui'))\"" },
        });
        let members = [("app", app), ("ui", ui)];
        let project = registry.workspace("pnpm@11.29.1", &json!({}), &members);
        project.write(
            "pnpm-workspace.yaml",
            "packages: ['packages/*']\ndedupeInjectedDeps: false\n",
        );
        project.write("packages/ui/build.js", build);
        for text in ["one", "two"] {
            project.write("packages/ui/src.txt", text);
            project.write("packages/ui/old.js", "");
            project.nub(&["install", "--force"]);
            let what = format!("{text}, publishConfig.directory: {directory}");
            assert_eq!(project.read("packages/app/seen"), text, "{what}");
            let copy = project.dir.join("packages/app/node_modules/ui");
            assert!(!copy.join("old.js").exists(), "{what}");
            let own = project.dir.join("packages/ui");
            assert!(
                !copy
                    .canonicalize()
                    .unwrap()
                    .starts_with(own.canonicalize().unwrap()),
                "{what}: a copy, not a link"
            );
            let commands = project.member("app").commands();
            assert_eq!(commands.is_empty(), !directory, "{what}: {commands:?}");
        }
        // A build that writes to the same file reaches the copy, as in pnpm.
        project.write("packages/ui/src.txt", "three");
        project.nub(&["--filter", "ui", "run", "build"]);
        let loaded = project.load("./packages/app/node_modules/ui");
        assert_eq!(loaded, "three", "publishConfig.directory: {directory}");
        assert!(project.nub_outside_ci(&["install"]).contains(up_to_date));
        // One that replaces the file reaches it with the next install.
        project.write("packages/ui/src.txt", "four");
        std::fs::remove_dir_all(project.dir.join("packages/ui/dist")).unwrap();
        project.nub(&["--filter", "ui", "run", "build"]);
        let installed = project.nub_outside_ci(&["install"]);
        assert!(!installed.contains(up_to_date), "{installed}");
        let loaded = project.load("./packages/app/node_modules/ui");
        assert_eq!(loaded, "four", "publishConfig.directory: {directory}");
        assert!(project.nub_outside_ci(&["install"]).contains(up_to_date));
    }
}

/// A lockfile's choice stands until something else changes. The resolve that
/// follows asks the registry again for what the member provided, as pnpm does.
/// What the registry provided is weighed again by pnpm 11 alone.
#[test]
fn a_recorded_choice_is_weighed_again_when_something_else_changes() {
    let registry = Registry::start(&[
        Package {
            spec: "ui@1.2.3",
            source: "module.exports = 'registry';",
            ..Default::default()
        },
        Package {
            spec: "leaf@1.0.0",
            ..Default::default()
        },
    ]);
    let link = "linkWorkspacePackages: true";
    let prefer = "linkWorkspacePackages: true\npreferWorkspacePackages: true";
    let [p10, p11, p12] = ["pnpm@10.34.10", "pnpm@11.29.1", "pnpm@12.30.1"];
    for (manager, then, before, after, recorded, gets) in [
        (p10, link, "1.2.3", "1.2.0", "member", "registry"),
        (p11, link, "1.2.3", "1.2.0", "member", "registry"),
        (p12, link, "1.2.3", "1.2.0", "member", "registry"),
        (p10, link, "1.2.0", "1.3.0", "registry", "registry"),
        (p11, link, "1.2.0", "1.3.0", "registry", "member"),
        (p12, link, "1.2.0", "1.3.0", "registry", "registry"),
        (p10, prefer, "1.2.0", "1.2.1", "registry", "registry"),
        (p11, prefer, "1.2.0", "1.2.1", "registry", "member"),
        (p12, prefer, "1.2.0", "1.2.1", "registry", "registry"),
    ] {
        let project = ui_workspace(&registry, manager, link, before);
        let app = json!({ "name": "app", "version": "1.0.0", "dependencies": { "ui": "^1.0.0" } });
        project.write("packages/app/package.json", &app.to_string());
        project.nub(&["install"]);
        let ui = json!({ "name": "ui", "version": after });
        project.write("packages/ui/package.json", &ui.to_string());
        project.write(
            "pnpm-workspace.yaml",
            &format!("packages: [\"packages/*\"]\n{then}\n"),
        );
        project.nub(&["install", "--frozen-lockfile"]);
        let got = project.load("./packages/app");
        assert_eq!(
            got, recorded,
            "{manager}, {then:?}, ui {before} to {after}, frozen"
        );
        project.nub(&["add", "-w", "leaf@1.0.0"]);
        let got = project.load("./packages/app");
        assert_eq!(
            got, gets,
            "{manager}, {then:?}, ui {before} to {after}, after an add"
        );
    }
}

/// pnpm 12 saves the member without asking the registry. The operator is the
/// one that was typed. `--save-workspace-protocol` is the setting with that name, and
/// no reason to take the member.
#[test]
fn add_saves_the_member_unless_the_registry_has_a_newer_version() {
    let registry = Registry::start(&[Package {
        spec: "ui@1.2.3",
        ..Default::default()
    }]);
    let link = "linkWorkspacePackages: true";
    let prefer = "linkWorkspacePackages: true\npreferWorkspacePackages: true";
    let protocol = "ui --save-workspace-protocol";
    let pnpm = "pnpm@11.29.1";
    for (manager, settings, member, asked, saved) in [
        (pnpm, link, "1.2.0", "ui", "^1.2.3"),
        (pnpm, link, "1.2.3", "ui", "workspace:^"),
        (pnpm, link, "1.3.0", "ui", "workspace:^"),
        (pnpm, link, "1.2.0", "ui@~1.2.0", "~1.2.3"),
        (pnpm, link, "1.2.0", "ui@1.2.0", "workspace:*"),
        (pnpm, link, "1.2.3", "ui@~1.2.0", "workspace:~"),
        (pnpm, prefer, "1.2.0", "ui", "workspace:^"),
        ("pnpm@10.34.10", link, "1.2.0", "ui", "^1.2.3"),
        ("pnpm@12.30.1", link, "1.2.0", "ui", "workspace:^"),
        (pnpm, link, "1.2.0", protocol, "^1.2.3"),
        (pnpm, link, "1.2.3", protocol, "workspace:^1.2.3"),
        (pnpm, "", "1.2.3", protocol, "^1.2.3"),
        ("pnpm@12.30.1", link, "1.2.0", protocol, "workspace:^1.2.0"),
        ("pnpm@12.30.1", "", "1.2.3", protocol, "^1.2.3"),
        ("nub@1.0.0", "", "1.2.0", protocol, "workspace:^"),
    ] {
        let project = ui_workspace(&registry, manager, settings, member);
        project.write("packages/app/package.json", r#"{ "name": "app" }"#);
        let asked: Vec<_> = ["add"].into_iter().chain(asked.split(' ')).collect();
        let out = project
            .command(&asked)
            .current_dir(project.dir.join("packages/app"))
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let app: Value = serde_json::from_str(&project.read("packages/app/package.json")).unwrap();
        assert_eq!(
            app["dependencies"]["ui"], saved,
            "{manager}, {settings:?}, ui {member}, {asked:?}"
        );
    }
}

/// An alias of a member's name is the member too. pnpm 12 saves it as the registry's.
#[test]
fn add_links_the_member_under_an_alias() {
    let registry = Registry::start(&[Package {
        spec: "ui@1.2.3",
        source: "module.exports = 'registry';",
        ..Default::default()
    }]);
    let link = "linkWorkspacePackages: true";
    let plain = "linkWorkspacePackages: true\nsaveWorkspaceProtocol: false";
    for (manager, settings, member, saved, gets) in [
        ("pnpm@10.34.10", link, "1.4.0", "workspace:ui@^", "member"),
        ("pnpm@11.29.1", link, "1.4.0", "workspace:ui@^", "member"),
        ("pnpm@11.29.1", plain, "1.4.0", "npm:ui@^1.4.0", "member"),
        ("pnpm@11.29.1", link, "1.2.0", "npm:ui@^1.2.3", "registry"),
        ("pnpm@11.29.1", "", "1.4.0", "npm:ui@^1.2.3", "registry"),
        ("pnpm@12.30.1", link, "1.4.0", "npm:ui@^1.2.3", "member"),
    ] {
        let case = format!("{manager}, {settings:?}, ui {member}");
        let project = ui_workspace(&registry, manager, settings, member);
        project.nub(&["add", "-w", "card@npm:ui@^1"]);
        let root: Value = serde_json::from_str(&project.read("package.json")).unwrap();
        assert_eq!(root["dependencies"]["card"], saved, "{case}");
        assert_eq!(project.load("card"), gets, "{case}");
        project.nub(&["install", "--frozen-lockfile"]);
        assert_eq!(project.load("card"), gets, "{case}, frozen");
    }
}

/// pnpm 10 and 11 link the sibling whatever `workspace:` range asks for it. pnpm 12
/// holds it to the range, and so does Nub everywhere else, without asking the registry.
#[test]
fn a_workspace_range_admits_what_the_projects_pnpm_lets_it() {
    let registry = Registry::start(&[Package {
        spec: "ui@2.1.0",
        ..Default::default()
    }]);
    let link = "linkWorkspacePackages: true";
    for (manager, settings, installs) in [
        ("pnpm@10.34.10", "", true),
        ("pnpm@11.27.1", "", true),
        ("pnpm@11.29.1", "", true),
        ("pnpm@11.29.1", link, true),
        ("pnpm@12.30.1", "", false),
        ("pnpm@12.30.1", link, false),
        ("nub@1.0.0", "", false),
    ] {
        for range in ["workspace:^2.0.0", "workspace:ui@^2.0.0"] {
            let case = format!("{manager}, {settings:?}, {range}");
            let project = ui_workspace(&registry, manager, settings, "1.2.3");
            let app = json!({ "name": "app", "dependencies": { "ui": range } });
            project.write("packages/app/package.json", &app.to_string());
            registry.asked();
            if installs {
                project.nub(&["install"]);
                assert_eq!(project.load("./packages/app"), "member", "{case}");
                // From 11.28 pnpm's frozen install compares what its plain one doesn't.
                if manager == "pnpm@11.29.1" {
                    let stderr = one_line(&project.nub_fails(&["install", "--frozen-lockfile"]));
                    assert!(stderr.contains("which is at 1.2.3"), "{case}: {stderr}");
                } else {
                    project.nub(&["install", "--frozen-lockfile"]);
                }
                project.nub_outside_ci(&["install"]);
            } else {
                let stderr = project.nub_fails(&["install"]);
                assert!(
                    stderr.contains("ERR_NUB_NO_MATCHING_VERSION") && stderr.contains("1.2.3"),
                    "{case}:\n{stderr}"
                );
            }
            assert!(!registry.asked().contains(&"/ui".to_string()), "{case}");
        }
    }
}

/// A link in a lockfile names a folder, so nothing there says that the project in it
/// became another. A frozen install refuses where the project's own package manager
/// does, and a plain one resolves again.
#[test]
fn a_lockfile_is_behind_a_linked_project_that_no_longer_fits() {
    let registry = Registry::start(&[Package {
        spec: "ui@1.0.0",
        source: "module.exports = 'registry';",
        ..Default::default()
    }]);
    let link = "linkWorkspacePackages: true";
    let changes = ["version", "name", "gone", "unlisted"];
    // What the frozen install refuses, and what a plain one leaves as it is.
    for (manager, refused, kept) in [
        ("npm@12.2.0", "version name", ""),
        ("bun@1.5.0", "version name gone unlisted", ""),
        ("pnpm@11.27.1", "", "name"),
        ("pnpm@11.29.1", "version gone", "name"),
        ("pnpm@12.30.1", "version name", ""),
        ("nub@1.0.0", "version name", ""),
    ] {
        for change in changes {
            let case = format!("{manager}, {change}");
            let project = ui_workspace(&registry, manager, link, "1.0.0");
            let app = json!({ "name": "app", "dependencies": { "ui": "^1.0.0" } });
            project.write("packages/app/package.json", &app.to_string());
            project.nub(&["install"]);
            assert_eq!(project.load("./packages/app"), "member", "{case}");

            let changed = match change {
                "version" => json!({ "name": "ui", "version": "2.0.0" }),
                _ => json!({ "name": "other", "version": "1.0.0" }),
            };
            match change {
                "gone" => std::fs::remove_dir_all(project.dir.join("packages/ui")).unwrap(),
                "unlisted" => {
                    for file in ["package.json", "pnpm-workspace.yaml"] {
                        if project.dir.join(file).exists() {
                            let listed = project.read(file).replace("packages/*", "packages/app");
                            project.write(file, &listed);
                        }
                    }
                }
                _ => project.write("packages/ui/package.json", &changed.to_string()),
            }
            if refused.contains(change) {
                let stderr = one_line(&project.nub_fails(&["ci"]));
                let reason = match (manager, change) {
                    ("npm@12.2.0" | "bun@1.5.0", "name") => "packages/ui is named other",
                    _ => "packages/app: ui: manifest says ^1.0.0",
                };
                assert!(stderr.contains(reason), "{case}: {stderr}");
            } else {
                project.nub(&["ci"]);
            }

            let plain = if kept.contains(change) {
                "member"
            } else {
                "registry"
            };
            project.nub_outside_ci(&["install"]);
            assert_eq!(project.load("./packages/app"), plain, "{case}");
            let again = project.nub_outside_ci(&["install"]);
            assert!(again.contains("Already up to date"), "{case}: {again}");
            project.nub(&["ci"]);
        }
    }
}

/// `remove` installs from the lockfile it has trimmed, unless that is behind a project.
#[test]
fn a_removal_installs_again_where_a_linked_project_no_longer_fits() {
    let registry = Registry::start(&[
        Package {
            spec: "ui@1.0.0",
            source: "module.exports = 'registry';",
            ..Default::default()
        },
        Package {
            spec: "gone@1.0.0",
            ..Default::default()
        },
    ]);
    let project = registry.project();
    let root = json!({ "name": "root", "packageManager": "pnpm@12.30.1",
        "dependencies": { "ui": "^1.0.0", "gone": "1.0.0" } });
    let ui = |version: &str| json!({ "name": "ui", "version": version }).to_string();
    let settings = "linkWorkspacePackages: true\npackages: [packages/ui]\n";
    project.write("package.json", &root.to_string());
    project.write("pnpm-workspace.yaml", settings);
    project.write("packages/ui/package.json", &ui("1.0.0"));
    project.nub(&["install"]);

    // `remove` trims a lockfile that lists the root alone.
    let lockfile = project.read("pnpm-lock.yaml");
    let unlisted = lockfile.replace("  packages/ui: {}\n", "");
    assert_ne!(unlisted, lockfile);
    project.write("pnpm-lock.yaml", &unlisted);
    project.write("packages/ui/package.json", &ui("2.0.0"));
    project.nub_outside_ci(&["remove", "gone"]);
    assert_eq!(project.load("ui"), "registry");
}

/// npm links each workspace at the root, whatever range the root has for it, and Bun
/// and pnpm 11 don't compare a peer's range with the project's version.
#[test]
fn a_linked_project_can_leave_a_range_its_package_manager_ignores() {
    let registry = Registry::start(&[Package {
        spec: "ui@1.0.0",
        source: "module.exports = 'registry';",
        ..Default::default()
    }]);
    let link = "linkWorkspacePackages: true";
    for (manager, by_root, group, plain) in [
        ("npm@12.2.0", true, "devDependencies", "member"),
        ("bun@1.5.0", false, "peerDependencies", "registry"),
        ("pnpm@11.29.1", false, "peerDependencies", "registry"),
        ("pnpm@11.29.1", true, "peerDependencies", "registry"),
    ] {
        let project = ui_workspace(&registry, manager, link, "1.0.0");
        let mut root: Value = serde_json::from_str(&project.read("package.json")).unwrap();
        let mut app = json!({ "name": "app" });
        let importer = if by_root { &mut root } else { &mut app };
        importer[group] = json!({ "ui": "^1.0.0" });
        project.write("package.json", &root.to_string());
        project.write("packages/app/package.json", &app.to_string());
        project.nub(&["install"]);
        let ui = json!({ "name": "ui", "version": "2.0.0" });
        project.write("packages/ui/package.json", &ui.to_string());

        let from = if by_root { "ui" } else { "./packages/app" };
        project.nub(&["ci"]);
        assert_eq!(project.load(from), "member", "{manager}");
        project.nub_outside_ci(&["install"]);
        assert_eq!(project.load(from), plain, "{manager}");
        let again = project.nub_outside_ci(&["install"]);
        assert!(again.contains("Already up to date"), "{manager}: {again}");
        project.nub(&["ci"]);
    }
}

/// A pnpmfile can swap an installed package's dependency for a project of the
/// workspace, under that dependency's name. pnpm doesn't count one as exotic, by
/// whichever protocol the hook names it.
#[test]
fn a_hook_can_point_an_installed_package_at_a_member() {
    let registry = Registry::start(&[
        Package {
            spec: "heavy@1.0.0",
            source: "module.exports = 'heavy';",
            ..Default::default()
        },
        Package {
            spec: "tool@1.0.0",
            dependencies: &["heavy@1.0.0"],
            source: "module.exports = require('heavy');",
            ..Default::default()
        },
        Package {
            spec: "leaf@1.0.0",
            ..Default::default()
        },
    ]);
    let by_name = "workspace:@acme/stub@*";
    for (manager, stub) in [
        ("pnpm@10.34.10", by_name),
        ("pnpm@11.29.1", by_name),
        ("pnpm@12.30.1", by_name),
        ("pnpm@10.34.10", "link:packages/stub"),
        ("pnpm@11.29.1", "link:./packages/stub"),
        ("pnpm@12.30.1", "link:packages/stub"),
    ] {
        let hook = format!(
            "module.exports = {{ hooks: {{ readPackage(pkg) {{
                if (pkg.name === 'tool') pkg.dependencies.heavy = '{stub}';
                return pkg;
            }} }} }};"
        );
        let project = registry.project();
        let manifest = |dependencies: Value| {
            let root = json!({ "name": "root", "private": true, "packageManager": manager,
                "dependencies": dependencies });
            project.write("package.json", &root.to_string());
        };
        manifest(json!({ "tool": "1.0.0" }));
        project.write(
            "pnpm-workspace.yaml",
            "packages: [\"packages/*\"]\nblockExoticSubdeps: true\n",
        );
        project.write(".pnpmfile.cjs", &hook);
        project.write(
            "packages/stub/package.json",
            r#"{ "name": "@acme/stub", "version": "1.0.0" }"#,
        );
        project.write("packages/stub/index.js", "module.exports = 'stub';");

        project.nub(&["install"]);
        assert_eq!(project.load("tool"), "stub", "{manager}, {stub}");
        let lockfile = project.read("pnpm-lock.yaml");
        assert!(
            lockfile.contains("heavy: link:packages/stub"),
            "{manager}, {stub}:\n{lockfile}"
        );
        // The edge then comes from the lockfile, as the link.
        manifest(json!({ "tool": "1.0.0", "leaf": "1.0.0" }));
        project.nub(&["install", "--no-frozen-lockfile"]);
        assert_eq!(project.load("tool"), "stub", "{manager}, from the lockfile");
    }

    // A folder that is no project of the workspace is exotic.
    let project = registry.project();
    project.depend("pnpm@11.29.1", &["tool"]);
    project.write("pnpm-workspace.yaml", "blockExoticSubdeps: true\n");
    project.write("vendored/package.json", r#"{ "name": "vendored" }"#);
    let hook = "module.exports = { hooks: { readPackage(pkg) {
        if (pkg.name === 'tool') pkg.dependencies.heavy = 'link:vendored';
        return pkg;
    } } };";
    project.write(".pnpmfile.cjs", hook);
    let stderr = project.nub_fails(&["install"]);
    assert!(stderr.contains("link:vendored"), "{stderr}");
}

/// Where a project or an override names the address of an archive on the registry, pnpm asks
/// the registry for that version, and pnpm 11 and 12 refuse a lockfile that has the address
/// below a package.
#[test]
fn an_archive_on_the_registry_is_locked_as_its_version() {
    let packages = |marker: &'static str| {
        let package = |spec, dependencies, source| Package {
            spec,
            dependencies,
            source,
            ..Default::default()
        };
        [
            package("a@1.0.0", &[], marker),
            package("a@1.1.0", &[], "module.exports = 'a@1.1.0';"),
            package("b@1.0.0", &[], "module.exports = 'b@1.0.0';"),
            package("@acme/lib@1.0.0", &[], "module.exports = 'lib@1.0.0';"),
            package(
                "carrier@1.0.0",
                &["a@^1.0.0"],
                "module.exports = require('a');",
            ),
            package("other@1.0.0", &[], ""),
        ]
    };
    let managers = ["npm@11.21.3", "pnpm@11.29.1", "bun@1.5.0"].map(|spec| Package {
        spec,
        runs: true,
        ..Default::default()
    });
    let published = packages("module.exports = 'a@1.0.0';").into_iter();
    let published: Vec<Package> = published.chain(managers).collect();
    let registry = Registry::start(&published);
    let elsewhere = Registry::start(&packages("module.exports = 'elsewhere';"));
    let at = |name| format!("{}{}", registry.url, archive_path(name, "1.0.0"));
    let (a, b, lib) = (at("a"), at("b"), at("@acme/lib"));
    let nub = concat!("nub@", env!("CARGO_PKG_VERSION"));
    let project = |manager: &str, dependencies: Value, overrides: Option<&str>| {
        let project = registry.project();
        let mut manifest = json!({ "name": "app", "private": true, "packageManager": manager,
            "dependencies": dependencies });
        if let Some(address) = overrides {
            let overrides = json!({ "a": address });
            match manager {
                "pnpm@10.34.4" => manifest["pnpm"] = json!({ "overrides": overrides }),
                _ if manager.starts_with("pnpm") => {
                    project.write("pnpm-workspace.yaml", &format!("overrides: {overrides}\n"));
                }
                _ => manifest["overrides"] = overrides,
            }
        }
        project.write("package.json", &manifest.to_string());
        project
    };
    for (manager, file) in [
        ("pnpm@10.34.4", "pnpm-lock.yaml"),
        ("pnpm@11.29.1", "pnpm-lock.yaml"),
        ("pnpm@12.30.1", "pnpm-lock.yaml"),
        (nub, "nub.lock"),
    ] {
        for (name, spec, overrides, locked, loads) in [
            ("a", &a[..], None, "a@1.0.0", "a@1.0.0"),
            ("x", &a, None, "a@1.0.0", "a@1.0.0"),
            ("@acme/lib", &lib, None, "@acme/lib@1.0.0", "lib@1.0.0"),
            ("carrier", "1.0.0", Some(&a[..]), "a@1.0.0", "a@1.0.0"),
            ("carrier", "1.0.0", Some(&b), "b@1.0.0", "b@1.0.0"),
        ] {
            let case = format!("{manager}, {name}: {spec}, {overrides:?}");
            let app = project(manager, json!({ name: spec }), overrides);
            // `nub.lock` has a package under the name that asks for it.
            let key = match (manager == nub, name, overrides) {
                (true, "x", _) => "x@1.0.0",
                (true, _, Some(_)) => "a@1.0.0",
                _ => locked,
            };
            let is_by_version = |lockfile: &str| {
                let keys = [format!("\n  {key}:"), format!("\n  '{key}':")];
                let has_key = keys.iter().any(|key| lockfile.contains(key));
                assert!(
                    has_key && !lockfile.contains("tarball:"),
                    "{case}:\n{lockfile}"
                );
            };
            app.nub(&["install"]);
            let lockfile = app.read(file);
            is_by_version(&lockfile);
            app.nub(&["install", "--frozen-lockfile"]);
            assert_eq!(app.load(name), loads, "{case}");

            // Nub used to write the address. Such a file installs, and the next resolve
            // repairs it.
            if locked != "a@1.0.0" || name == "x" {
                continue;
            }
            let sum = &registry.integrity[locked];
            let archive = format!("{{integrity: {sum}, tarball: {a}}}\n    version: 1.0.0");
            let mut older = lockfile
                .replace(&format!("{{integrity: {sum}}}"), &archive)
                .replace("\n  a@1.0.0:", &format!("\n  a@{a}:"))
                .replace("\n      a: 1.0.0", &format!("\n      a: {a}"));
            if name == "a" {
                older = older.replace("        version: 1.0.0", &format!("        version: {a}"));
            }
            app.write(file, &older);
            app.nub(&["install", "--frozen-lockfile"]);
            assert_eq!(app.load(name), loads, "{case}, by address");
            assert_eq!(app.read(file), older, "{case}");
            let mut manifest: Value = serde_json::from_str(&app.read("package.json")).unwrap();
            manifest["dependencies"]["other"] = json!("1.0.0");
            app.write("package.json", &manifest.to_string());
            app.nub(&["install", "--no-frozen-lockfile"]);
            is_by_version(&app.read(file));
        }

        // An archive on another host, and one that the registry doesn't list.
        let foreign = format!("{}{}", elsewhere.url, archive_path("a", "1.0.0"));
        let app = project(manager, json!({ "a": foreign }), None);
        app.nub(&["install"]);
        assert_eq!(app.load("a"), "elsewhere", "{manager}");
        let lockfile = app.read(file);
        assert!(
            lockfile.contains(&format!("a@{foreign}")),
            "{manager}:\n{lockfile}"
        );
        let missing = format!("{}{}", registry.url, archive_path("a", "1.0.1"));
        let app = project(manager, json!({ "a": missing }), None);
        let stderr = app.nub_fails(&["install"]);
        assert!(
            stderr.contains("ERR_NUB_NO_MATCHING_VERSION"),
            "{manager}: {stderr}"
        );
    }

    // The other formats have the address, and a switch writes the form of the new one.
    for (manager, file, recorded) in [
        (
            "npm@11.21.3",
            "package-lock.json",
            format!("\"resolved\": \"{a}\""),
        ),
        ("bun@1.5.0", "bun.lock", format!("\"x\": [\"a@{a}\"")),
    ] {
        let app = project(manager, json!({ "x": a, "@acme/lib": lib }), None);
        app.nub(&["install"]);
        assert_eq!(app.load("x"), "a@1.0.0", "{manager}");
        let lockfile = app.read(file);
        assert!(lockfile.contains(&recorded), "{manager}:\n{lockfile}");
        app.nub(&["pm", "use", "pnpm@11.29.1"]);
        let by_version = app.read("pnpm-lock.yaml");
        assert!(
            by_version.contains("version: a@1.0.0\n") && !by_version.contains("tarball:"),
            "{manager}:\n{by_version}"
        );
        app.nub(&["install", "--frozen-lockfile"]);
        app.nub(&["pm", "use", manager]);
        assert_eq!(app.read(file), lockfile, "{manager}");
        app.nub(&["install", "--frozen-lockfile"]);
        assert_eq!(app.load("x"), "a@1.0.0", "{manager}");
    }

    // A package's own dependency on an address stays exotic.
    let app = project("pnpm@11.29.1", json!({ "carrier": "1.0.0" }), None);
    app.write("pnpm-workspace.yaml", "blockExoticSubdeps: true\n");
    let hook = format!(
        "module.exports = {{ hooks: {{ readPackage(pkg) {{
            if (pkg.name === 'carrier') pkg.dependencies.a = '{a}';
            return pkg;
        }} }} }};"
    );
    app.write(".pnpmfile.cjs", &hook);
    let stderr = app.nub_fails(&["install"]);
    assert!(stderr.contains("blockExoticSubdeps"), "{stderr}");
}

/// Only the project may link one of its own there: pnpm 11 and 12 refuse a link that the
/// package was published with, whatever else a hook changes in it.
#[test]
fn a_published_package_cannot_link_a_workspace_project() {
    let registry = Registry::start(&[
        Package {
            spec: "needs@1.0.0",
            dependencies: &["ui@link:packages/ui"],
            ..Default::default()
        },
        Package {
            spec: "peer@1.0.0",
            peers: &["ui@link:packages/ui"],
            source: "module.exports = require('ui');",
            ..Default::default()
        },
        Package {
            spec: "leaf@1.0.0",
            ..Default::default()
        },
    ]);
    let adds = "pkg.dependencies.leaf = '1.0.0'";
    let links = "pkg.dependencies.ui = 'link:./packages/ui'";
    for (manager, package, change, installs) in [
        ("pnpm@10.34.4", "needs", "", false),
        ("pnpm@11.29.1", "needs", "", false),
        ("pnpm@11.29.1", "needs", adds, false),
        ("pnpm@11.29.1", "needs", links, true),
        ("pnpm@11.29.1", "peer", "", false),
        ("pnpm@12.30.1", "needs", "", false),
    ] {
        let project = registry.workspace(manager, &json!({}), &[("ui", json!({}))]);
        project.depend(manager, &[package]);
        project
            .member("ui")
            .write("index.js", "module.exports = 'ui';");
        let hook = format!(
            "module.exports = {{ hooks: {{ readPackage(pkg) {{
                if (pkg.name === '{package}') {{ {change} }}
                return pkg;
            }} }} }};"
        );
        project.write(".pnpmfile.cjs", &hook);
        let out = project.run(&["install"]);
        let stderr = String::from_utf8_lossy(&out.stderr);
        let lockfile = std::fs::read_to_string(project.dir.join("pnpm-lock.yaml"));
        let edge = "\n    dependencies:\n      ui: link:packages/ui";
        let is_linked = lockfile.is_ok_and(|text| text.contains(edge));
        let case = format!("{manager}, {package}, {change:?}");
        assert_eq!(is_linked, installs, "{case}:\n{stderr}");
        assert!(
            is_linked || package == "peer" || stderr.contains("link:packages/ui"),
            "{case}"
        );
    }
}

/// pnpm 11.29 and 12.23 began to hold a lockfile to `blockExoticSubdeps`. It can't tell who
/// asked for a link to a project, so that one passes.
#[test]
fn an_install_holds_a_lockfile_to_block_exotic_subdeps_as_its_pnpm_does() {
    let package = |spec| Package {
        spec,
        ..Default::default()
    };
    let registry = Registry::start(&[package("tool@1.0.0"), package("ui@1.0.0")]);
    let archive = format!("{}{}", registry.url, archive_path("ui", "1.0.0"));
    let (to_folder, to_project) = ("link:vendored", "link:packages/ui");
    let old = "pnpm@11.28.12";
    let new = "pnpm@11.29.0";
    for (manager, setting, to, installs) in [
        ("pnpm", "", to_folder, true),
        ("pnpm@10.34.4", "", to_folder, true),
        (old, "", to_folder, true),
        (old, "", &archive, true),
        (new, "", to_project, true),
        (new, "", to_folder, false),
        (new, "", &archive, false),
        (new, "trustLockfile: true", &archive, true),
        ("pnpm@12.22.0", "", to_folder, true),
        ("pnpm@12.23.0", "", to_folder, false),
        ("pnpm@12.23.0", "", &archive, false),
    ] {
        let project = registry.workspace(manager, &json!({}), &[("ui", json!({}))]);
        project.depend(manager, &["tool"]);
        project.write("vendored/package.json", r#"{ "name": "ui" }"#);
        let yaml = format!("{}{setting}\n", project.read("pnpm-workspace.yaml"));
        project.write("pnpm-workspace.yaml", &yaml);
        project.nub(&["install", "--lockfile-only"]);
        let mut lockfile = project.read("pnpm-lock.yaml");
        let snapshot = "  tool@1.0.0: {}\n";
        assert!(lockfile.contains(snapshot), "{lockfile}");
        let edge = format!("  tool@1.0.0:\n    dependencies:\n      ui: {to}\n");
        lockfile = lockfile.replace(snapshot, &edge);
        if to == archive {
            let integrity = &registry.integrity["ui@1.0.0"];
            let entry = format!(
                "  ui@{to}:\n    resolution: {{integrity: {integrity}, tarball: {to}}}\n    version: 1.0.0\n"
            );
            lockfile = lockfile.replace("\nsnapshots:\n", &format!("{entry}\nsnapshots:\n"));
            lockfile += &format!("\n  ui@{to}: {{}}\n");
        }
        for args in [
            &["install", "--frozen-lockfile"][..],
            &["install"],
            &["install", "--lockfile-only"],
        ] {
            let case = format!("{manager}, {setting:?}, {to}, {args:?}");
            project.write("pnpm-lock.yaml", &lockfile);
            let _ = std::fs::remove_dir_all(project.dir.join("node_modules"));
            let out = project.command(args).env("CI", "false").output().unwrap();
            let stderr = String::from_utf8_lossy(&out.stderr);
            assert_eq!(out.status.success(), installs, "{case}:\n{stderr}");
            for part in [
                "ERR_NUB_BLOCKED_EXOTIC_SUBDEP",
                "run `nub config set blockExoticSubdeps false`",
            ] {
                let is_said = one_line(&stderr).contains(part);
                assert_eq!(is_said, !installs, "{case}, {part}:\n{stderr}");
            }
            let links = installs && !args.contains(&"--lockfile-only");
            let tool = project.dir.join("node_modules/tool");
            assert_eq!(tool.exists(), links, "{case}");
        }
        if !installs {
            // What the message says to run.
            project.nub(&["config", "set", "blockExoticSubdeps", "false"]);
            project.nub(&["install", "--frozen-lockfile"]);
        }
    }
}

/// What a project gets by its own doing is not exotic in its lockfile either: another
/// project, by `workspace:` and from wherever that one is published, and the archive that
/// it gives a package for a peer.
#[test]
fn a_locked_project_or_peer_is_not_exotic() {
    let registry = Registry::start(&[
        Package {
            spec: "wants@1.0.0",
            dependencies: &["ui@workspace:^1.0.0"],
            source: "module.exports = require('ui');",
            ..Default::default()
        },
        Package {
            spec: "page@1.0.0",
            peers: &["theme@^1.0.0"],
            source: "module.exports = require('theme');",
            ..Default::default()
        },
        Package {
            spec: "theme@1.0.0",
            source: "module.exports = 'theme';",
            ..Default::default()
        },
    ]);
    let archive = format!("{}{}", registry.url, archive_path("theme", "1.0.0"));
    let app = json!({ "dependencies": {
        "page": "1.0.0", "theme": archive, "wants": "1.0.0" } });
    for (setting, publish) in [
        ("", json!({})),
        ("", json!({ "directory": "dist" })),
        ("sharedWorkspaceLockfile: false", json!({})),
        (
            "sharedWorkspaceLockfile: false",
            json!({ "directory": "dist" }),
        ),
    ] {
        let ui = json!({ "publishConfig": publish });
        let members = [("app", app.clone()), ("ui", ui)];
        let project = registry.workspace("pnpm@11.29.1", &json!({}), &members);
        let yaml = format!("{}{setting}\n", project.read("pnpm-workspace.yaml"));
        project.write("pnpm-workspace.yaml", &yaml);
        let published = publish["directory"].as_str().unwrap_or_default();
        let ui = project.dir.join("packages/ui").join(published);
        std::fs::create_dir_all(&ui).unwrap();
        std::fs::write(ui.join("index.js"), "module.exports = 'project';").unwrap();
        project.nub(&["install"]);
        let app = project.member("app");
        for (at, args) in [
            (&project, &["install", "--frozen-lockfile"][..]),
            (&app, &["install", "--frozen-lockfile"]),
            (
                &project,
                &["--filter", "app", "install", "--frozen-lockfile"],
            ),
        ] {
            for folder in [&project, &app] {
                let _ = std::fs::remove_dir_all(folder.dir.join("node_modules"));
            }
            at.nub(args);
            let case = format!("{setting:?}, {publish}, {args:?}");
            assert_eq!(app.load("wants"), "project", "{case}");
            assert_eq!(app.load("page"), "theme", "{case}");
        }
    }
}

/// An override replaces what `blockExoticSubdeps` refuses, so nothing is left to refuse.
#[test]
fn an_override_replaces_an_exotic_dependency() {
    let archive = &["ui@https://example.com/ui.tgz"];
    let registry = Registry::start(&[
        Package {
            spec: "links@1.0.0",
            dependencies: &["ui@link:packages/ui"],
            source: "module.exports = require('ui');",
            ..Default::default()
        },
        Package {
            spec: "fetches@1.0.0",
            dependencies: archive,
            source: "module.exports = require('ui');",
            ..Default::default()
        },
        Package {
            spec: "may-fetch@1.0.0",
            optional: archive,
            source: "module.exports = require('ui');",
            ..Default::default()
        },
        Package {
            spec: "ui@1.0.0",
            source: "module.exports = 'registry';",
            ..Default::default()
        },
    ]);
    let of_one = "{ 'fetches>ui': 1.0.0 }";
    for (packages, overrides, gets) in [
        (
            &["links", "fetches", "may-fetch"][..],
            "{ ui: 1.0.0 }",
            "registry",
        ),
        (
            &["links", "fetches"],
            "{ ui: 'link:packages/ui' }",
            "project",
        ),
        (&["fetches"], of_one, "registry"),
        (&["links"], of_one, ""),
    ] {
        let manager = "pnpm@11.29.1";
        let project = registry.workspace(manager, &json!({}), &[("ui", json!({}))]);
        project.depend(manager, packages);
        let ui = project.member("ui");
        ui.write("index.js", "module.exports = 'project';");
        let yaml = project.read("pnpm-workspace.yaml");
        let yaml = format!("{yaml}overrides: {overrides}\n");
        project.write("pnpm-workspace.yaml", &yaml);
        if gets.is_empty() {
            let stderr = project.nub_fails(&["install"]);
            assert!(stderr.contains("blockExoticSubdeps"), "{stderr}");
            continue;
        }
        project.nub(&["install"]);
        for package in packages {
            assert_eq!(project.load(package), gets, "{package}, {overrides}");
        }
    }
}

#[test]
fn without_the_setting_a_plain_range_gets_what_the_package_manager_gives_it() {
    let registry = Registry::start(&[Package {
        spec: "ui@1.2.3",
        source: "module.exports = 'registry';",
        ..Default::default()
    }]);
    for (manager, gets) in [
        ("pnpm", "registry"),
        ("pnpm@10.34.10", "registry"),
        ("pnpm@>=8", "registry"),
        ("pnpm@8.15.9", "member"),
        ("npm@11.19.0", "member"),
        ("bun@1.3.14", "member"),
        ("nub", "member"),
    ] {
        let project = registry.project();
        let mut root = json!({ "name": "root", "private": true });
        if manager.starts_with("pnpm") {
            project.write("pnpm-workspace.yaml", "packages: [\"packages/*\"]\n");
        } else {
            root["workspaces"] = json!(["packages/*"]);
        }
        if let Some((name, version)) = manager.split_once('@') {
            root["devEngines"] = json!({ "packageManager": { "name": name, "version": version } });
        }
        project.write("package.json", &root.to_string());
        project.write(
            "packages/ui/package.json",
            r#"{ "name": "ui", "version": "1.2.3" }"#,
        );
        project.write("packages/ui/index.js", "module.exports = 'member';");
        project.write(
            "packages/app/package.json",
            r#"{ "name": "app", "version": "1.0.0", "dependencies": { "ui": "^1.0.0" } }"#,
        );
        project.write("packages/app/index.js", "module.exports = require('ui');");
        project.nub(&["install"]);
        assert_eq!(project.load("./packages/app"), gets, "{manager}");
    }
}

/// pnpm says only that the registry has no such package.
#[test]
fn a_sibling_the_registry_lacks_is_named_with_the_setting_that_links_it() {
    let registry = Registry::start(&[]);
    let project = registry.project();
    project.write(
        "package.json",
        r#"{ "name": "root", "private": true, "packageManager": "pnpm@10.34.10" }"#,
    );
    let workspace = "packages: [\"packages/*\"]\n";
    project.write("pnpm-workspace.yaml", workspace);
    let ui = r#"{ "name": "ui", "version": "1.2.3" }"#;
    project.write("packages/ui/package.json", ui);
    let app = |range: &str| json!({ "name": "app", "dependencies": { "ui": range } }).to_string();

    project.write("packages/app/package.json", &app("^1.0.0"));
    let told = project.nub_fails(&["install"]);
    for part in [
        "`ui` is a package",
        "workspace:^1.0.0",
        "linkWorkspacePackages:",
    ] {
        assert!(told.contains(part), "{part:?} is missing from:\n{told}");
    }
    // Linking would not help here.
    project.write("packages/app/package.json", &app("^2.0.0"));
    let told = project.nub_fails(&["install"]);
    assert!(!told.contains("is a package"), "{told}");

    project.write("packages/app/package.json", &app("^1.0.0"));
    project.write(
        "pnpm-workspace.yaml",
        &format!("{workspace}linkWorkspacePackages: true\n"),
    );
    project.nub(&["install"]);
}

/// What an update moves, as pnpm 11 and npm have it: everything within range,
/// or what is named, wherever the project's tree has it.
#[test]
fn an_update_moves_indirect_dependencies_too() {
    let registry = two_releases_of_each();
    for (file, manager) in FORMATS {
        for (args, direct, left) in [
            ([].as_slice(), "1.1.0,1.1.0", "1.1.0"),
            (&["--depth", "0"], "1.1.0,1.0.0", "1.1.0"),
            (&["direct"], "1.1.0,1.0.0", "1.0.0"),
            (&["direct", "--latest"], "1.1.0,1.1.0", "1.0.0"),
            (&["deep"], "1.0.0,1.1.0", "1.0.0"),
            (&["d*"], "1.1.0,1.1.0", "1.0.0"),
            (&["!d*"], "1.0.0,1.0.0", "1.1.0"),
        ] {
            let (project, _) = registry.locked_behind(file, manager, &["direct", "left"]);
            project.nub(&[&["update"], args].concat());
            assert_eq!(project.load("direct"), direct, "{file} {args:?}");
            assert_eq!(project.load("left"), left, "{file} {args:?}");
        }
    }
}

/// A version the project pins serves what depends on it too, as in a fresh
/// install.
#[test]
fn an_update_shares_the_version_the_project_pins() {
    let registry = two_releases_of_each();
    for (file, manager) in FORMATS {
        let project = registry.project();
        project.depend(manager, &["direct", "deep"]);
        let pinned = project
            .read("package.json")
            .replace(r#""deep":"^1.0.0""#, r#""deep":"1.0.0""#);
        project.write("package.json", &pinned);
        for args in [["update"].as_slice(), &["update", "deep", "direct"]] {
            registry.lock_behind(&project, file);
            project.nub(args);
            assert_eq!(project.load("direct"), "1.1.0,1.0.0", "{file} {args:?}");
        }
    }
}

/// A peer that only the project itself asks for is a dependency like the others,
/// but for its range, which stays.
#[test]
fn an_update_moves_the_peers_of_the_project() {
    let registry = two_releases_of_each();
    for (file, manager) in FORMATS {
        for (args, versions) in [
            (["update"].as_slice(), "1.1.0,1.1.0"),
            (&["update", "direct"], "1.1.0,1.0.0"),
        ] {
            let project = registry.project();
            project.depend(manager, &["left"]);
            let peers = r#""peerDependencies":{"direct":"^1.0.0"},"dependencies":"#;
            let manifest = project.read("package.json");
            project.write(
                "package.json",
                &manifest.replace(r#""dependencies":"#, peers),
            );
            registry.lock_behind(&project, file);
            project.nub(args);
            assert_eq!(project.load("direct"), versions, "{file} {args:?}");
            let manifest: Value = serde_json::from_str(&project.read("package.json")).unwrap();
            assert_eq!(manifest["peerDependencies"]["direct"], "^1.0.0", "{file}");
        }
    }
}

/// An old version that another package asks for doesn't take what the rest of
/// the tree has back to it.
#[test]
fn an_update_shares_no_version_below_the_locked_one() {
    let package = |spec, dependencies, source| Package {
        spec,
        dependencies,
        source,
        ..Default::default()
    };
    let registry = Registry::start(&[
        package(
            "outer@1.0.0",
            &["lib@^1.0.0"],
            "module.exports = require('lib')",
        ),
        package(
            "lib@1.0.0",
            &["tool@^1.0.0"],
            "module.exports = require('tool')",
        ),
        package(
            "exact@1.0.0",
            &["tool@1.0.0"],
            "module.exports = require('tool')",
        ),
        package("tool@1.0.0", &[], "module.exports = '1.0.0'"),
        package("tool@1.1.0", &[], "module.exports = '1.1.0'"),
    ]);
    for (file, manager) in FORMATS {
        let project = registry.project();
        project.depend(manager, &["outer"]);
        for args in [["install"].as_slice(), &["add", "exact"], &["update"]] {
            project.nub(args);
            assert_eq!(project.load("outer"), "1.1.0", "{file} {args:?}");
        }
        assert_eq!(project.load("exact"), "1.0.0", "{file}");
    }
}

/// The second project to move to a version finds it in the lockfile already,
/// and what is below it moves all the same. A member that is a workspace of its
/// own still depends on its siblings in the outer one.
#[test]
fn a_recursive_update_moves_indirect_dependencies_for_every_project() {
    let registry = two_releases_of_each();
    let ranges = json!({ "direct": "^1.0.0" });
    for (file, manager) in FORMATS {
        // pnpm takes a plain range from the registry; npm doesn't read `workspace:`.
        let lib = if manager.starts_with("pnpm") {
            "workspace:1.0.0"
        } else {
            "1.0.0"
        };
        let nested = json!({
            "workspaces": ["apps/*"], "dependencies": { "direct": "^1.0.0", "lib": lib },
        });
        let project = registry.workspace(
            manager,
            &json!({ "dependencies": ranges }),
            &[("lib", json!({})), ("nested", nested)],
        );
        registry.lock_behind(&project, file);

        project.nub(&["update", "-r"]);
        let lockfile = project.read(file);
        for old in ["direct@1.0.0", "deep@1.0.0"] {
            let integrity = &registry.integrity[old];
            assert!(!lockfile.contains(integrity), "{old}:\n{lockfile}");
        }
    }

    // Each project with a lockfile, and an install, of its own.
    let members = [("member", json!({ "dependencies": ranges }))];
    let project = registry.workspace("pnpm@10.34.9", &json!({ "dependencies": ranges }), &members);
    let yaml = "packages: ['packages/*']\nsharedWorkspaceLockfile: false\n";
    project.write("pnpm-workspace.yaml", yaml);
    let member = project.member("member");
    registry.lock_behind(&project, "pnpm-lock.yaml");
    registry.lock_behind(&member, "pnpm-lock.yaml");
    project.nub(&["update", "-r"]);
    for project in [&project, &member] {
        assert_eq!(project.load("direct"), "1.1.0,1.1.0");
    }
}

/// The overrides, catalogs and settings of a workspace are its root's, wherever
/// in it the command runs.
#[test]
fn an_update_in_a_member_follows_the_workspace_root() {
    let registry = two_releases_of_each();
    let ranges = json!({ "dependencies": { "direct": "^1.0.0" } });
    for (file, manager) in FORMATS {
        let overrides = json!({ "overrides": { "direct": "1.0.0" } });
        let root = if manager.starts_with("pnpm") {
            json!({ "pnpm": overrides })
        } else {
            overrides
        };
        let project = registry.workspace(manager, &root, &[("member", ranges.clone())]);
        registry.lock_behind(&project, file);
        let member = project.member("member");
        member.nub(&["update"]);
        assert_eq!(member.load("direct"), "1.0.0,1.1.0", "{file}");
    }
}

/// The range of a catalog entry is every project's that asks for it, so they move
/// together, as in pnpm 12.
#[test]
fn an_update_moves_a_catalog_entry_for_every_project() {
    let registry = two_releases_of_each();
    let uses = json!({ "dependencies": { "left": "catalog:", "right": "^1.0.0" } });
    for updated in ["", "packages/member"] {
        let project = registry.workspace("pnpm@10.34.9", &uses, &[("member", uses.clone())]);
        let yaml = "packages: ['packages/*']\ncatalog:\n  left: ^1.0.0\n";
        project.write("pnpm-workspace.yaml", yaml);
        registry.lock_behind(&project, "pnpm-lock.yaml");

        let member = project.member("member");
        let (updated, other) = match updated {
            "" => (&project, &member),
            _ => (&member, &project),
        };
        updated.nub(&["update"]);
        assert!(project.read("pnpm-workspace.yaml").contains("left: ^1.1.0"));
        assert_eq!(updated.load("left"), "1.1.0");
        assert_eq!(other.load("left"), "1.1.0");
        assert_eq!(other.load("right"), "1.0.0");
    }
}

/// A patch names one version, so an update that leaves it without a package
/// fails, as in pnpm, and nothing is written before that is known.
#[test]
fn an_update_that_a_patch_refuses_changes_no_file() {
    let registry = two_releases_of_each();
    let uses = json!({ "dependencies": { "direct": "^1.0.0", "left": "catalog:" } });
    let project = registry.workspace("pnpm@10.34.9", &uses, &[("member", uses.clone())]);
    let yaml = "packages: ['packages/*']\ncatalog:\n  left: ^1.0.0\n";
    project.write("pnpm-workspace.yaml", yaml);
    registry.lock_behind(&project, "pnpm-lock.yaml");
    project.write(
        "direct.patch",
        "--- /dev/null\n+++ b/patched.txt\n@@ -0,0 +1 @@\n+patched\n",
    );
    project.write(
        "pnpm-workspace.yaml",
        &format!("{yaml}patchedDependencies:\n  direct@1.0.0: direct.patch\n"),
    );
    project.nub(&["install", "--no-frozen-lockfile"]);

    let files = [
        "package.json",
        "packages/member/package.json",
        "pnpm-workspace.yaml",
        "pnpm-lock.yaml",
    ];
    let before = files.map(|file| project.read(file));
    let out = project.run(&["update", "-r"]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success(), "{stderr}");
    assert!(stderr.contains("direct@1.0.0"), "{stderr}");
    for (file, before) in files.iter().zip(before) {
        assert_eq!(project.read(file), before, "{file}");
    }
}

/// The hash of a patched package goes wherever its peers are spelled out, in the
/// suffix of what has it as a peer too, and the entry has the shape that the
/// project's pnpm writes.
#[test]
fn a_patched_peer_is_recorded_as_the_projects_pnpm_records_it() {
    let registry = Registry::start(&[
        Package {
            spec: "core@1.0.0",
            ..Default::default()
        },
        Package {
            spec: "dom@1.0.0",
            peers: &["core@1.0.0"],
            ..Default::default()
        },
        Package {
            spec: "form@1.0.0",
            peers: &["dom@1.0.0"],
            ..Default::default()
        },
        Package {
            spec: "page@1.0.0",
            peers: &["screen@1.0.0"],
            ..Default::default()
        },
    ]);
    for manager in ["pnpm@10.34.10", "pnpm@11.29.1", "pnpm@12.30.1"] {
        let project = registry.project();
        let root = json!({ "name": "root", "private": true, "packageManager": manager,
            "dependencies": { "core": "1.0.0", "dom": "1.0.0", "form": "1.0.0",
                "page": "1.0.0", "screen": "npm:dom@1.0.0" } });
        project.write("package.json", &root.to_string());
        project.write(
            "pnpm-workspace.yaml",
            "patchedDependencies:\n  dom@1.0.0: patches/dom.patch\n",
        );
        project.write(
            "patches/dom.patch",
            "--- /dev/null\n+++ b/patched.txt\n@@ -0,0 +1 @@\n+patched\n",
        );
        project.nub(&["install"]);

        let lockfile = project.read("pnpm-lock.yaml");
        let (_, rest) = lockfile.split_once("(patch_hash=").unwrap();
        let hash = rest.split(')').next().unwrap();
        let dom = format!("dom@1.0.0(patch_hash={hash})(core@1.0.0)");
        for package in ["form", "page"] {
            assert!(
                lockfile.contains(&format!("  {package}@1.0.0({dom}):")),
                "{manager}:\n{lockfile}"
            );
        }
        assert!(
            !lockfile.contains("dom@1.0.0(core"),
            "{manager}:\n{lockfile}"
        );
        let entry = match manager {
            "pnpm@10.34.10" => {
                format!("  dom@1.0.0:\n    hash: {hash}\n    path: patches/dom.patch")
            }
            _ => format!("  dom@1.0.0: {hash}\n"),
        };
        assert!(
            lockfile.contains(&format!("patchedDependencies:\n{entry}")),
            "{manager}:\n{lockfile}"
        );
        project.nub(&["install", "--frozen-lockfile"]);

        // pnpm replaces a suffix over the limit by its hash, with the patch hash in
        // both. `dom@1.0.0(core@1.0.0)` alone would fit.
        let yaml = project.read("pnpm-workspace.yaml") + "peersSuffixMaxLength: 90\n";
        for shared in [true, false] {
            let yaml = format!("{yaml}sharedWorkspaceLockfile: {shared}\n");
            project.write("pnpm-workspace.yaml", &yaml);
            std::fs::remove_file(project.dir.join("pnpm-lock.yaml")).unwrap();
            project.nub_outside_ci(&["install"]);
            let lockfile = project.read("pnpm-lock.yaml");
            for package in ["form", "page"] {
                assert!(
                    lockfile.contains(&format!(
                        "  {package}@1.0.0(e1d8f2ed7a511e76519265aca4625dfa):"
                    )),
                    "{manager}, one lockfile for all: {shared}\n{lockfile}"
                );
            }
            project.nub(&["install", "--frozen-lockfile"]);
        }
    }
}

/// A package can be installed under the name of another one, which a patch of either
/// leaves alone.
#[test]
fn a_patch_stays_with_its_package_when_another_has_its_name() {
    let registry = Registry::start(&[
        Package {
            spec: "even@1.0.0",
            ..Default::default()
        },
        Package {
            spec: "odd@1.0.0",
            ..Default::default()
        },
        Package {
            spec: "takes@1.0.0",
            peers: &["another@1.0.0"],
            ..Default::default()
        },
    ]);
    for patched in ["even", "odd"] {
        let project = registry.project();
        let root = json!({ "name": "root", "private": true, "packageManager": "pnpm@11.29.1",
            "dependencies": { "odd": "npm:even@1.0.0", "another": "npm:odd@1.0.0",
                "takes": "1.0.0" } });
        project.write("package.json", &root.to_string());
        let yaml = format!("patchedDependencies:\n  {patched}@1.0.0: some.patch\n");
        project.write("pnpm-workspace.yaml", &yaml);
        let patch = "--- /dev/null\n+++ b/patched.txt\n@@ -0,0 +1 @@\n+patched\n";
        project.write("some.patch", patch);
        project.nub(&["install"]);

        let lockfile = project.read("pnpm-lock.yaml");
        let (_, rest) = lockfile.split_once("(patch_hash=").unwrap();
        let hash = format!("(patch_hash={})", rest.split(')').next().unwrap());
        let key = |name| match name == patched {
            true => format!("{name}@1.0.0{hash}"),
            false => format!("{name}@1.0.0"),
        };
        let (even, odd) = (key("even"), key("odd"));
        for package in [&even, &odd, &format!("takes@1.0.0({odd})")] {
            assert!(
                lockfile.contains(&format!("\n  {package}:")),
                "{package} with {patched} patched:\n{lockfile}"
            );
        }
        project.nub(&["install", "--frozen-lockfile"]);
    }
}

#[test]
fn an_update_leaves_what_the_project_ignores_by_pattern() {
    let registry = two_releases_of_each();
    let (project, _) =
        registry.locked_behind("pnpm-lock.yaml", "pnpm@10.34.9", &["direct", "left"]);
    let mut manifest: Value = serde_json::from_str(&project.read("package.json")).unwrap();
    manifest["pnpm"] = json!({ "updateConfig": { "ignoreDependencies": ["de*"] } });
    project.write("package.json", &manifest.to_string());
    project.nub(&["update"]);
    assert_eq!(project.load("direct"), "1.1.0,1.0.0");
}

/// The registry stays with the dependency, like its section: another version comes
/// from the same place unless the command names another.
#[test]
fn add_moves_a_dependency_within_the_registry_it_names() {
    let package = |spec, source| Package {
        spec,
        source,
        ..Default::default()
    };
    let public = Registry::start(&[
        package("tool@1.0.0", "module.exports = 'public 1.0.0';"),
        package("tool@3.0.0", "module.exports = 'public 3.0.0';"),
        package("renamed@3.0.0", "module.exports = 'public 3.0.0';"),
    ]);
    let own = Registry::start(&[
        package("tool@1.0.0", "module.exports = 'own 1.0.0';"),
        package("tool@2.0.0", "module.exports = 'own 2.0.0';"),
    ]);
    let (tool, renamed) = ("tool", "renamed");
    for (key, has, args, section, saved, gets) in [
        (
            tool,
            "work:^1.0.0",
            &["tool"][..],
            "devD",
            "work:^1.0.0",
            "own 1.0.0",
        ),
        (
            tool,
            "work:^1.0.0",
            &["-P", "tool"],
            "d",
            "work:^1.0.0",
            "own 1.0.0",
        ),
        (
            tool,
            "work:^1.0.0",
            &["tool@latest"],
            "devD",
            "work:^2.0.0",
            "own 2.0.0",
        ),
        (
            tool,
            "work:~1.0.0",
            &["tool@latest"],
            "devD",
            "work:~2.0.0",
            "own 2.0.0",
        ),
        (
            tool,
            "work:^1.0.0",
            &["tool@2"],
            "devD",
            "work:^2.0.0",
            "own 2.0.0",
        ),
        (
            tool,
            "work:^1.0.0",
            &["tool@npm:tool"],
            "devD",
            "^3.0.0",
            "public 3.0.0",
        ),
        (
            tool,
            "catalog:",
            &["tool@latest"],
            "devD",
            "work:^2.0.0",
            "own 2.0.0",
        ),
        (
            renamed,
            "work:tool@^1.0.0",
            &["renamed@latest"],
            "devD",
            "work:tool@^2.0.0",
            "own 2.0.0",
        ),
    ] {
        let case = format!("add {args:?} on {has}");
        let project = public.project();
        let manifest = json!({ "name": "app", "packageManager": "pnpm@11.29.1",
            "devDependencies": { key: has } });
        project.write("package.json", &manifest.to_string());
        let yaml = format!(
            "namedRegistries:\n  work: {}\ncatalog:\n  tool: work:^1.0.0\n",
            own.url
        );
        project.write("pnpm-workspace.yaml", &yaml);
        project.nub(&[&["add"], args].concat());
        let manifest = std::fs::read_to_string(project.dir.join("package.json")).unwrap();
        let manifest: Value = serde_json::from_str(&manifest).unwrap();
        assert_eq!(
            manifest[format!("{section}ependencies")][key],
            saved,
            "{case}"
        );
        assert_eq!(project.load(key), gets, "{case}");
    }
}

/// The settings of a project that installs nothing published in the last day.
const ONE_DAY: &str = "minimumReleaseAge: 1440\n";

impl Registry {
    /// A project with this `packageManager`, these lines in its workspace file
    /// and `^1.0.0` of each of `names`, and a lockfile with the newest version
    /// of each, which nothing has checked.
    fn locked_unchecked(&self, manager: &str, yaml: &str, names: &[&str]) -> Project {
        let project = self.project();
        project.depend(manager, names);
        project.nub(&["install", "--lockfile-only", "--minimum-release-age=0"]);
        if !yaml.is_empty() {
            project.write("pnpm-workspace.yaml", yaml);
        }
        project
    }

    /// What it was asked for since the last call, without the advisories and the
    /// request to `/` that opens a connection ahead of the first package.
    fn asked(&self) -> Vec<String> {
        let mut asked = std::mem::take(&mut *self.asked.lock().unwrap());
        asked.retain(|path| path != "/" && !path.starts_with("/-/"));
        asked.sort();
        asked.dedup();
        asked
    }
}

/// pnpm 11 and 12 check the versions a lockfile holds against the project's
/// `minimumReleaseAge`, and pnpm 10 doesn't. Theirs applies without the setting
/// too, as a day; Nub leaves a lockfile alone until somebody sets a limit.
#[test]
fn a_limit_applies_to_the_versions_a_pnpm_11_lockfile_holds() {
    let registry = Registry::start(&[
        Package {
            spec: "fresh@1.0.0",
            published: JUST_NOW,
            ..Default::default()
        },
        Package {
            spec: "old@1.0.0",
            ..Default::default()
        },
    ]);
    let and = |more: &str| format!("{ONE_DAY}{more}\n");
    let (pnpm_10, pnpm_11) = ("pnpm@10.34.4", "pnpm@11.29.1");
    for (manager, yaml, flags, installs) in [
        (pnpm_11, ONE_DAY.to_string(), &[][..], false),
        ("pnpm@12.30.1", ONE_DAY.to_string(), &[], false),
        (pnpm_10, ONE_DAY.to_string(), &[], true),
        (pnpm_11, String::new(), &[], true),
        (pnpm_11, String::new(), &["--minimum-release-age=1d"], false),
        (pnpm_11, "minimumReleaseAge: 0\n".to_string(), &[], true),
        (pnpm_11, and("minimumReleaseAgeStrict: false"), &[], false),
        (pnpm_11, and("minimumReleaseAgeExclude: [fresh]"), &[], true),
        (pnpm_11, and("trustLockfile: true"), &[], true),
        (pnpm_11, ONE_DAY.to_string(), &["--trust-lockfile"], true),
        (
            pnpm_11,
            and("trustLockfile: true"),
            &["--no-trust-lockfile"],
            false,
        ),
    ] {
        for mode in ["--frozen-lockfile", "--no-frozen-lockfile"] {
            let case = format!("{manager}, {yaml:?}, {flags:?}, {mode}");
            let project = registry.locked_unchecked(manager, &yaml, &["fresh", "old"]);
            let lockfile = project.read("pnpm-lock.yaml");
            let out = project.run(&[&["install", mode], flags].concat());
            let stderr = String::from_utf8_lossy(&out.stderr);
            assert_eq!(out.status.success(), installs, "{case}:\n{stderr}");
            let linked = project.dir.join("node_modules/fresh").exists();
            assert_eq!(linked, installs, "{case}: whether it is linked");
            assert_eq!(project.read("pnpm-lock.yaml"), lockfile, "{case}");
            if !installs {
                assert!(
                    stderr.contains(&format!("fresh@1.0.0, published {JUST_NOW}"))
                        && !stderr.contains("old@1.0.0"),
                    "{case}:\n{stderr}"
                );
            }
        }
    }
}

/// Some registries keep no publish times. What they have passes, unless the project
/// says that it mustn't.
#[test]
fn a_registry_without_publish_times_passes_unless_the_project_minds() {
    let registry = Registry::start(&[Package {
        spec: "a@1.0.0",
        published: UNDATED,
        ..Default::default()
    }]);
    let frozen = ["install", "--frozen-lockfile"];
    for (more, installs) in [("", true), ("true", true), ("false", false)] {
        let yaml = match more {
            "" => ONE_DAY.to_string(),
            _ => format!("{ONE_DAY}minimumReleaseAgeIgnoreMissingTime: {more}\n"),
        };
        let project = registry.locked_unchecked("pnpm@11.29.1", &yaml, &["a"]);
        let out = project.run(&frozen);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.success(), installs, "{yaml:?}:\n{stderr}");
        assert!(stderr.contains("a@1.0.0"), "{yaml:?}:\n{stderr}");
        if installs {
            // The tree is up to date, but not checked by this rule.
            let mut again = project.command(&["install"]);
            let minds = "npm_config_minimum_release_age_ignore_missing_time";
            let out = again.env("CI", "true").env(minds, "false").output();
            let out = out.expect("spawn nub");
            assert!(!out.status.success(), "{yaml:?}, then the environment");
        }
    }
}

/// What a limit makes of versions without a publish time. `none` has no times at all,
/// `some` lacks that of its newest version and `late` that of its oldest, while its newest
/// is too young. Measured with three majors of pnpm, npm 11.20 and 12.2, and Bun 1.4.
#[test]
fn an_undated_version_is_picked_where_the_projects_package_manager_picks_it() {
    let release = |spec, published| Package {
        spec,
        published,
        ..Default::default()
    };
    let registry = Registry::start(&[
        release("none@1.0.0", UNDATED),
        release("none@1.1.0", UNDATED),
        release("some@1.0.0", ""),
        release("some@1.1.0", UNDATED),
        release("late@1.0.0", UNDATED),
        release("late@1.1.0", ""),
        release("late@1.2.0", JUST_NOW),
    ]);
    // Of `none`, `some` and `late`; an empty one is refused.
    let refused = [""; 3];
    let by_version = ["", "1.0.0", "1.1.0"];
    let as_in_npm = ["1.1.0", "1.1.0", "1.1.0"];
    let by_package = ["1.1.0", "1.1.0", "1.2.0"];
    // Not even where a young version would do as the last resort.
    let minded = &format!(
        "{ONE_DAY}minimumReleaseAgeIgnoreMissingTime: false\nminimumReleaseAgeStrict: false\n"
    );
    let nub = concat!("nub@", env!("CARGO_PKG_VERSION"));
    let bunfig = "[install]\nminimumReleaseAge = 86400\n";
    for (manager, file, settings, picks) in [
        ("pnpm@10.34.4", "pnpm-workspace.yaml", ONE_DAY, by_version),
        ("pnpm@11.29.1", "pnpm-workspace.yaml", ONE_DAY, by_package),
        ("pnpm@12.30.1", "pnpm-workspace.yaml", ONE_DAY, by_package),
        // Their own limit of a day.
        ("pnpm@11.29.1", "", "", by_package),
        ("pnpm@11.29.1", "pnpm-workspace.yaml", minded, refused),
        ("npm@11.20.0", ".npmrc", "min-release-age=1\n", as_in_npm),
        ("npm@11.20.0", ".npmrc", SUMMER_2020, as_in_npm),
        ("bun@1.4.4", "bunfig.toml", bunfig, as_in_npm),
        // Nub's own limit.
        ("npm@11.20.0", "", "", by_version),
        ("bun@1.4.4", "", "", by_version),
        (nub, ".npmrc", "minimumReleaseAge=1440\n", by_version),
    ] {
        for (name, version) in ["none", "some", "late"].into_iter().zip(picks) {
            let row = format!("{manager}, {settings:?}, {name}");
            let project = registry.project();
            project.depend(manager, &[name]);
            if !file.is_empty() {
                let has = std::fs::read_to_string(project.dir.join(file)).unwrap_or_default();
                project.write(file, &(has + settings));
            }
            let out = project.run(&["install"]);
            let stderr = String::from_utf8_lossy(&out.stderr);
            if version.is_empty() {
                let code = "ERR_NUB_RELEASE_AGE_MISSING_TIME";
                assert!(stderr.contains(code), "{row}:\n{stderr}");
                continue;
            }
            assert!(out.status.success(), "{row}:\n{stderr}");
            assert_eq!(project.installed(name), version, "{row}");
            let unchecked = format!("minimumReleaseAge wasn't checked for {name}@{version}");
            let is_unknown = picks != by_version && (name, version) != ("late", "1.1.0");
            assert_eq!(
                one_line(&stderr).contains(&unchecked),
                is_unknown,
                "{row}:\n{stderr}"
            );
            // Which checks the version that it has just picked.
            project.nub(&["install", "--frozen-lockfile"]);
        }
    }
}

/// `pnpm import` picks under the project's limits, and gives up where one leaves nothing.
/// Measured with pnpm 10.34, 11.29 and 12.30.
#[test]
fn an_import_replaces_the_versions_that_the_projects_limits_refuse() {
    let release = |spec, published| Package {
        spec,
        published,
        ..Default::default()
    };
    let both: &[&str] = &["publisher", "provenance"];
    let [trusted, dropped] = two_releases(["drop@1.0.0", "drop@1.1.0"], [both, &[]]);
    // A downgrade only to pnpm 11 and 12.
    let [approved, attested] =
        two_releases(["staged@1.0.0", "staged@1.1.0"], [&["approver"], both]);
    let wants = Package {
        spec: "wants@1.0.0",
        dependencies: &["tool@^1.0.0"],
        ..Default::default()
    };
    let registry = Registry::start(&[
        release("still@1.0.0", ""),
        release("still@1.1.0", ""),
        release("tool@1.0.0", ""),
        release("tool@1.1.0", ""),
        release("tool@1.2.0", JUST_NOW),
        release("young@1.0.0", JUST_NOW),
        release("young@1.1.0", JUST_NOW),
        wants,
        trusted,
        dropped,
        approved,
        attested,
    ]);
    // What the project asks for, beside `still`, and what the lockfile has for it.
    let asks: [(&[&str], &[&str]); 5] = [
        (
            &["tool@^1.0.0", "wants@1.0.0"],
            &["tool@1.2.0", "wants@1.0.0"],
        ),
        (&["young@^1.0.0"], &["young@1.1.0"]),
        (&["tool@1.2.0"], &["tool@1.2.0"]),
        (&["drop@^1.0.0"], &["drop@1.1.0"]),
        (&["staged@^1.0.0"], &["staged@1.1.0"]),
    ];
    // An empty one is refused.
    let kept = ["1.2.0", "1.1.0", "1.2.0", "1.1.0", "1.1.0"];
    let limited = ["1.1.0", "", "", "1.1.0", "1.1.0"];
    let where_possible = ["1.1.0", "1.1.0", "1.2.0", "1.1.0", "1.1.0"];
    let day = |more: &str| format!("{ONE_DAY}{more}\n");
    let pnpm = "pnpm-workspace.yaml";
    let nub = concat!("nub@", env!("CARGO_PKG_VERSION"));
    for (manager, file, settings, picks) in [
        ("pnpm@10.34.4", pnpm, String::new(), kept),
        ("pnpm@10.34.4", pnpm, day(""), limited),
        (
            "pnpm@10.34.4",
            pnpm,
            NO_DOWNGRADE.into(),
            ["1.2.0", "1.1.0", "1.2.0", "", "1.1.0"],
        ),
        // The limit of a day that pnpm 11 has by itself.
        ("pnpm@11.29.1", pnpm, String::new(), where_possible),
        (
            "pnpm@11.29.1",
            pnpm,
            "minimumReleaseAgeStrict: true\n".into(),
            limited,
        ),
        ("pnpm@11.29.1", pnpm, "minimumReleaseAge: 0\n".into(), kept),
        ("pnpm@11.29.1", pnpm, day(""), limited),
        ("pnpm@11.29.1", pnpm, day("trustLockfile: true"), limited),
        (
            "pnpm@11.29.1",
            pnpm,
            day("minimumReleaseAgeStrict: false"),
            where_possible,
        ),
        (
            "pnpm@11.29.1",
            pnpm,
            day("minimumReleaseAgeExclude: [tool@1.2.0]"),
            ["1.2.0", "", "1.2.0", "1.1.0", "1.1.0"],
        ),
        (
            "pnpm@11.29.1",
            pnpm,
            NO_DOWNGRADE.into(),
            ["1.1.0", "1.1.0", "1.2.0", "1.0.0", "1.0.0"],
        ),
        ("pnpm@12.30.1", pnpm, String::new(), where_possible),
        ("pnpm@12.30.1", pnpm, day(""), limited),
        ("", pnpm, day(""), limited),
        // What another package manager's limit is says nothing to pnpm.
        ("npm@11.20.0", ".npmrc", "min-release-age=1\n".into(), kept),
        (nub, ".npmrc", "minimumReleaseAge=1440\n".into(), kept),
    ] {
        for ((asked, locked), version) in asks.into_iter().zip(picks) {
            let row = format!("{manager}, {settings:?}, {asked:?}");
            let project = registry.project();
            let asked: Vec<&str> = asked.iter().copied().chain(["still@^1.0.0"]).collect();
            let locked: Vec<&str> = locked.iter().copied().chain(["still@1.0.0"]).collect();
            let mut manifest = json!({ "name": "app", "version": "1.0.0" });
            manifest["dependencies"] = ranges(&asked).into();
            if !manager.is_empty() {
                manifest["packageManager"] = manager.into();
            }
            project.write("package.json", &manifest.to_string());
            let lockfile = registry.lockfile(LockfileKind::Npm, &asked, &locked);
            project.write("package-lock.json", &lockfile);
            let has = std::fs::read_to_string(project.dir.join(file)).unwrap_or_default();
            project.write(file, &(has + &settings));

            let out = project.run(&["import"]);
            let said = [out.stdout, out.stderr].concat();
            let said = one_line(&String::from_utf8_lossy(&said));
            let (name, before) = split(locked[0]);
            if version.is_empty() {
                let code = match name {
                    "drop" => "ERR_NUB_TRUST_DOWNGRADE",
                    _ => "ERR_NUB_NO_MATURE_MATCHING_VERSION",
                };
                assert!(said.contains(code), "{row}:\n{said}");
                assert!(!project.dir.join("pnpm-lock.yaml").exists(), "{row}");
                continue;
            }
            assert!(out.status.success(), "{row}:\n{said}");
            let lockfile = project.read("pnpm-lock.yaml");
            for spec in [&format!("{name}@{version}"), "still@1.0.0"] {
                assert!(
                    lockfile.contains(&format!("\n  {spec}:")),
                    "{row}:\n{lockfile}"
                );
            }
            let moves = version != before;
            let gone = format!("\n  {name}@{before}:");
            assert_eq!(moves, !lockfile.contains(&gone), "{row}:\n{lockfile}");
            let replaced = format!("minimumReleaseAge or trustPolicy: {name}@{before}");
            assert_eq!(moves, said.contains(&replaced), "{row}:\n{said}");
            // Its own check of the lockfile agrees.
            if manager.starts_with("pnpm") {
                project.nub(&["install", "--frozen-lockfile"]);
                assert_eq!(project.installed(name), version, "{row}");
            }
        }
    }
}

/// npm links the projects of a workspace by plain ranges, which pnpm asks a registry for.
/// They stay linked where a version makes way for another.
#[test]
fn an_import_replaces_a_refused_version_in_each_projects_lockfile() {
    let release = |spec, published| Package {
        spec,
        published,
        ..Default::default()
    };
    let registry = Registry::start(&[
        release("tool@1.0.0", ""),
        release("tool@1.1.0", JUST_NOW),
        release("still@1.0.0", ""),
        release("still@1.1.0", ""),
    ]);
    for shared in [true, false] {
        let a = json!({ "dependencies": { "b": "1.0.0", "tool": "^1.0.0" } });
        let b = json!({ "dependencies": { "still": "^1.0.0" } });
        let members = [("a", a.clone()), ("b", b.clone())];
        let project = registry.workspace("pnpm@11.29.1", &json!({}), &members);
        let yaml = project.read("pnpm-workspace.yaml");
        let shares = format!("sharedWorkspaceLockfile: {shared}\n");
        project.write("pnpm-workspace.yaml", &(yaml + ONE_DAY + &shares));
        let of = |spec: &str| {
            let (name, version) = split(spec);
            json!({ "version": version, "integrity": registry.integrity[spec],
                "resolved": format!("{}{name}/-/{name}-{version}.tgz", registry.url) })
        };
        let member = |name: &str, fields: &Value| {
            let mut entry = json!({ "name": name, "version": "1.0.0" });
            entry["dependencies"] = fields["dependencies"].clone();
            entry
        };
        let root: Value = serde_json::from_str(&project.read("package.json")).unwrap();
        let packages = json!({
            "": root,
            "node_modules/a": { "resolved": "packages/a", "link": true },
            "node_modules/b": { "resolved": "packages/b", "link": true },
            "node_modules/still": of("still@1.0.0"),
            "node_modules/tool": of("tool@1.1.0"),
            "packages/a": member("a", &a),
            "packages/b": member("b", &b),
        });
        let lockfile = json!({ "name": "app", "version": "1.0.0", "lockfileVersion": 3,
            "requires": true, "packages": packages });
        project.write("package-lock.json", &lockfile.to_string());

        project.nub(&["import"]);
        let read = |dir: &str| project.read(&format!("{dir}pnpm-lock.yaml"));
        let [a, b] = match shared {
            true => [read(""), read("")],
            false => [read("packages/a/"), read("packages/b/")],
        };
        assert!(a.contains("version: link:../b"), "shared: {shared}\n{a}");
        assert!(
            a.contains("\n  tool@1.0.0:") && !a.contains("tool@1.1.0"),
            "{a}"
        );
        assert!(
            b.contains("\n  still@1.0.0:") && !b.contains("still@1.1.0"),
            "{b}"
        );
        project.nub(&["install", "--frozen-lockfile"]);
        assert_eq!(project.member("a").installed("tool"), "1.0.0", "{shared}");
    }
}

/// A package from a named registry is looked up there, and no other registry
/// hears of it, even where the lockfile still has that one's package.
#[test]
fn a_limit_is_checked_with_the_registry_a_dependency_names() {
    let tool = |published, source| Package {
        spec: "tool@1.0.0",
        published,
        source,
        ..Default::default()
    };
    let public = Registry::start(&[tool("", "module.exports = 'public';")]);
    let old = Registry::start(&[tool("", "module.exports = 'own';")]);
    let fresh = Registry::start(&[tool(JUST_NOW, "")]);
    let project = public.locked_unchecked("pnpm@11.29.1", "", &["tool"]);
    let named = |own: &Registry| format!("{ONE_DAY}namedRegistries:\n  work: {}\n", own.url);
    for file in ["package.json", "pnpm-lock.yaml"] {
        let text = project.read(file).replace("^1.0.0", "work:^1.0.0");
        project.write(file, &text);
    }
    public.asked();

    project.write("pnpm-workspace.yaml", &named(&old));
    project.nub(&["install", "--no-frozen-lockfile"]);
    assert_eq!(project.load("tool"), "own");

    project.write("pnpm-workspace.yaml", &named(&fresh));
    std::fs::remove_file(project.dir.join("pnpm-lock.yaml")).unwrap();
    project.nub(&["install", "--lockfile-only", "--minimum-release-age=0"]);
    let refused = project.nub_fails(&["install", "--frozen-lockfile"]);
    let young = format!("tool@1.0.0, published {JUST_NOW}");
    assert!(refused.contains(&young), "{refused}");
    assert_eq!(public.asked(), Vec::<String>::new());
}

/// pnpm checks the whole lockfile, whatever part of it an install links.
#[test]
fn a_limit_applies_to_versions_that_an_install_leaves_out() {
    let registry = Registry::start(&[
        Package {
            spec: "fresh@1.0.0",
            published: JUST_NOW,
            ..Default::default()
        },
        Package {
            spec: "foreign@1.0.0",
            published: JUST_NOW,
            os: &["aix"],
            ..Default::default()
        },
    ]);
    for (section, name) in [
        ("devDependencies", "fresh"),
        ("optionalDependencies", "foreign"),
    ] {
        let project = registry.project();
        let mut manifest = json!({ "name": "app", "packageManager": "pnpm@11.29.1" });
        manifest[section] = json!({ name: "1.0.0" });
        project.write("package.json", &manifest.to_string());
        project.nub(&["install", "--lockfile-only", "--minimum-release-age=0"]);
        project.write("pnpm-workspace.yaml", ONE_DAY);
        let stderr = project.nub_fails(&["install", "--frozen-lockfile", "--prod"]);
        assert!(stderr.contains(&format!("{name}@1.0.0")), "{stderr}");
    }
}

/// A git package runs its `prepare` while it is fetched, before anything is
/// linked. That waits for the check like the other packages' builds.
#[test]
fn nothing_is_linked_and_no_script_runs_before_the_lockfile_has_passed() {
    let registry = Registry::start(&[
        Package {
            spec: "fresh@1.0.0",
            published: JUST_NOW,
            ..Default::default()
        },
        Package {
            spec: "built@1.0.0",
            postinstall: "require('fs').appendFileSync(process.env.RAN_LOG, 'postinstall ')",
            ..Default::default()
        },
    ]);
    let repo = registry.root.join("prepared");
    let prepare = "node -e \"require('fs').appendFileSync(process.env.RAN_LOG, 'prepare ')\"";
    let manifest = json!({ "name": "prepared", "version": "1.0.0",
        "scripts": { "prepare": prepare } });
    std::fs::create_dir_all(&repo).unwrap();
    std::fs::write(repo.join("package.json"), manifest.to_string()).unwrap();
    let identity = ["-c", "user.name=t", "-c", "user.email=t@example.com"];
    for args in [
        &["init", "-q", "--template="][..],
        &["add", "-A"],
        &["-c", "commit.gpgsign=false", "commit", "-qm", "init"],
    ] {
        let status = scratch::command("git")
            .args(identity)
            .args(args)
            .current_dir(&repo)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", registry.root.join("gitconfig"))
            .status()
            .unwrap();
        assert!(status.success(), "git {args:?}");
    }
    let repo = repo.to_string_lossy().replace('\\', "/");
    let project = registry.project();
    let deps = json!({
        "built": "1.0.0", "fresh": "1.0.0",
        "prepared": format!("git+file:///{}", repo.trim_start_matches('/')),
    });
    let manifest = json!({ "name": "app", "packageManager": "pnpm@11.29.1", "dependencies": deps });
    project.write("package.json", &manifest.to_string());

    let log = project.dir.join("ran.log");
    let install = |args: &[&str]| {
        for dir in [project.dir.join("node_modules"), project.home.clone()] {
            let _ = std::fs::remove_dir_all(dir);
        }
        std::fs::write(&log, "").unwrap();
        let mut command = project.command(args);
        command.env("CI", "true").env("RAN_LOG", &log);
        let out = command.env("GIT_CONFIG_NOSYSTEM", "1").output().unwrap();
        let ran = std::fs::read_to_string(&log).unwrap();
        let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
        (out.status.success(), ran, stderr)
    };
    let both = "prepare postinstall ";
    let builds = "dangerouslyAllowAllBuilds: true\n";
    project.write("pnpm-workspace.yaml", builds);
    let (_, ran, stderr) = install(&["install", "--minimum-release-age=0"]);
    assert_eq!(ran, both, "{stderr}");

    project.write("pnpm-workspace.yaml", &format!("{builds}{ONE_DAY}"));
    for args in [
        &["ci"][..],
        &["install", "--frozen-lockfile"],
        &["install", "--no-frozen-lockfile"],
    ] {
        let (_, ran, stderr) = install(args);
        assert!(stderr.contains("fresh@1.0.0, published"), "{stderr}");
        assert_eq!(ran, "", "{args:?} ran a script:\n{stderr}");
        for linked in ["fresh", "built", "prepared", ".store/built@1.0.0"] {
            let linked = project.dir.join("node_modules").join(linked);
            assert!(!linked.exists(), "{args:?} left {}", linked.display());
        }
        let (installed, ran, stderr) = install(&[args, &["--trust-lockfile"]].concat());
        assert!(installed, "{args:?}:\n{stderr}");
        assert_eq!(ran, both, "{args:?} --trust-lockfile:\n{stderr}");
    }
}

/// A command that leaves a young version in the lockfile is refused before it
/// has changed anything, and one that takes it out goes through.
#[test]
fn a_command_that_keeps_a_younger_version_changes_nothing() {
    let package = |spec| Package {
        spec,
        ..Default::default()
    };
    let registry = Registry::start(&[
        package("fresh@1.0.0"),
        Package {
            published: JUST_NOW,
            ..package("fresh@1.1.0")
        },
        package("old@1.0.0"),
        package("other@1.0.0"),
    ]);
    let files = ["package.json", "pnpm-lock.yaml", "pnpm-workspace.yaml"];
    for args in [
        &["add", "other"][..],
        &["remove", "old"],
        &["update", "old"],
        &["install", "--lockfile-only"],
        &["fetch"],
    ] {
        let project = registry.locked_unchecked("pnpm@11.29.1", ONE_DAY, &["fresh", "old"]);
        let before = files.map(|file| project.read(file));
        let stderr = project.nub_fails(args);
        assert!(stderr.contains("fresh@1.1.0, published"), "{stderr}");
        assert_eq!(files.map(|file| project.read(file)), before, "{args:?}");
        assert!(!project.dir.join("node_modules/old").exists(), "{args:?}");
        project.nub(&[args, &["--trust-lockfile"]].concat());
    }
    for args in [&["update", "fresh"][..], &["update"], &["remove", "fresh"]] {
        let project = registry.locked_unchecked("pnpm@11.29.1", ONE_DAY, &["fresh", "old"]);
        project.nub(args);
        let lockfile = project.read("pnpm-lock.yaml");
        assert!(!lockfile.contains("fresh@1.1.0"), "{args:?}:\n{lockfile}");
        project.nub(&["ci"]);
    }

    // The same with the lockfile in another directory.
    let project = registry.project();
    let app = Project {
        dir: project.dir.join("app"),
        home: project.home.clone(),
    };
    app.write(".npmrc", &project.read(".npmrc"));
    app.depend("pnpm@11.29.1", &["fresh", "old"]);
    app.write("pnpm-workspace.yaml", "lockfileDir: ..\n");
    app.nub(&["install", "--lockfile-only", "--minimum-release-age=0"]);
    app.write(
        "pnpm-workspace.yaml",
        &format!("{ONE_DAY}lockfileDir: ..\n"),
    );
    let files = ["package.json", "../pnpm-lock.yaml"];
    let before = files.map(|file| app.read(file));
    let stderr = app.nub_fails(&["remove", "old"]);
    assert!(stderr.contains("fresh@1.1.0, published"), "{stderr}");
    assert_eq!(files.map(|file| app.read(file)), before);

    // `remove -r` installs after each project, when the later ones still have it.
    let depends = json!({ "dependencies": { "fresh": "^1.0.0", "old": "^1.0.0" } });
    let members = [("a", depends.clone()), ("b", depends)];
    let project = registry.workspace("pnpm@11.29.1", &json!({}), &members);
    project.nub(&["install", "--lockfile-only", "--minimum-release-age=0"]);
    let yaml = format!("{}{ONE_DAY}", project.read("pnpm-workspace.yaml"));
    project.write("pnpm-workspace.yaml", &yaml);
    let manifests = ["packages/a/package.json", "packages/b/package.json"];
    let before = manifests.map(|file| project.read(file));
    project.nub_fails(&["remove", "-r", "old"]);
    assert_eq!(manifests.map(|file| project.read(file)), before);
    project.nub(&["remove", "-r", "fresh"]);
    assert!(!project.read("pnpm-lock.yaml").contains("fresh"));
}

/// An install of an unchanged tree still checks a lockfile that the last one trusted,
/// and once it has passed doesn't look again.
#[test]
fn a_tree_installed_on_trust_is_checked_by_the_next_install() {
    let registry = Registry::start(&[
        Package {
            spec: "fresh@1.0.0",
            published: JUST_NOW,
            ..Default::default()
        },
        Package {
            spec: "old@1.0.0",
            ..Default::default()
        },
    ]);
    let manager = "pnpm@11.29.1";
    let trust = ["install", "--trust-lockfile"];
    let project = registry.locked_unchecked(manager, ONE_DAY, &["fresh", "old"]);
    let up_to_date = |project: &Project, args: &[&str]| {
        let out = project.run(args);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "{args:?}:\n{stderr}");
        // It counts the packages once it has looked at them.
        stderr.contains("Already up to date") && !stderr.contains("up to date (")
    };
    assert!(!up_to_date(&project, &trust));
    assert!(up_to_date(&project, &trust));
    for args in [&["install"][..], &["install", "--no-trust-lockfile"]] {
        for _ in 0..2 {
            let out = project.command(args).env("CI", "false").output().unwrap();
            let stderr = String::from_utf8_lossy(&out.stderr);
            assert!(stderr.contains("fresh@1.0.0, published"), "{stderr}");
            assert!(!out.status.success(), "{args:?}");
        }
    }
    project.write(
        "pnpm-workspace.yaml",
        &format!("{ONE_DAY}trustLockfile: true\n"),
    );
    project.nub_outside_ci(&["install"]);

    let project = registry.locked_unchecked(manager, ONE_DAY, &["old"]);
    project.nub(&trust);
    assert!(!up_to_date(&project, &["install"]));
    registry.asked();
    assert!(up_to_date(&project, &["install"]));
    assert_eq!(registry.asked(), [""; 0]);
}

/// Without a limit, a changed one makes an install pick its versions again.
/// Where the versions in the lockfile are checked, they stay.
#[test]
fn a_new_limit_leaves_the_versions_that_pass_it() {
    let registry = two_releases_of_each();
    let (project, lockfile) =
        registry.locked_behind("pnpm-lock.yaml", "pnpm@11.29.1", &["direct", "left"]);
    project.nub_shared_store(&["install"]);
    project.write("pnpm-workspace.yaml", "minimumReleaseAge: 2880\n");
    project.nub_shared_store(&["install"]);
    assert_eq!(project.read("pnpm-lock.yaml"), lockfile);
    assert_eq!(project.load("direct"), "1.0.0,1.0.0");
}

/// `minimumReleaseAgeStrict: false` lets a young version in where a range has no
/// other, and excludes it, so that the next install takes it from the lockfile.
#[test]
fn a_version_that_loose_mode_picks_passes_the_next_install() {
    let registry = Registry::start(&[
        Package {
            spec: "fresh@1.0.0",
            published: JUST_NOW,
            ..Default::default()
        },
        Package {
            spec: "old@1.0.0",
            ..Default::default()
        },
    ]);
    let loose = format!("{ONE_DAY}minimumReleaseAgeStrict: false\n");
    let project = registry.locked_unchecked("pnpm@11.29.1", &loose, &["old"]);
    project.nub(&["add", "fresh"]);
    assert!(project.read("pnpm-workspace.yaml").contains("fresh@1.0.0"));
    project.nub(&["ci"]);

    // So does one that the lockfile already held, once it is picked again.
    project.write("pnpm-workspace.yaml", &loose);
    project.nub(&["update", "fresh"]);
    assert!(project.read("pnpm-workspace.yaml").contains("fresh@1.0.0"));
    project.nub(&["ci"]);
}

/// A publish time never changes, so it is asked for once, and a lockfile that
/// has changed costs only what is new in it.
#[test]
fn a_machine_asks_once_when_a_version_was_published() {
    let package = |spec| Package {
        spec,
        ..Default::default()
    };
    let registry = Registry::start(&[package("a@1.0.0"), package("b@1.0.0"), package("c@1.0.0")]);
    let lock = |names| registry.locked_unchecked("pnpm@11.29.1", ONE_DAY, names);
    let (first, second, changed) = (lock(&["a", "b"]), lock(&["a", "b"]), lock(&["a", "b", "c"]));
    // What locking them has cached would answer for all three.
    std::fs::remove_dir_all(&first.home).unwrap();
    registry.asked();

    let frozen = ["install", "--frozen-lockfile"];
    first.nub(&frozen);
    assert_eq!(
        registry.asked(),
        ["/a", "/a/-/a-1.0.0.tgz", "/b", "/b/-/b-1.0.0.tgz"]
    );
    second.nub(&frozen);
    assert_eq!(registry.asked(), [""; 0], "a second checkout");
    changed.nub(&frozen);
    assert_eq!(registry.asked(), ["/c", "/c/-/c-1.0.0.tgz"]);
}

/// Without a way to learn a publish time the version doesn't pass, and the error
/// says which ones and how to go on.
#[test]
fn a_publish_time_that_cannot_be_learned_stops_the_install() {
    let registry = Registry::start(&[Package {
        spec: "a@1.0.0",
        ..Default::default()
    }]);
    let project = registry.locked_unchecked("pnpm@11.29.1", "", &["a"]);
    std::fs::remove_dir_all(&project.home).unwrap();
    // Leaves the tarball in the store and asks for no metadata.
    project.nub(&["install", "--frozen-lockfile"]);
    std::fs::remove_dir_all(project.dir.join("node_modules")).unwrap();
    let limit = format!("{ONE_DAY}fetchRetries: 0\n");
    project.write("pnpm-workspace.yaml", &limit);
    let unreachable = "registry=http://127.0.0.1:1/\n";
    for (npmrc, flags) in [("", &["--offline"][..]), (unreachable, &[])] {
        if !npmrc.is_empty() {
            project.write(".npmrc", npmrc);
        }
        let args = [&["install", "--frozen-lockfile"], flags].concat();
        let stderr = project.nub_fails(&args);
        assert!(
            stderr.contains("a@1.0.0") && stderr.contains("trustLockfile"),
            "{args:?}:\n{stderr}"
        );
        assert!(!project.dir.join("node_modules/a").exists(), "{args:?}");
    }
    project.nub(&["install", "--frozen-lockfile", "--trust-lockfile"]);
}

/// `dedupe` checks a changed lockfile before it writes one, and `--offline` holds for that
/// too: it goes by the packuments that are here, and stops at a version without one.
#[test]
fn an_offline_dedupe_asks_the_registry_nothing() {
    let package = |spec| Package {
        spec,
        published: UNDATED,
        ..Default::default()
    };
    let registry = Registry::start(&[
        Package {
            dependencies: &["leaf@1.1.0"],
            ..package("holder@1.0.0")
        },
        package("leaf@1.0.0"),
        package("leaf@1.1.0"),
    ]);
    let project = registry.project();
    let manifest = |leaf: &str| {
        let manifest = json!({
            "name": "app", "packageManager": "pnpm@11.29.1",
            "dependencies": { "holder": "^1.0.0", "leaf": leaf },
        });
        project.write("package.json", &manifest.to_string());
    };
    manifest("1.0.0");
    let limit = format!("{ONE_DAY}minimumReleaseAgeStrict: false\n");
    project.write("pnpm-workspace.yaml", &limit);
    project.nub(&["install"]);
    let lock = project.read("pnpm-lock.yaml");
    assert!(
        lock.contains("leaf@1.0.0") && lock.contains("leaf@1.1.0"),
        "{lock}"
    );
    manifest("^1.0.0");
    let widened = lock.replace("specifier: 1.0.0", "specifier: ^1.0.0");
    project.write("pnpm-lock.yaml", &widened);
    registry.asked();

    // A resolve takes `holder` from the lockfile, so only the check misses it.
    let cached = project.home.join("cache/nub/pm/packuments-full-v1");
    let origin = std::fs::read_dir(cached).unwrap().next().unwrap().unwrap();
    let holder = origin.path().join("holder.json");
    let packument = std::fs::read(&holder).unwrap();
    std::fs::remove_file(&holder).unwrap();
    let refused = project.nub_fails(&["dedupe", "--offline"]);
    let missing = "offline: packument for holder";
    assert!(refused.contains(missing), "{refused}");
    assert_eq!(project.read("pnpm-lock.yaml"), widened);

    std::fs::write(&holder, packument).unwrap();
    project.nub(&["dedupe", "--offline"]);
    let lock = project.read("pnpm-lock.yaml");
    assert!(!lock.contains("leaf@1.0.0"), "{lock}");
    assert_eq!(registry.asked(), [""; 0]);
}

/// Releases of `name` a year apart, long ago, with this evidence.
fn two_releases(
    [first, second]: [&'static str; 2],
    [before, after]: [&'static [&'static str]; 2],
) -> [Package; 2] {
    let release = |spec, published, evidence| Package {
        spec,
        published,
        evidence,
        ..Default::default()
    };
    [
        release(first, "2020-01-01T00:00:00.000Z", before),
        release(second, "2021-01-01T00:00:00.000Z", after),
    ]
}

const NO_DOWNGRADE: &str = "trustPolicy: no-downgrade\n";

/// Where a pnpm project sets `trustPolicy`, evidence counts as in that pnpm,
/// however old a release is. Unasked, Nub's own check leaves these alone.
#[test]
fn a_trust_policy_means_what_the_projects_pnpm_makes_of_it() {
    let both: &[&str] = &["publisher", "provenance"];
    let registry = Registry::start(
        &[
            two_releases(["signed@1.0.0", "signed@1.1.0"], [both, &[]]),
            two_releases(["half@1.0.0", "half@1.1.0"], [&["publisher"], &[]]),
            two_releases(["staged@1.0.0", "staged@1.1.0"], [&["approver"], both]),
        ]
        .concat(),
    );
    for (manager, yaml, signed, half, staged) in [
        ("pnpm@10.34.4", NO_DOWNGRADE, None, None, Some("1.1.0")),
        (
            "pnpm@11.29.1",
            NO_DOWNGRADE,
            Some("1.0.0"),
            Some("1.1.0"),
            Some("1.0.0"),
        ),
        (
            "pnpm@12.30.1",
            NO_DOWNGRADE,
            Some("1.0.0"),
            Some("1.1.0"),
            Some("1.0.0"),
        ),
        (
            "pnpm@11.29.1",
            "",
            Some("1.1.0"),
            Some("1.1.0"),
            Some("1.1.0"),
        ),
    ] {
        for (name, version) in [("signed", signed), ("half", half), ("staged", staged)] {
            let project = registry.project();
            project.depend(manager, &[name]);
            project.write("pnpm-workspace.yaml", yaml);
            // pnpm 10 has no other version to offer.
            let Some(version) = version else {
                let stderr = project.nub_fails(&["install"]);
                assert!(stderr.contains(&format!("{name}@1.1.0")), "{stderr}");
                continue;
            };
            project.nub(&["install"]);
            let case = format!("{name}, {manager}, {yaml:?}");
            assert_eq!(project.installed(name), version, "{case}");
        }
    }
}

/// pnpm has `trustPolicy` since 10.21, and an older one installs whatever it refuses. Nub's
/// own check stays on there: it takes another version, and stops only for want of one.
#[test]
fn a_pnpm_without_the_trust_policy_keeps_nubs_own_check() {
    let both: &[&str] = &["publisher", "provenance"];
    let registry = Registry::start(&two_releases(["signed@1.0.0", "signed@1.1.0"], [both, &[]]));
    for (manager, range, installs) in [
        ("pnpm@10.20.0", "^1.0.0", true),
        ("pnpm@10.20.0", "1.1.0", false),
        ("pnpm@10.21.0", "^1.0.0", false),
    ] {
        let case = format!("{manager}, {range}");
        let project = registry.project();
        let manifest = json!({ "name": "app", "packageManager": manager,
            "dependencies": { "signed": range } });
        project.write("package.json", &manifest.to_string());
        project.write("pnpm-workspace.yaml", NO_DOWNGRADE);
        // The check leaves out what is this old.
        let npmrc = project.read(".npmrc") + "trustPolicyIgnoreAfter=0\n";
        project.write(".npmrc", &npmrc);
        let out = project.run(&["install"]);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.success(), installs, "{case}:\n{stderr}");
        assert!(stderr.contains("signed@1.1.0"), "{case}:\n{stderr}");
        if installs {
            assert_eq!(project.installed("signed"), "1.0.0", "{case}");
            assert!(!project.read("pnpm-lock.yaml").contains("signed@1.1.0"));
        } else {
            assert!(!project.dir.join("node_modules/signed").exists(), "{case}");
        }
    }
}

/// pnpm 12 installs without an optional dependency when it refuses every version of it, and
/// since 12.9 without one that requires such a dependency. Since 12.30 it stops where the
/// project or a local package declares the optional one. Like pnpm 10 and 11 it always stops
/// where the dependency is required, and where the lockfile has it.
#[test]
fn pnpm_12_leaves_out_an_optional_dependency_the_trust_policy_refuses() {
    let both: &[&str] = &["publisher", "provenance"];
    let [signed, unsigned] = two_releases(["signed@1.0.0", "signed@1.1.0"], [both, &[]]);
    let registry = Registry::start(&[
        signed,
        unsigned,
        Package {
            spec: "takes@1.0.0",
            source: "try { require('signed') } catch { module.exports = 'without signed' }",
            optional: &["signed@1.1.0"],
            ..Default::default()
        },
        Package {
            spec: "needs@1.0.0",
            dependencies: &["signed@1.1.0", "only@1.0.0"],
            ..Default::default()
        },
        Package {
            spec: "requires@1.0.0",
            dependencies: &["needs@1.0.0"],
            ..Default::default()
        },
        Package {
            spec: "brings@1.0.0",
            source: "try { require('requires') } catch { module.exports = 'without requires' }",
            optional: &["requires@1.0.0"],
            ..Default::default()
        },
        Package {
            spec: "only@1.0.0",
            ..Default::default()
        },
        Package {
            spec: "other@1.1.0",
            ..Default::default()
        },
    ]);
    let pnpm_12 = "pnpm@12.30.1";
    let depends = |on: &[&str]| {
        let on = on.iter().map(|name| (name.to_string(), json!("1.0.0")));
        json!({ "dependencies": on.collect::<serde_json::Map<_, _>>() })
    };
    let refused = json!({ "optionalDependencies": { "signed": "1.1.0" } });
    let above = json!({ "optionalDependencies": { "requires": "1.0.0" } });
    let local = json!({ "dependencies": { "local": "file:local" } });
    let install = |manager: &str, manifest: &serde_json::Value, of_local: &serde_json::Value| {
        let project = registry.project();
        let mut manifest = manifest.clone();
        manifest["packageManager"] = manager.into();
        project.write("package.json", &manifest.to_string());
        project.write("local/package.json", &of_local.to_string());
        project.write("pnpm-workspace.yaml", NO_DOWNGRADE);
        let out = project.run(&["install"]);
        let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
        assert!(stderr.contains("signed@1.1.0"), "{manifest}:\n{stderr}");
        (project, out.status.success(), stderr)
    };

    for (manager, name, left_out) in [
        ("pnpm@12.0.0", "takes", "signed"),
        ("pnpm@12.9.0", "brings", "requires"),
        (pnpm_12, "takes", "signed"),
        (pnpm_12, "brings", "requires"),
    ] {
        let (project, installed, stderr) = install(manager, &depends(&[name]), &refused);
        assert!(installed, "{manager}, {name}:\n{stderr}");
        let lockfile = project.read("pnpm-lock.yaml");
        for gone in ["signed", "needs", "requires", "only"] {
            assert!(!lockfile.contains(gone), "{gone} of {name}:\n{lockfile}");
        }
        std::fs::remove_dir_all(project.dir.join("node_modules")).unwrap();
        project.nub(&["ci"]);
        assert_eq!(project.load(name), format!("without {left_out}"));
    }

    for (manager, manifest, of_local) in [
        ("pnpm@12.0.0", &refused, &refused),
        ("pnpm@12.29.0", &refused, &refused),
        ("pnpm@12.29.0", &above, &refused),
        ("pnpm@12.0.0", &local, &refused),
        ("pnpm@12.29.0", &local, &refused),
        ("pnpm@12.29.0", &local, &above),
    ] {
        let (project, installed, stderr) = install(manager, manifest, of_local);
        let case = format!("{manager}, {manifest}, {of_local}");
        assert!(installed, "{case}:\n{stderr}");
        let lockfile = project.read("pnpm-lock.yaml");
        assert!(!lockfile.contains("@1."), "{case}:\n{lockfile}");
        // The lockfile has the answer, so nothing is written again. Nothing is resolved again
        // either, except by a plain install for a folder, which it compares each time.
        for command in ["ci", "install"] {
            std::fs::remove_dir_all(project.dir.join("node_modules")).unwrap();
            let stderr = project.nub_outside_ci(&[command]);
            let settled = !stderr.contains("signed@1.1.0");
            let compared = command == "install" && *manifest == local;
            assert!(settled || compared, "{case}, {command}:\n{stderr}");
        }
        assert_eq!(project.read("pnpm-lock.yaml"), lockfile, "{case}");
    }

    for (manager, manifest, of_local) in [
        ("pnpm@12.8.2", depends(&["brings"]), &refused),
        ("pnpm@12.8.2", above.clone(), &refused),
        ("pnpm@12.29.0", depends(&["needs"]), &refused),
        ("pnpm@12.30.0", refused.clone(), &refused),
        ("pnpm@11.29.1", depends(&["takes"]), &refused),
        ("pnpm@11.29.1", depends(&["brings"]), &refused),
        ("pnpm@10.34.4", depends(&["takes"]), &refused),
        (pnpm_12, depends(&["needs"]), &refused),
        (pnpm_12, depends(&["takes", "needs"]), &refused),
        (pnpm_12, depends(&["brings", "needs"]), &refused),
        (pnpm_12, refused.clone(), &refused),
        (pnpm_12, above.clone(), &refused),
        (pnpm_12, local.clone(), &refused),
        (pnpm_12, local.clone(), &above),
    ] {
        let (_, installed, stderr) = install(manager, &manifest, of_local);
        let case = format!("{manager}, {manifest}, {of_local}");
        assert!(!installed, "{case}:\n{stderr}");
        assert!(
            stderr.contains("ERR_NUB_TRUST_DOWNGRADE"),
            "{case}:\n{stderr}"
        );
    }

    // Another package that the lockfile has under this name isn't what is left out.
    let project = registry.project();
    let mut manifest = json!({ "packageManager": pnpm_12,
        "dependencies": { "signed": "npm:other@1.1.0" } });
    project.write("package.json", &manifest.to_string());
    project.nub(&["install"]);
    manifest["dependencies"]["takes"] = "1.0.0".into();
    project.write("package.json", &manifest.to_string());
    project.write("pnpm-workspace.yaml", NO_DOWNGRADE);
    project.nub(&["install", "--no-frozen-lockfile"]);
    assert!(!project.read("pnpm-lock.yaml").contains("signed@1.1.0"));

    let yaml = format!("{NO_DOWNGRADE}trustLockfile: true\n");
    for name in ["takes", "brings"] {
        let project = registry.locked_unchecked(pnpm_12, &yaml, &[name]);
        let lockfile = project.read("pnpm-lock.yaml");
        assert!(lockfile.contains("signed@1.1.0"), "{lockfile}");
        let stderr = project.nub_fails(&["update"]);
        assert!(stderr.contains("ERR_NUB_TRUST_DOWNGRADE"), "{stderr}");
        assert_eq!(project.read("pnpm-lock.yaml"), lockfile);
    }
}

/// Without publish times there is no telling which version came first. pnpm 11 and 12
/// let one pass, unless the project says otherwise, and pnpm 10 never does.
#[test]
fn a_trust_policy_needs_publish_times_where_the_project_says_so() {
    let undated = |spec| Package {
        spec,
        published: UNDATED,
        ..Default::default()
    };
    let registry = Registry::start(&[
        undated("none@1.1.0"),
        Package {
            spec: "some@1.0.0",
            ..Default::default()
        },
        undated("some@1.1.0"),
    ]);
    // The age limit would pass over what has no time.
    let policy = format!("{NO_DOWNGRADE}minimumReleaseAge: 0\n");
    let minds = format!("{policy}minimumReleaseAgeIgnoreMissingTime: false\n");
    for (manager, yaml, installs) in [
        ("pnpm@10.34.4", &policy, false),
        ("pnpm@11.29.1", &policy, true),
        ("pnpm@11.29.1", &minds, false),
        ("pnpm@12.30.1", &policy, true),
        ("pnpm@12.30.1", &minds, false),
    ] {
        for name in ["none", "some"] {
            let project = registry.project();
            project.depend(manager, &[name]);
            project.write("pnpm-workspace.yaml", yaml);
            let out = project.run(&["install"]);
            let stderr = String::from_utf8_lossy(&out.stderr);
            let case = format!("{name}, {manager}, {yaml:?}");
            assert_eq!(out.status.success(), installs, "{case}:\n{stderr}");
            if installs {
                assert_eq!(project.installed(name), "1.1.0", "{case}");
                std::fs::remove_dir_all(project.dir.join("node_modules")).unwrap();
                project.nub(&["install", "--frozen-lockfile"]);
            }
        }
    }
}

/// Unasked, Nub refuses a version with less evidence than an earlier one had, before it
/// links anything.
#[test]
fn a_version_that_lost_its_evidence_stops_an_install() {
    let both: &[&str] = &["publisher", "provenance"];
    let registry = Registry::start(&two_releases(["signed@1.0.0", "signed@1.1.0"], [both, &[]]));
    let project = registry.project();
    let manifest = r#"{ "name": "app", "dependencies": { "signed": "1.1.0" } }"#;
    project.write("package.json", manifest);
    // The check leaves out what is this old.
    let npmrc = project.read(".npmrc");
    project.write(".npmrc", &format!("{npmrc}trustPolicyIgnoreAfter=0\n"));
    let out = project.run(&["install"]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(23), "{stderr}");
    assert!(stderr.contains("ERR_NUB_TRUST_DOWNGRADE"), "{stderr}");
    assert!(!project.dir.join("node_modules/signed").exists());

    project.write(".npmrc", &npmrc);
    project.nub(&["install"]);
    assert_eq!(project.installed("signed"), "1.1.0");
}

/// `add` saves the version that the install takes, or none.
#[test]
fn add_passes_over_a_version_the_trust_policy_refuses() {
    let both: &[&str] = &["publisher", "provenance"];
    let registry = Registry::start(&two_releases(["signed@1.0.0", "signed@1.1.0"], [both, &[]]));
    for (manager, added) in [
        ("pnpm@10.34.4", None),
        ("pnpm@11.29.1", Some("^1.0.0")),
        ("pnpm@12.30.1", None),
        ("nub@1.0.0", Some("^1.0.0")),
    ] {
        for spec in ["signed", "signed@^1.0.0"] {
            let project = registry.project();
            project.depend(manager, &[]);
            project.write("pnpm-workspace.yaml", NO_DOWNGRADE);
            // Nub's own check leaves out what is this old.
            let npmrc = project.read(".npmrc") + "trustPolicyIgnoreAfter=0\n";
            project.write(".npmrc", &npmrc);
            let before = project.read("package.json");
            let Some(saved) = added else {
                let stderr = project.nub_fails(&["add", spec]);
                assert!(stderr.contains("signed@1.1.0"), "{stderr}");
                assert_eq!(project.read("package.json"), before, "{manager}, {spec}");
                continue;
            };
            project.nub(&["add", spec]);
            let manifest: Value = serde_json::from_str(&project.read("package.json")).unwrap();
            let case = format!("{manager}, {spec}");
            assert_eq!(manifest["dependencies"]["signed"], saved, "{case}");
            assert_eq!(project.installed("signed"), "1.0.0", "{case}");
        }
    }
}

/// pnpm 11 and 12 give a tag the best version below the refused one, as they do where the
/// one it names is too new. `add` in pnpm 12 saves the version that the tag names.
#[test]
fn a_tag_moves_past_a_version_the_trust_policy_refuses() {
    let release = |spec, published, tag, is_signed| Package {
        spec,
        published,
        tag,
        evidence: if is_signed {
            &["publisher", "provenance"]
        } else {
            &[]
        },
        ..Default::default()
    };
    let registry = Registry::start(&[
        release("tool@1.0.0", "2020-01-01T00:00:00.000Z", "latest", true),
        release("tool@1.1.0", "2020-02-01T00:00:00.000Z", "", true),
        release("tool@1.1.1", "2020-02-02T00:00:00.000Z", "", false),
        release("tool@1.2.0", "2020-03-01T00:00:00.000Z", "next", false),
        release("tool@2.0.0-beta.1", "2020-04-01T00:00:00.000Z", "", true),
        release(
            "tool@2.0.0-beta.2",
            "2020-05-01T00:00:00.000Z",
            "beta",
            false,
        ),
        release("lone@1.0.0", "2020-01-01T00:00:00.000Z", "latest", true),
        release("lone@2.0.0", "2020-02-01T00:00:00.000Z", "next", false),
    ]);
    // Only Nub's own projects go to another major.
    for (manager, installs, adds, lone) in [
        ("pnpm@10.34.4", false, false, None),
        ("pnpm@11.29.1", true, true, None),
        ("pnpm@12.30.1", true, false, None),
        ("nub@1.0.0", true, true, Some("1.0.0")),
    ] {
        for (name, tag, below) in [
            ("tool", "next", Some("1.1.0")),
            ("tool", "beta", Some("2.0.0-beta.1")),
            ("lone", "next", lone),
        ] {
            let spec = format!("{name}@{tag}");
            for (args, moves) in [(&["install"][..], installs), (&["add", &spec], adds)] {
                let project = registry.project();
                let asked = match args.len() {
                    1 => json!({ name: tag }),
                    _ => json!({}),
                };
                let manifest = json!({ "name": "app", "packageManager": manager,
                    "dependencies": asked });
                project.write("package.json", &manifest.to_string());
                project.write("pnpm-workspace.yaml", NO_DOWNGRADE);
                // Nub's own check leaves out what is this old.
                let npmrc = project.read(".npmrc") + "trustPolicyIgnoreAfter=0\n";
                project.write(".npmrc", &npmrc);
                match below.filter(|_| moves) {
                    Some(version) => {
                        project.nub(args);
                        let installed = project.installed(name);
                        assert_eq!(installed, version, "{manager}, {args:?} {tag}");
                    }
                    None => {
                        let stderr = project.nub_fails(args);
                        let is_refused = stderr.contains("ERR_NUB_TRUST_DOWNGRADE");
                        assert!(is_refused, "{manager}, {args:?} {tag}:\n{stderr}");
                    }
                }
            }
        }
    }
}

/// pnpm 11 and 12 hold the versions in a lockfile to it too, and pnpm 10 only
/// the ones it picks.
#[test]
fn a_trust_policy_applies_to_the_versions_a_pnpm_11_lockfile_holds() {
    let both: &[&str] = &["publisher", "provenance"];
    let registry = Registry::start(&two_releases(["signed@1.0.0", "signed@1.1.0"], [both, &[]]));
    let and = |more: &str| format!("{NO_DOWNGRADE}{more}\n");
    let pnpm_11 = "pnpm@11.29.1";
    for (manager, yaml, installs) in [
        (pnpm_11, NO_DOWNGRADE.to_string(), false),
        ("pnpm@12.30.1", NO_DOWNGRADE.to_string(), false),
        ("pnpm@10.34.4", NO_DOWNGRADE.to_string(), true),
        (pnpm_11, String::new(), true),
        (pnpm_11, "trustPolicy: off\n".to_string(), true),
        (pnpm_11, and(ONE_DAY), false),
        (pnpm_11, and("trustPolicyExclude: [signed]"), true),
        (pnpm_11, and("trustPolicyIgnoreAfter: 1440"), true),
        (pnpm_11, and("trustLockfile: true"), true),
    ] {
        for mode in ["--frozen-lockfile", "--no-frozen-lockfile"] {
            let case = format!("{manager}, {yaml:?}, {mode}");
            let project = registry.locked_unchecked(manager, &yaml, &["signed"]);
            let lockfile = project.read("pnpm-lock.yaml");
            let out = project.run(&["install", mode]);
            let stderr = String::from_utf8_lossy(&out.stderr);
            assert_eq!(out.status.success(), installs, "{case}:\n{stderr}");
            let linked = project.dir.join("node_modules/signed").exists();
            assert_eq!(linked, installs, "{case}: whether it is linked");
            assert_eq!(project.read("pnpm-lock.yaml"), lockfile, "{case}");
            let refusal = "signed@1.1.0: no evidence, after trusted publisher on 1.0.0";
            assert_eq!(stderr.contains(refusal), !installs, "{case}:\n{stderr}");
        }
    }

    // The way out that the message names.
    let project = registry.locked_unchecked(pnpm_11, NO_DOWNGRADE, &["signed"]);
    project.nub(&["update", "signed"]);
    project.nub(&["ci"]);
    assert!(project.read("pnpm-lock.yaml").contains("signed@1.0.0"));
}

/// Whether a workspace's `app` loads its sibling `ui` from the project's folder
/// (`source`) or from the one it is published from (`dist`).
fn published_from_dist(registry: &Registry, manager: &str, publish: Value) -> Project {
    let project = registry.workspace(
        manager,
        &json!({}),
        &[
            (
                "app",
                json!({ "dependencies": { "ui": if manager.starts_with("npm") { "*" } else { "workspace:*" } } }),
            ),
            ("ui", json!({ "bin": "cli.js", "publishConfig": publish })),
        ],
    );
    let ui = project.member("ui");
    let built = json!({ "name": "ui", "version": "1.0.0", "bin": "built.js",
        "publishConfig": { "registry": "https://dist.example/" } });
    ui.write("dist/package.json", &built.to_string());
    ui.write("dist/index.js", "module.exports = 'dist'");
    ui.write("index.js", "module.exports = 'source'");
    for file in ["cli.js", "dist/built.js"] {
        ui.write(
            file,
            "#!/usr/bin/env node\nconsole.log(require('./index.js'))\n",
        );
    }
    project
}

/// pnpm links and packs a project from the directory in its `publishConfig`, and its
/// frozen install compares what the lockfile has on that. Its majors differ in
/// recording `linkDirectory: false`. Other package managers don't know the field.
#[test]
fn a_project_is_linked_and_packed_from_the_directory_it_is_published_from() {
    let registry = Registry::start(&[]);
    let dist = json!({ "directory": "dist" });
    let not_linked = json!({ "directory": "dist", "linkDirectory": false });
    let row = |fields: &str| format!("\n  packages/ui:{fields}");
    for (manager, publish, loads, fields) in [
        (
            "pnpm@10.34.4",
            &dist,
            "dist",
            "\n    publishDirectory: dist\n",
        ),
        (
            "pnpm@11.29.1",
            &dist,
            "dist",
            "\n    publishDirectory: dist\n",
        ),
        (
            "pnpm@10.34.4",
            &not_linked,
            "source",
            "\n    publishDirectory: dist\n",
        ),
        (
            "pnpm@12.30.1",
            &not_linked,
            "source",
            "\n    linkDirectory: false\n    publishDirectory: dist\n",
        ),
    ] {
        let case = format!("{manager}, {publish}");
        let project = published_from_dist(&registry, manager, publish.clone());
        project.nub(&["install"]);
        let (app, ui) = (project.member("app"), project.member("ui"));
        assert_eq!(app.load("ui"), loads, "{case}");
        let lockfile = project.read("pnpm-lock.yaml");
        let target = if loads == "dist" {
            "../ui/dist"
        } else {
            "../ui"
        };
        for expected in [&format!("version: link:{target}\n"), &row(fields)] {
            assert!(lockfile.contains(expected.as_str()), "{case}:\n{lockfile}");
        }
        project.nub(&["install", "--frozen-lockfile"]);
        assert_eq!(app.load("ui"), loads, "{case}, frozen");
        assert_eq!(app.nub(&["exec", "ui"]).trim(), loads, "{case}");

        let packed = ui.nub(&["pack"]);
        assert!(ui.dir.join("dist/ui-1.0.0.tgz").exists(), "{case}");
        let published = ui.nub(&["publish", "--dry-run", "--no-git-checks"]);
        assert!(
            published.contains("https://dist.example/ui"),
            "{case}:\n{published}"
        );
        for files in [packed, published] {
            let files: Vec<&str> = files.lines().map(str::trim).collect();
            assert!(files.contains(&"built.js"), "{case}: {files:?}");
        }

        // The field is gone, and only a plain install takes that up.
        ui.write("package.json", r#"{ "name": "ui", "version": "1.0.0" }"#);
        project.nub_fails(&["install", "--frozen-lockfile"]);
        assert_eq!(project.read("pnpm-lock.yaml"), lockfile, "{case}");
        project.nub_outside_ci(&["install"]);
        let lockfile = project.read("pnpm-lock.yaml");
        assert!(lockfile.contains(&row(" {}\n")), "{case}:\n{lockfile}");
        assert_eq!(app.load("ui"), "source", "{case}");
    }

    // So is the copy for a project that injects it.
    let project = published_from_dist(&registry, "pnpm@11.29.1", dist.clone());
    let app = project.member("app");
    let manifest = json!({ "name": "app", "version": "1.0.0", "dependencies": { "ui": "workspace:*" },
        "dependenciesMeta": { "ui": { "injected": true } } });
    app.write("package.json", &manifest.to_string());
    project.nub(&["install"]);
    assert_eq!(app.load("ui"), "dist");

    // pnpm takes no absolute path, and Nub's `pack` followed one.
    let elsewhere = registry.project();
    elsewhere.write("package.json", r#"{ "name": "other", "version": "1.0.0" }"#);
    let absolute = json!({ "directory": elsewhere.dir });
    let project = published_from_dist(&registry, "pnpm@11.29.1", absolute);
    for args in [&["pack"][..], &["publish", "--dry-run", "--no-git-checks"]] {
        let stderr = project.member("ui").nub_fails(args);
        assert!(
            stderr.contains("ERR_NUB_INVALID_PUBLISH_DIRECTORY"),
            "{args:?}:\n{stderr}"
        );
    }

    let project = published_from_dist(&registry, "npm@11.0.0", dist);
    project.nub(&["install"]);
    assert_eq!(project.member("app").load("ui"), "source");
    let ui = project.member("ui");
    ui.nub(&["pack"]);
    assert!(ui.dir.join("ui-1.0.0.tgz").exists());
}

/// A published directory is a build's output as a rule, so the first install links one
/// that isn't there. Its commands work from its build on, or from the next install if
/// the project has other names for them.
#[test]
fn a_published_directory_may_be_built_after_the_first_install() {
    let registry = Registry::start(&[Package {
        spec: "dep@1.0.0",
        ..Default::default()
    }]);
    let unbuilt = |ui_manifest: Value| {
        let dist = json!({ "directory": "dist" });
        let project = published_from_dist(&registry, "pnpm@11.29.1", dist.clone());
        let ui = project.member("ui");
        let mut manifest = json!({ "name": "ui", "version": "1.0.0", "publishConfig": dist });
        let fields = ui_manifest.as_object().unwrap().clone();
        manifest.as_object_mut().unwrap().extend(fields);
        ui.write("package.json", &manifest.to_string());
        std::fs::rename(ui.dir.join("dist"), ui.dir.join("built")).unwrap();
        project
    };
    let build = |project: &Project| {
        let ui = project.member("ui").dir;
        std::fs::rename(ui.join("built"), ui.join("dist")).unwrap();
    };

    let project = unbuilt(json!({ "bin": "dist/built.js", "license": "ISC" }));
    project.nub(&["install"]);
    let app = project.member("app");
    app.nub_fails(&["exec", "ui"]);
    assert!(app.nub(&["licenses", "list"]).contains("ISC"));
    build(&project);
    assert_eq!(app.load("ui"), "dist");
    assert_eq!(app.nub(&["exec", "ui"]).trim(), "dist");

    let project = unbuilt(json!({ "bin": "cli.js" }));
    let app = project.member("app");
    let dependencies = json!({ "ui": "workspace:*", "dep": "1.0.0" });
    let manifest = json!({ "name": "app", "version": "1.0.0", "dependencies": dependencies });
    app.write("package.json", &manifest.to_string());
    project.nub_outside_ci(&["install"]);
    build(&project);
    app.nub_fails(&["exec", "ui"]);
    // Only an install has to do with that. This refuses a tree that is out of date.
    project.nub_outside_ci(&["patch", "dep@1.0.0"]);
    project.nub_outside_ci(&["install"]);
    assert_eq!(app.nub(&["exec", "ui"]).trim(), "dist");

    // The build is a script of the install: of `ui`, before `app` runs the command in
    // its own, or of the last project.
    let build =
        |ui: &str| format!(r#"node -e "require('fs').renameSync('{ui}built', '{ui}dist')""#);
    for (ui_prepare, app_prepare) in [
        (build(""), "ui".to_string()),
        ("node -v".to_string(), build("../ui/")),
    ] {
        let scripts = json!({ "prepare": ui_prepare });
        let project = unbuilt(json!({ "bin": "cli.js", "scripts": scripts }));
        let app = project.member("app");
        let manifest = json!({ "name": "app", "version": "1.0.0",
            "dependencies": { "ui": "workspace:*" }, "scripts": { "prepare": app_prepare } });
        app.write("package.json", &manifest.to_string());
        project.nub(&["install"]);
        assert_eq!(app.nub(&["exec", "ui"]).trim(), "dist");
    }
}

/// pnpm records a project's `dependenciesMeta`, and its frozen install refuses a
/// lockfile with another one. Nub wrote none of a project's fields before, so a
/// lockfile without any goes on installing.
#[test]
fn a_projects_dependencies_meta_is_part_of_its_lockfile() {
    let registry = two_releases_of_each();
    let (project, lockfile) = registry.locked_behind("pnpm-lock.yaml", "pnpm@11.29.1", &["direct"]);
    let declare = |meta: Value| {
        let mut manifest: Value = serde_json::from_str(&project.read("package.json")).unwrap();
        manifest["dependenciesMeta"] = meta;
        project.write("package.json", &manifest.to_string());
    };
    declare(json!({ "direct": { "injected": false, "built": true } }));
    project.nub(&["install", "--frozen-lockfile"]);
    assert_eq!(project.read("pnpm-lock.yaml"), lockfile);

    // The locked versions stay.
    project.nub_outside_ci(&["install"]);
    let recorded =
        "    dependenciesMeta:\n      direct:\n        built: true\n        injected: false\n";
    let written = project.read("pnpm-lock.yaml");
    assert_eq!(written.replace(recorded, ""), lockfile);
    assert_ne!(written, lockfile);
    project.nub(&["install", "--frozen-lockfile"]);
    declare(json!({ "direct": { "injected": false, "built": false } }));
    project.nub_fails(&["install", "--frozen-lockfile"]);

    project.nub(&["remove", "direct"]);
    assert!(!project.read("package.json").contains("dependenciesMeta"));
    assert!(!project.read("pnpm-lock.yaml").contains("dependenciesMeta"));

    // A lockfile for one branch is no different.
    let project = registry.project();
    let manifest = json!({ "name": "root", "packageManager": "pnpm@11.29.1",
        "dependencies": { "direct": "1.0.0" }, "dependenciesMeta": { "direct": { "built": true } },
        "publishConfig": { "directory": "dist" } });
    project.write("package.json", &manifest.to_string());
    project.write("pnpm-workspace.yaml", "gitBranchLockfile: true\n");
    git(
        &project.dir,
        &project.home.join("no.gitconfig"),
        "init -q -b side",
    );
    project.nub(&["install"]);
    let lockfile = project.read("pnpm-lock.side.yaml");
    for field in ["dependenciesMeta:", "publishDirectory: dist"] {
        assert!(lockfile.contains(field), "{field}:\n{lockfile}");
    }
}

fn peers_and_takers() -> Registry {
    const VERSION: &str = "module.exports = 'peer ' + require('./package.json').version;";
    Registry::start(&[
        Package {
            spec: "peer@1.0.0",
            source: VERSION,
            ..Default::default()
        },
        Package {
            spec: "peer@2.0.0",
            source: VERSION,
            ..Default::default()
        },
        Package {
            spec: "takes@1.0.0",
            peers: &["peer@*"],
            source: "module.exports = require('peer');",
            ..Default::default()
        },
        Package {
            spec: "wants@1.0.0",
            dependencies: &["ui@^1.0.0"],
            source: "module.exports = require('ui');",
            ..Default::default()
        },
        Package {
            spec: "leaf@1.0.0",
            ..Default::default()
        },
    ])
}

/// A project that has `peer` as a peer, and in `version` for its own work.
fn ui_with_a_peer(version: &str) -> Value {
    json!({ "peerDependencies": { "peer": "*" }, "devDependencies": { "peer": version } })
}

/// pnpm 10, 11 and 12 lock a copy of an injected project with the peers of the one that
/// asks for it, and a link where the copy would load the same packages. A copy depends
/// on what the project's own `package.json` says, not on the one it is published with.
#[test]
fn an_injected_project_is_a_copy_where_it_would_load_other_packages() {
    let registry = peers_and_takers();
    let keep = "dedupeInjectedDeps: false\n";
    let takes =
        json!({ "dependencies": { "takes": "1.0.0" }, "devDependencies": { "peer": "2.0.0" } });
    let own = json!({ "dependencies": { "peer": "2.0.0" } });
    let sibling = json!({ "dependencies": { "peer": "2.0.0", "util": "workspace:*" } });
    let published =
        json!({ "dependencies": { "peer": "2.0.0" }, "publishConfig": { "directory": "dist" } });
    for (ui, yaml, version, through, loads) in [
        (
            ui_with_a_peer("2.0.0"),
            "",
            "file:packages/ui(peer@1.0.0)",
            "peer",
            "peer 1.0.0",
        ),
        (
            ui_with_a_peer("1.0.0"),
            "",
            "link:../ui",
            "peer",
            "peer 1.0.0",
        ),
        (
            takes,
            "",
            "file:packages/ui(peer@1.0.0)",
            "takes",
            "peer 1.0.0",
        ),
        (own.clone(), "", "link:../ui", "peer", "peer 2.0.0"),
        (own, keep, "file:packages/ui", "peer", "peer 2.0.0"),
        (sibling, "", "file:packages/ui", "peer", "peer 2.0.0"),
        (published, "", "file:packages/ui/dist", "peer", "peer 2.0.0"),
    ] {
        for (manager, file) in [
            ("pnpm@10.34.4", "pnpm-lock.yaml"),
            ("pnpm@11.29.1", "pnpm-lock.yaml"),
            ("pnpm@12.30.1", "pnpm-lock.yaml"),
            ("", "nub.lock"),
        ] {
            if manager.is_empty() && (!yaml.is_empty() || version.ends_with("dist")) {
                continue;
            }
            let app = json!({
                "dependencies": { "ui": "workspace:*", "peer": "1.0.0", "leaf": "1.0.0" },
                "dependenciesMeta": { "ui": { "injected": true } },
            });
            let members = [("app", app), ("ui", ui.clone()), ("util", json!({}))];
            let project = registry.workspace(manager, &json!({}), &members);
            if !manager.is_empty() {
                let yaml = format!("packages: ['packages/*']\n{yaml}");
                project.write("pnpm-workspace.yaml", &yaml);
            }
            let source = format!("module.exports = require('{through}');");
            let dist = json!({ "name": "ui", "version": "1.0.0" }).to_string();
            for (path, text) in [
                ("index.js", source.as_str()),
                ("dist/index.js", source.as_str()),
                ("dist/package.json", dist.as_str()),
            ] {
                project.member("ui").write(path, text);
            }
            let what = format!("{manager:?}, {ui}, {yaml:?}");
            let is_as_expected = |after: &str| {
                let lockfile = project.read(file);
                for line in [
                    format!("version: {version}\n"),
                    "    dependenciesMeta:\n      ui:\n        injected: true\n".to_string(),
                ] {
                    assert!(lockfile.contains(&line), "{what}, {after}:\n{lockfile}");
                }
                let loaded = project.load("./packages/app/node_modules/ui");
                assert_eq!(loaded, loads, "{what}, {after}");
                lockfile
            };
            project.nub_outside_ci(&["install"]);
            let lockfile = is_as_expected("an install");
            std::fs::remove_dir_all(project.dir.join("node_modules")).unwrap();
            project.nub(&["install", "--frozen-lockfile"]);
            is_as_expected("a frozen install");
            project.nub_outside_ci(&["install", "--force"]);
            assert_eq!(is_as_expected("another install"), lockfile, "{what}");
            project.nub_outside_ci(&["add", "leaf@1.0.0", "--filter", "util"]);
            is_as_expected("an add");
            // Only `app` is resolved here, so `ui` counts as it is in the lockfile.
            project.nub_outside_ci(&["update", "leaf", "--filter", "app"]);
            is_as_expected("an update");
        }
    }
}

/// npm, Yarn and Bun have no copies of a workspace project, so a switch gives them the
/// lockfile that they would get for a project without `injected`.
#[test]
fn a_switch_from_pnpm_links_an_injected_project() {
    let package = |spec| Package {
        spec,
        ..Default::default()
    };
    let manager = |spec| Package {
        runs: true,
        ..package(spec)
    };
    let registry = Registry::start(&[
        package("peer@1.0.0"),
        package("peer@2.0.0"),
        manager("npm@11.21.3"),
        manager("bun@1.3.0"),
        manager("yarn@1.22.22"),
    ]);
    for (target, file) in [
        ("npm@11.21.3", "package-lock.json"),
        ("bun@1.3.0", "bun.lock"),
        ("yarn@1.22.22", "yarn.lock"),
    ] {
        let [copied, linked] = [true, false].map(|injected| {
            let app = json!({
                "dependencies": { "ui": "^1.0.0", "peer": "1.0.0" },
                "dependenciesMeta": { "ui": { "injected": injected } },
            });
            let members = [("app", app), ("ui", ui_with_a_peer("2.0.0"))];
            let project = registry.workspace("pnpm@11.29.1", &json!({}), &members);
            let yaml = "packages: ['packages/*']\nlinkWorkspacePackages: true\n";
            project.write("pnpm-workspace.yaml", yaml);
            project.nub_outside_ci(&["install"]);
            let lockfile = project.read("pnpm-lock.yaml");
            let version = match injected {
                true => "version: file:packages/ui(peer@1.0.0)\n",
                false => "version: link:../ui\n",
            };
            assert!(lockfile.contains(version), "{lockfile}");
            project.nub_outside_ci(&["pm", "use", target]);
            project.read(file)
        });
        assert_eq!(copied, linked, "{target}");
    }
}

/// Every `remove` changes the lockfile, so `--frozen-lockfile` refuses it, as it
/// refuses an `add`.
#[test]
fn a_frozen_lockfile_keeps_its_packages() {
    let registry = two_releases_of_each();
    let left = json!({ "dependencies": { "left": "1.0.0" } });
    let project = registry.workspace("", &left, &[("member", left.clone())]);
    project.nub_outside_ci(&["install"]);
    let files = ["package.json", "packages/member/package.json", "nub.lock"];
    let before = files.map(|file| project.read(file));
    for filter in [&[][..], &["--filter", "member"]] {
        let remove = [filter, &["remove", "--frozen-lockfile", "left"]].concat();
        let error = project.nub_fails(&remove);
        assert!(error.contains("ERR_NUB_OUTDATED_LOCKFILE"), "{error}");
        let after = files.map(|file| project.read(file));
        assert_eq!(before, after, "{remove:?}");
    }
}

/// In CI the project gets a store of its own, and the lockfile stays as it is. `CI`
/// tells it, unless it is empty or `false`. A pnpm project also goes by the variables of
/// services that don't set `CI`, as its pnpm does.
#[test]
fn what_counts_as_ci_goes_by_the_projects_package_manager() {
    let registry = two_releases_of_each();
    // A test build downloads packages on GitHub's runners only while `GITHUB_ACTIONS`
    // is set, so the store has them before the installs below drop it.
    let packages = registry.project();
    packages.depend("", &["left", "deep"]);
    packages.nub_outside_ci(&["install"]);
    let (pnpm, azure) = ("pnpm@11.29.1", ("TF_BUILD", "True"));
    for (manager, set, in_ci) in [
        ("", &[][..], false),
        ("", &[("CI", "")], false),
        ("", &[("CI", "false")], false),
        ("", &[("CI", "0")], true),
        ("", &[("CI", "true")], true),
        ("", &[azure], false),
        ("npm@11.6.0", &[azure], false),
        ("bun@1.5.0", &[azure], false),
        (pnpm, &[], false),
        (pnpm, &[("TF_BUILD", "")], false),
        (pnpm, &[azure], true),
        (pnpm, &[azure, ("CI", "")], true),
        (pnpm, &[azure, ("CI", "false")], false),
    ] {
        let project = registry.project();
        let install = || {
            let mut command = project.command(&["install"]);
            command.env_remove("CI").env_remove("GITHUB_ACTIONS");
            command.envs(set.iter().copied());
            let out = command.output().unwrap();
            let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
            (out.status.success(), stderr)
        };
        let case = format!("{manager} {set:?}");
        project.depend(manager, &["left"]);
        let (installed, stderr) = install();
        assert!(installed, "{case}:\n{stderr}");
        let left = std::fs::canonicalize(project.dir.join("node_modules/left")).unwrap();
        let root = project.dir.canonicalize().unwrap();
        assert_eq!(left.starts_with(root), in_ci, "{case}: {left:?}");

        project.depend(manager, &["left", "deep"]);
        let (installed, stderr) = install();
        assert_eq!(installed, !in_ci, "{case}:\n{stderr}");
        let outdated = stderr.contains("ERR_NUB_OUTDATED_LOCKFILE");
        assert_eq!(outdated, in_ci, "{case}:\n{stderr}");
    }
}

/// `--color` reaches the output of the package manager, errors included.
#[test]
fn the_package_managers_output_takes_the_color_option() {
    let registry = Registry::start(&["dep@1.0.0"].map(|spec| Package {
        spec,
        ..Default::default()
    }));
    for args in [&["install"][..], &["view", "missing"]] {
        for (color, colored) in [("--color=always", true), ("--color=never", false)] {
            let project = registry.project();
            project.write(
                "package.json",
                r#"{ "name": "app", "dependencies": { "dep": "1.0.0" } }"#,
            );
            let mut command = project.command(&[&[color], args].concat());
            // The other answer, which the option overrules.
            let output = match colored {
                true => command.env("NO_COLOR", "1"),
                false => command.env("FORCE_COLOR", "1"),
            }
            .output()
            .unwrap();
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert_eq!(stderr.contains("\u{1b}["), colored, "{args:?}\n{stderr}");
        }
    }
}

/// Every project decides for its own dependencies. A lockfile of npm, Yarn or Bun has
/// no place for a copy, so projects with one get links.
#[test]
fn only_who_asks_gets_a_copy_of_a_project() {
    let registry = peers_and_takers();
    let asks = |peer: &str, spec: &str, injected: bool| {
        json!({ "dependencies": { "ui": spec, "peer": peer },
            "dependenciesMeta": { "ui": { "injected": injected } } })
    };
    for (manager, yaml, spec, expected) in [
        (
            "pnpm@11.29.1",
            "",
            "workspace:*",
            ["peer 1.0.0", "peer 2.0.0", "peer 2.0.0"],
        ),
        (
            "pnpm@11.29.1",
            "injectWorkspacePackages: true\n",
            "workspace:*",
            ["peer 1.0.0", "peer 2.0.0", "peer 1.0.0"],
        ),
        // A path to a project is as good as asking.
        (
            "pnpm@11.29.1",
            "",
            "file:../ui",
            ["peer 1.0.0", "peer 2.0.0", "peer 1.0.0"],
        ),
        ("npm@11.0.0", "", "*", ["peer 2.0.0"; 3]),
    ] {
        let members = [
            ("one", asks("1.0.0", spec, true)),
            ("two", asks("2.0.0", spec, true)),
            ("three", asks("1.0.0", spec, false)),
            ("ui", ui_with_a_peer("2.0.0")),
        ];
        let project = registry.workspace(manager, &json!({}), &members);
        if manager.starts_with("pnpm") {
            let yaml = format!("packages: ['packages/*']\n{yaml}");
            project.write("pnpm-workspace.yaml", &yaml);
        }
        project
            .member("ui")
            .write("index.js", "module.exports = require('peer');");
        for name in ["one", "two", "three"] {
            project
                .member(name)
                .write("index.js", "module.exports = require('ui');");
        }
        project.nub(&["install"]);
        let loaded = ["one", "two", "three"].map(|it| project.load(&format!("./packages/{it}")));
        assert_eq!(loaded, expected, "{manager}, {yaml:?}, {spec}");
    }
}

/// A package that an override leads to a project has a copy of it too, and keeps it when
/// something else changes.
#[test]
fn a_package_can_depend_on_a_copy_of_a_project() {
    let registry = peers_and_takers();
    let app = json!({ "dependencies": { "wants": "1.0.0", "peer": "1.0.0" } });
    let members = [("app", app), ("ui", ui_with_a_peer("2.0.0"))];
    let project = registry.workspace("pnpm@11.29.1", &json!({}), &members);
    project.write(
        "pnpm-workspace.yaml",
        "packages: ['packages/*']\ninjectWorkspacePackages: true\noverrides: { ui: 'workspace:*' }\n",
    );
    project
        .member("ui")
        .write("index.js", "module.exports = require('peer');");
    for args in [
        &["install"][..],
        &["add", "leaf@1.0.0", "--filter", "app"],
        &["install", "--frozen-lockfile"],
    ] {
        project.nub_outside_ci(args);
        let lockfile = project.read("pnpm-lock.yaml");
        let copy = "ui: file:packages/ui(peer@1.0.0)\n";
        assert!(lockfile.contains(copy), "{args:?}:\n{lockfile}");
        let loaded = project.load("./packages/app/node_modules/wants");
        assert_eq!(loaded, "peer 1.0.0", "{args:?}");
    }
}

/// Such a project doesn't know what another depends on, so pnpm copies it either way.
#[test]
fn a_project_with_a_lockfile_of_its_own_gets_a_copy_of_every_injected_one() {
    let registry = Registry::start(&[]);
    let app = json!({ "dependencies": { "ui": "workspace:*" },
        "dependenciesMeta": { "ui": { "injected": true } } });
    let members = [("app", app), ("ui", json!({}))];
    let project = registry.workspace("pnpm@11.29.1", &json!({}), &members);
    project.write(
        "pnpm-workspace.yaml",
        "packages: ['packages/*']\nsharedWorkspaceLockfile: false\n",
    );
    for args in [&["install"][..], &["install", "--frozen-lockfile"]] {
        project.nub_outside_ci(args);
        let lockfile = project.read("packages/app/pnpm-lock.yaml");
        assert!(lockfile.contains("version: file:../ui\n"), "{lockfile}");
        let ui = project.dir.join("packages/app/node_modules/ui");
        let own = project.dir.join("packages/ui");
        assert_ne!(ui.canonicalize().unwrap(), own.canonicalize().unwrap());
    }
}

/// A copy depends on what the pnpmfile makes of its project's `package.json`, also where
/// the project itself isn't resolved. A path to a project is as good as asking for a copy.
#[test]
fn a_copy_has_the_dependencies_that_a_hook_gives_its_project() {
    let registry = peers_and_takers();
    for spec in ["workspace:*", "file:../ui"] {
        let app = json!({ "dependencies": { "ui": spec, "peer": "1.0.0", "takes": "1.0.0" },
            "dependenciesMeta": { "ui": { "injected": spec.starts_with("workspace:") } } });
        let members = [("app", app), ("ui", ui_with_a_peer("2.0.0"))];
        let project = registry.workspace("pnpm@11.29.1", &json!({}), &members);
        project.write(
            ".pnpmfile.cjs",
            "module.exports = { hooks: { readPackage(pkg) {
               if (pkg.name === 'ui') pkg.dependencies = { leaf: '1.0.0' };
               return pkg;
             } } };",
        );
        for args in [&["install"][..], &["update", "takes", "--filter", "app"]] {
            project.nub_outside_ci(args);
            let lockfile = project.read("pnpm-lock.yaml");
            let copy =
                "\n  ui@file:packages/ui(peer@1.0.0):\n    dependencies:\n      leaf: 1.0.0\n";
            assert!(lockfile.contains(copy), "{spec}, {args:?}:\n{lockfile}");
        }
    }
}

/// An install brings a copy in line with its project. A command that only needs the
/// packages to be there doesn't wait for one.
#[test]
fn an_install_updates_the_copy_of_a_project_that_changed() {
    let registry = peers_and_takers();
    let app = json!({ "dependencies": { "ui": "workspace:*", "peer": "1.0.0" },
        "dependenciesMeta": { "ui": { "injected": true } } });
    let members = [("app", app), ("ui", ui_with_a_peer("2.0.0"))];
    let project = registry.workspace("pnpm@11.29.1", &json!({}), &members);
    let has = |name: &str| {
        project
            .dir
            .join("packages/app/node_modules/ui")
            .join(name)
            .exists()
    };
    project.member("ui").write("old.js", "");
    project.nub_outside_ci(&["install"]);
    assert!(has("old.js"));

    project.member("ui").write("new.js", "");
    std::fs::remove_file(project.dir.join("packages/ui/old.js")).unwrap();
    project.nub_outside_ci(&["patch", "peer@1.0.0"]);
    assert_eq!((has("old.js"), has("new.js")), (true, false));
    project.nub_outside_ci(&["install"]);
    assert_eq!((has("old.js"), has("new.js")), (false, true));
    let stderr = project.nub_outside_ci(&["install"]);
    assert!(stderr.contains("Already up to date\n"), "{stderr}");
}

/// Earlier versions made the copy beside the lockfile, with the project's own peers.
#[test]
fn a_tree_with_copies_from_before_they_were_locked_is_linked_again() {
    let registry = peers_and_takers();
    let app = json!({ "dependencies": { "ui": "workspace:*", "peer": "1.0.0" },
        "dependenciesMeta": { "ui": { "injected": true } } });
    let members = [("app", app), ("ui", ui_with_a_peer("2.0.0"))];
    let project = registry.workspace("pnpm@11.29.1", &json!({}), &members);
    project
        .member("ui")
        .write("index.js", "module.exports = require('peer');");
    project.nub_outside_ci(&["install"]);
    let copy = project.dir.join("packages/app/node_modules/ui/index.js");
    std::fs::remove_file(&copy).unwrap();
    let state = project
        .dir
        .join("node_modules/.store/.nub-state/fresh.json");
    let mut older: Value = serde_json::from_slice(&std::fs::read(&state).unwrap()).unwrap();
    older["layout"]["links_revision"] = json!(8);
    std::fs::write(&state, older.to_string()).unwrap();
    project.nub_outside_ci(&["install"]);
    assert!(!copy.exists(), "nothing says that the tree is out of date");

    std::fs::write(&state, older.to_string()).unwrap();
    let before = "node_modules/.store/ui@1.0.0+inject_0123456789";
    std::fs::create_dir(project.dir.join(before)).unwrap();
    project.nub_outside_ci(&["install"]);
    assert!(copy.exists());
}

/// `--frozen-lockfile` holds with `--lockfile-only` too, and `frozenLockfile: true`
/// is the same as the flag. pnpm 10, 11 and 12 refuse each of these.
#[test]
fn a_frozen_lockfile_is_not_written() {
    let registry = two_releases_of_each();
    let outdated = |manager: &str| {
        let (project, lockfile) = registry.locked_behind("pnpm-lock.yaml", manager, &["direct"]);
        project.depend(manager, &["direct", "left"]);
        (project, lockfile)
    };
    let manager = "pnpm@11.29.1";
    let setting = "frozenLockfile: true\n";
    for (yaml, args) in [
        ("", &["--frozen-lockfile", "--lockfile-only"][..]),
        (setting, &["--lockfile-only"]),
        (setting, &[]),
        (setting, &["--prefer-frozen-lockfile"]),
        (setting, &["--force"]),
    ] {
        let args = [&["install"], args].concat();
        let (project, lockfile) = outdated(manager);
        project.write("pnpm-workspace.yaml", yaml);
        let install = |project: &Project| {
            let out = project.command(&args).env("CI", "false").output().unwrap();
            (
                out.status.success(),
                String::from_utf8_lossy(&out.stderr).into_owned(),
            )
        };
        let (installed, stderr) = install(&project);
        assert!(!installed, "{yaml:?} {args:?}");
        assert!(
            stderr.contains("ERR_NUB_OUTDATED_LOCKFILE"),
            "{yaml:?} {args:?}:\n{stderr}"
        );
        assert_eq!(
            project.read("pnpm-lock.yaml"),
            lockfile,
            "{yaml:?} {args:?}"
        );

        std::fs::remove_file(project.dir.join("pnpm-lock.yaml")).unwrap();
        let (installed, stderr) = install(&project);
        let written = project.dir.join("pnpm-lock.yaml").exists();
        assert_eq!(
            (installed, written),
            (false, false),
            "{yaml:?} {args:?}:\n{stderr}"
        );

        project.write("pnpm-lock.yaml", &lockfile);
        project.depend(manager, &["direct"]);
        let (installed, stderr) = install(&project);
        assert!(installed, "{yaml:?} {args:?}:\n{stderr}");
    }

    // What isn't held to the lockfile still updates it.
    for (manager, yaml, args) in [
        (manager, setting, &["--no-frozen-lockfile"][..]),
        (manager, "frozenLockfile: false\n", &[]),
        (
            manager,
            "frozenLockfile: false\n",
            &["--prefer-frozen-lockfile"],
        ),
        (manager, "", &["--lockfile-only"]),
        // With a preference, pnpm 10 freezes no lockfile in CI. pnpm 11 does.
        ("pnpm@10.34.4", "preferFrozenLockfile: true\n", &[]),
    ] {
        let (project, lockfile) = outdated(manager);
        project.write("pnpm-workspace.yaml", yaml);
        project.nub(&[&["install"], args].concat());
        assert_ne!(
            project.read("pnpm-lock.yaml"),
            lockfile,
            "{manager} {yaml:?} {args:?}"
        );
    }
    let (project, _) = outdated(manager);
    project.write("pnpm-workspace.yaml", "preferFrozenLockfile: true\n");
    project.nub_fails(&["install"]);
    // Nor does `--force` lift what CI froze, in any pnpm.
    for manager in ["pnpm@10.34.4", manager, "pnpm@12.30.1"] {
        let (project, lockfile) = outdated(manager);
        project.nub_fails(&["install", "--force"]);
        assert_eq!(project.read("pnpm-lock.yaml"), lockfile, "{manager}");
        project.depend(manager, &["direct"]);
        project.nub(&["install", "--force"]);
        assert_eq!(project.read("pnpm-lock.yaml"), lockfile, "{manager}");
    }

    // npm has no such setting, and there `--force` lifts what Nub froze in CI.
    let npm = "npm@11.0.0";
    let npm_outdated = || {
        let (project, lockfile) = registry.locked_behind("package-lock.json", npm, &["direct"]);
        project.depend(npm, &["direct", "left"]);
        let npmrc = format!("{}frozen-lockfile=true\n", project.read(".npmrc"));
        project.write(".npmrc", &npmrc);
        (project, lockfile)
    };
    let (project, lockfile) = npm_outdated();
    project.nub_outside_ci(&["install"]);
    assert_ne!(project.read("package-lock.json"), lockfile);
    let (project, lockfile) = npm_outdated();
    project.nub(&["install", "--force"]);
    assert_ne!(project.read("package-lock.json"), lockfile);
}

/// A lockfile of its own for each project repeats what the workspace declares, and
/// without a root project those are the only record of it.
#[test]
fn a_workspace_without_a_root_project_has_its_settings_in_each_lockfile() {
    let registry = two_releases_of_each();
    let project = registry.project();
    let settings = "packages: ['packages/*']\nsharedWorkspaceLockfile: false\n\
        autoInstallPeers: false\noverrides:\n  deep: 1.0.0\npatchedDependencies:\n  direct@1.1.0: patches/direct.patch\n";
    project.write("pnpm-workspace.yaml", settings);
    let patch = "--- /dev/null\n+++ b/patched.txt\n@@ -0,0 +1 @@\n+patched\n";
    project.write("patches/direct.patch", patch);
    let publish = |directory: &str| {
        for name in ["a", "b"] {
            let manifest = json!({ "name": name, "version": "1.0.0",
                "dependencies": { "direct": "^1.0.0" },
                "publishConfig": { "directory": directory } });
            let member = project.member(name);
            member.write("package.json", &manifest.to_string());
        }
    };
    publish("dist");
    project.nub(&["install"]);
    let lockfile = project.member("a").read("pnpm-lock.yaml");
    assert!(
        lockfile.contains("path: ../../patches/direct.patch"),
        "{lockfile}"
    );
    for flag in ["--prefer-frozen-lockfile", "--frozen-lockfile"] {
        project.nub(&["install", flag]);
        assert_eq!(project.member("a").read("pnpm-lock.yaml"), lockfile);
    }

    // A member can have settings of its own in pnpm 10.
    let ignored = "ignoredOptionalDependencies:\n  - other\n\npatchedDependencies:";
    let own = lockfile.replace("patchedDependencies:", ignored);
    assert_ne!(own, lockfile);
    project.member("a").write("pnpm-lock.yaml", &own);
    project.nub(&["install", "--frozen-lockfile"]);
    project.member("a").write("pnpm-lock.yaml", &lockfile);

    publish("lib");
    project.nub_fails(&["install", "--frozen-lockfile"]);
    publish("dist");
    project.write("patches/direct.patch", &patch.replace("+patched", "+again"));
    project.nub_fails(&["install", "--frozen-lockfile"]);
    project.write("patches/direct.patch", patch);
    project.write(
        "pnpm-workspace.yaml",
        &settings.replace("deep: 1.0.0", "deep: 1.1.0"),
    );
    project.nub_fails(&["install", "--frozen-lockfile"]);
}

/// A link is left out of the lockfile by the range its catalog has for it.
#[test]
fn a_link_behind_a_catalog_is_left_out_by_the_range_in_the_catalog() {
    let registry = Registry::start(&[]);
    for (range, recorded) in [("workspace:*", true), ("^1.0.0", false)] {
        let app = json!({ "dependencies": { "ui": "catalog:" } });
        let members = [("app", app), ("ui", json!({}))];
        let project = registry.workspace("pnpm@12.30.1", &json!({}), &members);
        project
            .member("ui")
            .write("index.js", "module.exports = 'sibling'");
        project.write(
            "pnpm-workspace.yaml",
            &format!(
                "packages: ['packages/*']\nlinkWorkspacePackages: true\n\
                 excludeLinksFromLockfile: true\ncatalog:\n  ui: {range}\n"
            ),
        );
        project.nub(&["install"]);
        let lockfile = project.read("pnpm-lock.yaml");
        let row = "      ui:\n        specifier: 'catalog:'\n        version: link:../ui\n";
        assert_eq!(lockfile.contains(row), recorded, "{range}:\n{lockfile}");
        std::fs::remove_dir_all(project.member("app").dir.join("node_modules")).unwrap();
        project.nub(&["install", "--frozen-lockfile"]);
        assert_eq!(project.member("app").load("ui"), "sibling", "{range}");
    }
}

/// A folder below a workspace that doesn't list it is a project of its own to npm, Bun,
/// Yarn and pnpm from 11.27.1 and 12.6.0 on: it gets a lockfile and a tree there. The
/// workspace's registry still answers for it. pnpm 10 installs the workspace instead.
#[test]
fn an_unlisted_project_has_an_install_of_its_own() {
    let leaf = |spec, source| Package {
        spec,
        source,
        ..Package::default()
    };
    let registry = Registry::start(&[
        leaf("leaf@1.0.0", "module.exports = 'root'"),
        leaf("leaf@2.0.0", "module.exports = 'x'"),
    ]);
    for (manager, lockfile, alone) in [
        ("npm@11.21.3", "package-lock.json", true),
        ("bun@1.5.0", "bun.lock", true),
        ("pnpm@12.30.1", "pnpm-lock.yaml", true),
        ("pnpm@12.5.1", "pnpm-lock.yaml", false),
        ("pnpm@11.27.1", "pnpm-lock.yaml", true),
        ("pnpm@10.34.4", "pnpm-lock.yaml", false),
        ("nub", "nub.lock", true),
    ] {
        let (root, x) = registry.workspace_around_x(manager);
        root.nub(&["install"]);
        let read = |project: &Project| std::fs::read(project.dir.join(lockfile)).ok();
        let locked = read(&root);
        assert!(
            locked.is_some(),
            "{manager}: the workspace has a {lockfile}"
        );

        if alone {
            let refused = one_line(&x.nub_fails(&["ci"]));
            let why = "x is not one of the projects of the workspace at ";
            assert!(refused.contains(why), "{manager}: {refused}");
            assert!(refused.contains(&format!("commit {lockfile}")), "{refused}");
            assert_eq!(root.load("leaf"), "root", "{manager}: ci leaves it alone");
        }
        x.nub(&["install"]);
        assert_eq!(read(&x).is_some(), alone, "{manager}");
        assert_eq!(
            x.load("leaf"),
            if alone { "x" } else { "root" },
            "{manager}"
        );
        assert_eq!(read(&root), locked, "{manager}: the workspace's lockfile");
        x.nub(&["ci"]);
        assert_eq!(root.load("leaf"), "root", "{manager}");
    }

    // Nub writes no yarn.lock, and Yarn 2 and later refuse the folder themselves.
    for (manager, listed_first) in [("yarn@1.22.22", false), ("yarn@4.12.0", true)] {
        let (_, x) = registry.workspace_around_x(manager);
        let refused = one_line(&x.nub_fails(&["install"]));
        let why = "x is not one of the workspaces of the Yarn project around it, ";
        assert!(refused.contains(why), "{manager}: {refused}");
        assert_eq!(
            refused.contains("want it listed"),
            listed_first,
            "{refused}"
        );
    }

    // The workspace's catalog is for the projects it lists.
    let (root, x) = registry.workspace_around_x("pnpm@12.30.1");
    x.write(
        "package.json",
        r#"{"name": "x", "version": "1.0.0", "dependencies": {"leaf": "catalog:"}}"#,
    );
    let list = |projects: &str| {
        let yaml = format!("packages: [{projects}]\ncatalog: {{ leaf: 2.0.0 }}\n");
        root.write("pnpm-workspace.yaml", &yaml);
    };
    list("packages/*");
    let refused = x.nub_fails(&["install"]);
    assert!(refused.contains("catalog"), "{refused}");
    list("tools/*");
    x.nub(&["install"]);
    assert_eq!(x.load("leaf"), "x");
}

/// Yarn 2 and later take a workspace that another one lists as a part of it, with the
/// projects it lists itself. The others know the root's list alone, so no switch to one
/// leaves a project out.
#[test]
fn a_yarn_4_workspace_holds_the_projects_its_projects_list() {
    let registry = Registry::start(&[
        Package {
            spec: "leaf@1.0.0",
            source: "module.exports = 'leaf'",
            ..Package::default()
        },
        Package {
            spec: "x@1.0.0",
            source: "module.exports = 'published'",
            ..Package::default()
        },
    ]);
    let root = registry.project();
    let block = |header: &str, resolution: &str, dependencies: &str| {
        format!(
            "\n\"{header}\":\n  version: 0.0.0-use.local\n  resolution: \"{resolution}\"\n\
             {dependencies}  languageName: unknown\n  linkType: soft\n"
        )
    };
    let [a, b, x] = [
        "a@workspace:packages/a",
        "b@workspace:packages/b",
        "x@workspace:packages/a/inner/x",
    ];
    let lockfile = [
        "__metadata:\n  version: 8\n  cacheKey: 10c0\n".to_string(),
        block(a, a, ""),
        block(b, b, "  dependencies:\n    x: \"npm:1.0.0\"\n"),
        "\n\"leaf@npm:1.0.0\":\n  version: 1.0.0\n  resolution: \"leaf@npm:1.0.0\"\n  \
         languageName: node\n  linkType: hard\n"
            .to_string(),
        block("root@workspace:.", "root@workspace:.", ""),
        block(
            &format!("x@npm:1.0.0, {x}"),
            x,
            "  dependencies:\n    leaf: \"npm:1.0.0\"\n",
        ),
    ];
    let manifest = r#"{"name": "root", "private": true, "packageManager": "yarn@4.12.0", "workspaces": ["packages/*"]}"#;
    for (file, text) in [
        ("package.json", manifest),
        ("yarn.lock", &lockfile.concat()),
        (".yarnrc.yml", "nodeLinker: node-modules\n"),
        (
            "packages/a/package.json",
            r#"{"name": "a", "version": "1.0.0", "workspaces": ["inner/*"]}"#,
        ),
        (
            "packages/b/package.json",
            r#"{"name": "b", "version": "1.0.0", "dependencies": {"x": "1.0.0"}}"#,
        ),
        (
            "packages/a/inner/x/package.json",
            r#"{"name": "x", "version": "1.0.0", "scripts": {"hi": "echo hi from x"}, "dependencies": {"leaf": "1.0.0"}}"#,
        ),
        (
            "packages/a/inner/x/index.js",
            "module.exports = 'the project, with ' + require('leaf')",
        ),
    ] {
        root.write(file, text);
    }

    for from in [root.member("a"), root.member("a/inner/x")] {
        from.nub(&["ci"]);
        assert_eq!(root.member("b").load("x"), "the project, with leaf");
        std::fs::remove_dir_all(root.dir.join("node_modules")).unwrap();
        std::fs::remove_dir_all(root.dir.join("packages/b/node_modules")).unwrap();
    }
    root.nub(&["install"]);
    assert_eq!(root.member("b").load("x"), "the project, with leaf");
    let ran = root.nub(&["-r", "run", "hi"]);
    assert!(ran.contains("hi from x"), "{ran}");

    for target in ["npm@11.0.0", "nub"] {
        let refused = one_line(&root.nub_fails(&["pm", "use", target]));
        let lost = "would leave these projects out: packages/a/inner/x.";
        assert!(refused.contains(lost), "{target}: {refused}");
        assert_eq!(root.read("package.json"), manifest);
    }

    // The lockfile's entry counts for nothing where the version has left the range, or
    // the project isn't listed any more.
    let x = root.read("packages/a/inner/x/package.json");
    let bumped = x.replace(r#""version": "1.0.0""#, r#""version": "2.0.0""#);
    root.write("packages/a/inner/x/package.json", &bumped);
    let refused = root.nub_fails(&["ci"]);
    let missing = "x@1.0.0 is not satisfied by yarn.lock";
    assert!(refused.contains(missing), "{refused}");
    root.write("packages/a/inner/x/package.json", &x);
    root.nub(&["ci"]);
    root.write(
        "packages/a/package.json",
        r#"{"name": "a", "version": "1.0.0"}"#,
    );
    let refused = root.nub_fails(&["ci"]);
    assert!(refused.contains(missing), "{refused}");
}

/// What may be installed and what may run its scripts holds below a workspace, in a
/// project it doesn't list too. Neither a new lockfile nor the package manager's own
/// rule lifts it.
#[test]
fn a_workspaces_safeguards_hold_in_a_project_it_does_not_list() {
    let registry = Registry::start(&[Package {
        spec: "leaf@2.0.0",
        builds: true,
        ..Package::default()
    }]);
    let too_new =
        "allowBuilds: { leaf: true }\nminimumReleaseAge: 52560000\nminimumReleaseAgeStrict: true\n";
    let names_registry = format!(
        "allowBuilds: {{ leaf: true }}\nregistries: {{ default: '{}' }}\n",
        registry.url
    );
    for (manager, yaml, manifest, npmrc, outcome) in [
        ("pnpm@12.30.1", "", json!({}), "", None),
        // Its overrides are for its own dependencies: there is no such leaf to install.
        (
            "pnpm@12.30.1",
            "allowBuilds: { leaf: true }\noverrides: { leaf: 3.0.0 }\n",
            json!({}),
            "",
            Some(true),
        ),
        ("pnpm@12.30.1", too_new, json!({}), "", None),
        (
            "pnpm@12.30.1",
            &names_registry,
            json!({}),
            "registry=http://127.0.0.1:9/\n",
            Some(true),
        ),
        (
            "bun@1.5.0",
            "",
            json!({ "trustedDependencies": ["leaf"] }),
            "",
            Some(true),
        ),
        ("bun@1.5.0", "", json!({}), "", None),
        (
            "nub",
            "",
            json!({ "allowScripts": { "leaf": true } }),
            "",
            Some(true),
        ),
        (
            "nub",
            "",
            json!({ "allowScripts": { "leaf": true } }),
            "ignore-scripts=true\n",
            Some(false),
        ),
        (
            "npm@11.21.3",
            "",
            json!({}),
            "min-release-age=36500\n",
            None,
        ),
    ] {
        let (root, x) = registry.workspace_around_x(manager);
        let row = format!("{manager} {yaml}{manifest}{npmrc}");
        println!("{row}");
        let append = |file: &str, more: &str| {
            let text = std::fs::read_to_string(root.dir.join(file)).unwrap();
            root.write(file, &format!("{text}{more}"));
        };
        append(".npmrc", npmrc);
        if !yaml.is_empty() {
            append("pnpm-workspace.yaml", yaml);
        }
        let mut whole: Map<String, Value> =
            serde_json::from_slice(&std::fs::read(root.dir.join("package.json")).unwrap()).unwrap();
        whole.remove("dependencies");
        whole.extend(manifest.as_object().unwrap().clone());
        root.write("package.json", &Value::Object(whole).to_string());

        let Some(builds) = outcome else {
            let refused = x.nub_fails(&["install"]);
            assert!(refused.contains("leaf"), "{row}: {refused}");
            assert!(!x.dir.join("node_modules/leaf/built").exists(), "{row}");
            continue;
        };
        x.nub(&["install"]);
        let built = x.dir.join("node_modules/leaf/built").exists();
        assert_eq!(built, builds, "{row}");
        assert!(!x.dir.join("pnpm-workspace.yaml").exists(), "{row}");
    }
}

/// pnpm 11 and 12 save a build approval, a release-age exception and a catalog in a
/// `pnpm-workspace.yaml`. The first one that a project gets of its own takes nothing
/// away from it: the registry is only named in the workspace's `.npmrc` here.
#[test]
fn a_workspaces_safeguards_outlast_a_yaml_of_the_projects_own() {
    let registry = Registry::start(&[Package {
        spec: "leaf@2.0.0",
        builds: true,
        ..Package::default()
    }]);
    let age = "minimumReleaseAge: 52560000\nminimumReleaseAgeStrict";
    for manager in ["pnpm@12.30.1", "pnpm@11.29.1"] {
        let (root, x) = registry.workspace_around_x(manager);
        let policy = |more: &str| {
            root.write(
                "pnpm-workspace.yaml",
                &format!("packages: [packages/*]\n{more}"),
            );
        };
        let install = || {
            let _ = std::fs::remove_dir_all(x.dir.join("node_modules"));
            let _ = std::fs::remove_file(x.dir.join("pnpm-lock.yaml"));
            x.run(&["install"])
        };
        let own = || std::fs::read_to_string(x.dir.join("pnpm-workspace.yaml")).unwrap();
        let built = || x.dir.join("node_modules/leaf/built").exists();

        assert!(!install().status.success() && !built(), "{manager}");
        x.nub(&["approve-builds", "--all"]);
        assert!(built() && own().contains("leaf: true"), "{manager}");
        // The workspace's pnpm is still x's: it checks the age of a locked version, and
        // keeps a setting in the yaml.
        policy(&format!("{age}: true\n"));
        let _ = std::fs::remove_dir_all(x.dir.join("node_modules"));
        let refused = x.nub_fails(&["install", "--frozen-lockfile"]);
        assert!(refused.contains("leaf"), "{manager}: {refused}");
        x.nub(&["config", "set", "autoInstallPeers", "false"]);
        assert!(own().contains("autoInstallPeers"), "{manager}: {}", own());
        policy(&format!("{age}: false\n"));
        assert!(install().status.success() && built(), "{manager}");
        assert!(own().contains("leaf@2.0.0"), "{manager}: {}", own());
        x.nub(&["add", "--save-catalog", "leaf@2.0.0"]);
        assert!(own().contains("catalog"), "{manager}: {}", own());
        assert_eq!(
            root.read("pnpm-workspace.yaml"),
            format!("packages: [packages/*]\n{age}: false\n")
        );

        // Its own exception holds; without it the workspace's policy does.
        policy(&format!("{age}: true\n"));
        assert!(install().status.success(), "{manager}");
        x.write("pnpm-workspace.yaml", "allowBuilds: { leaf: true }\n");
        x.write(
            "package.json",
            r#"{"name": "x", "version": "1.0.0", "dependencies": {"leaf": "2.0.0"}}"#,
        );
        let refused = install();
        let told = String::from_utf8_lossy(&refused.stderr);
        assert!(!refused.status.success(), "{manager}: {told}");
        assert!(told.contains("leaf"), "{manager}: {told}");
    }
}

/// A `pnpm-workspace.yaml` left behind in an npm workspace still marks its root for a
/// project below that declares pnpm 10, which belongs to every workspace above it.
#[test]
fn ci_installs_the_project_whose_packages_it_removed() {
    let leaf = |spec| Package {
        spec,
        source: "module.exports = require('./package.json').version",
        ..Package::default()
    };
    let registry = Registry::start(&[leaf("leaf@1.0.0"), leaf("leaf@2.0.0")]);
    let (root, x) = registry.workspace_around_x("npm@11.21.3");
    let lock = |kind, spec| registry.lockfile(kind, &[spec], &[spec]);
    root.nub(&["install"]);
    root.write("pnpm-workspace.yaml", "packages: [packages/*]\n");
    x.write(
        "package.json",
        r#"{"name": "x", "packageManager": "pnpm@10.34.4", "dependencies": {"leaf": "2.0.0"}}"#,
    );
    x.write("pnpm-lock.yaml", &lock(LockfileKind::Pnpm, "leaf@2.0.0"));
    x.run(&["ci"]);
    assert_eq!(root.load("leaf"), "1.0.0");
}

/// A workspace keeps its registry in a file that outranks every `.npmrc` of its own. It
/// reaches a project the workspace doesn't list, but not past that project's `.npmrc`.
#[test]
fn an_unlisted_project_names_a_registry_of_its_own() {
    let registry = Registry::start(&[Package {
        spec: "leaf@2.0.0",
        ..Package::default()
    }]);
    let dead = "http://127.0.0.1:9/";
    let yaml =
        format!("packages: [packages/*]\nfetchRetries: 0\nregistries: {{ default: '{dead}' }}\n");
    let bunfig = format!("[install]\nregistry = '{dead}'\n");
    for (manager, file, text) in [
        ("pnpm@12.30.1", "pnpm-workspace.yaml", yaml),
        ("bun@1.5.0", "bunfig.toml", bunfig),
    ] {
        let (root, x) = registry.workspace_around_x(manager);
        root.write(file, &text);
        let refused = x.nub_fails(&["install"]);
        assert!(refused.contains(dead), "{file}: {refused}");
        x.write(".npmrc", &format!("registry={}\n", registry.url));
        x.nub(&["install"]);
    }
}

/// Only package-manager commands take the folder for a project of its own. A script run
/// there still gets the workspace's commands, `nub.jsonc` and Node, and its own `.env`.
#[test]
fn a_script_in_an_unlisted_project_still_runs_in_its_workspace() {
    let registry = Registry::start(&[
        Package {
            spec: "leaf@1.0.0",
            bin: &["leaf"],
            source: "console.log(process.env.FROM_ENV, process.noDeprecation)",
            ..Package::default()
        },
        Package {
            spec: "leaf@2.0.0",
            ..Package::default()
        },
    ]);
    let (root, x) = registry.workspace_around_x("npm@11.21.3");
    root.write(".env", "FROM_ENV=workspace\n");
    x.write(".env", "FROM_ENV=x\n");
    root.write("nub.jsonc", r#"{ "nodeOptions": ["--no-deprecation"] }"#);
    root.nub(&["install"]);
    x.write(
        "package.json",
        r#"{"name": "x", "version": "1.0.0", "scripts": {"tool": "leaf"}}"#,
    );
    assert_eq!(x.nub(&["run", "tool"]).lines().last(), Some("x true"));

    // No mirror has this one, so the failure names what was looked for.
    root.write(".node-version", "24.99.99\n");
    let out = x
        .command(&["run", "tool"])
        .env("NODEJS_ORG_MIRROR", &registry.url)
        .output()
        .unwrap();
    let said = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success() && said.contains("24.99.99"), "{said}");

    // pnpm's own script settings are in its workspace yaml.
    let (root, x) = registry.workspace_around_x("pnpm@12.30.1");
    let yaml = "packages: [packages/*]\nnodeOptions: --no-deprecation\n";
    root.write("pnpm-workspace.yaml", yaml);
    let scripts = r#"{"name": "x", "scripts": {"tool": "node -p process.noDeprecation"}}"#;
    x.write("package.json", scripts);
    assert_eq!(x.nub(&["run", "tool"]).lines().last(), Some("true"));
}

/// The package manager of an unlisted project is the workspace's until the project
/// names its own, which `nub pm use` writes there.
#[test]
fn a_switch_in_an_unlisted_project_stays_there() {
    let registry = Registry::start(&[
        Package {
            spec: "leaf@2.0.0",
            source: "module.exports = 'x'",
            ..Package::default()
        },
        Package {
            spec: "bun@1.5.0",
            runs: true,
            ..Package::default()
        },
    ]);
    let (root, x) = registry.workspace_around_x("npm@11.21.3");
    let before = std::fs::read(root.dir.join("package.json")).unwrap();
    x.nub(&["install"]);
    x.nub(&["pm", "use", "bun@1.5.0"]);
    assert!(x.dir.join("bun.lock").exists() && !x.dir.join("package-lock.json").exists());
    let manifest = std::fs::read_to_string(x.dir.join("package.json")).unwrap();
    assert!(manifest.contains("bun@1.5.0"), "{manifest}");
    assert_eq!(
        std::fs::read(root.dir.join("package.json")).unwrap(),
        before
    );
    x.nub(&["install", "--frozen-lockfile"]);
    assert_eq!(x.load("leaf"), "x");
}

/// npm, pnpm, Yarn and Bun read past a byte order mark at the start of any
/// `package.json`, and write the file back without one when they edit it.
#[test]
fn a_byte_order_mark_is_no_part_of_a_package_json() {
    let registry = Registry::start(&[
        Package {
            spec: "dep@1.0.0",
            dependencies: &["other@1.0.0"],
            source: "module.exports = 'dep with ' + require('other');",
            runs: true,
            marked: true,
            ..Default::default()
        },
        Package {
            spec: "other@1.0.0",
            source: "module.exports = 'other';",
            ..Default::default()
        },
    ]);
    let lockfiles = [
        "package-lock.json",
        "pnpm-lock.yaml",
        "bun.lock",
        "nub.lock",
    ];
    for (manager, lockfile) in [
        ("npm@11.0.0", lockfiles[0]),
        ("pnpm@11.0.0", lockfiles[1]),
        ("bun@1.3.0", lockfiles[2]),
        ("", lockfiles[3]),
    ] {
        let uses = json!({ "dependencies": { "dep": "1.0.0", "local": "file:./local" } });
        let member = json!({ "dependencies": { "dep": "1.0.0" } });
        let project = registry.workspace(manager, &uses, &[("member", member)]);
        let local = json!({ "name": "local", "version": "1.0.0", "bin": "index.js",
            "dependencies": { "other": "1.0.0" } });
        project.write("local/package.json", &marked(&local.to_string()));
        project.write("local/index.js", "module.exports = require('other');");
        let manifest = marked(&project.read("package.json"));
        project.write("package.json", &manifest);
        let member = "packages/member/package.json";
        project.write(member, &marked(&project.read(member)));

        project.nub(&["install"]);
        let written = lockfiles.map(|file| project.dir.join(file).exists());
        assert_eq!(written, lockfiles.map(|file| file == lockfile), "{manager}");
        if !manager.is_empty() {
            assert_eq!(project.read("package.json"), manifest, "{manager}");
        }
        assert_eq!(project.load("dep"), "dep with other", "{manager}");
        assert_eq!(project.load("local"), "other", "{manager}");
        assert_eq!(project.commands(), ["dep", "local"], "{manager}");
        assert_eq!(
            project.member("member").load("dep"),
            "dep with other",
            "{manager}"
        );

        for args in [
            &["add", "-w", "other@1.0.0"][..],
            &["remove", "-w", "other"],
            &["pkg", "set", "description=x"],
            &["version", "patch", "--no-git-tag-version"],
        ] {
            let text = project.read("package.json").replace('\u{feff}', "");
            project.write("package.json", &marked(&text));
            project.nub(args);
            let edited = project.read("package.json");
            let edited = serde_json::from_str::<Value>(&edited)
                .unwrap_or_else(|e| panic!("{manager} {args:?} wrote {edited:?}: {e}"));
            assert_eq!(edited["name"], "app", "{manager} {args:?}");
        }
        let edited: Value = serde_json::from_str(&project.read("package.json")).unwrap();
        assert_eq!(edited["version"], "1.0.1", "{manager}");
        assert_eq!(edited["description"], "x", "{manager}");
        assert_eq!(edited["dependencies"], uses["dependencies"], "{manager}");
    }
}

/// A `package.json` that is no JSON says nothing about the project's package manager,
/// and so nothing about which lockfile to write.
#[test]
fn an_install_with_a_broken_package_json_writes_no_lockfile() {
    let registry = two_releases_of_each();
    for manager in ["npm@11.0.0", "pnpm@11.0.0"] {
        let project = registry.project();
        project.depend(manager, &["direct"]);
        let broken = project.read("package.json").replace('}', ",}");
        project.write("package.json", &broken);
        for args in [&["install"][..], &["add", "left"]] {
            let stderr = project.nub_fails(args);
            assert!(
                stderr.contains("package.json"),
                "{manager} {args:?}: {stderr}"
            );
        }
        assert_eq!(project.read("package.json"), broken, "{manager}");
        for file in ["nub.lock", "package-lock.json", "pnpm-lock.yaml"] {
            assert!(!project.dir.join(file).exists(), "{manager} wrote {file}");
        }
    }
}

/// npm takes registry.npmjs.org in a lockfile, or the host `replace-registry-host`
/// names, for the configured registry, so a lockfile written against one installs from
/// a mirror. pnpm downloads from the address its lockfile records.
#[test]
fn an_npm_project_downloads_from_its_registry_what_the_lockfile_has_on_another() {
    let specs = ["added@1.0.0", "locked@1.0.0"];
    let registry = Registry::start(&specs.map(|spec| Package {
        spec,
        source: "module.exports = 'found'",
        ..Default::default()
    }));
    let locked = ["locked@1.0.0"];
    let project = |home: &str, npmrc: &str, dependencies: &[&str]| {
        let project = Project {
            home: registry.root.join(home),
            ..registry.project()
        };
        let manifest =
            json!({ "name": "app", "version": "1.0.0", "dependencies": ranges(dependencies) });
        project.write("package.json", &manifest.to_string());
        let npmrc = project.read(".npmrc") + npmrc;
        project.write(".npmrc", &npmrc);
        project
    };
    let (npmjs, old) = ("https://registry.npmjs.org/", "https://old.invalid/");
    let replaced = "replace-registry-host=old.invalid\n";
    let npm = |host| {
        registry
            .lockfile(LockfileKind::Npm, &locked, &locked)
            .replace(&registry.url, host)
    };
    for (home, npmrc, host) in [("npmjs", "", npmjs), ("named", replaced, old)] {
        let lockfile = npm(host);
        let frozen = project(home, npmrc, &locked);
        frozen.write("package-lock.json", &lockfile);
        frozen.nub(&["install", "--frozen-lockfile"]);
        assert_eq!(frozen.load("locked"), "found", "{home}");
        assert_eq!(frozen.read("package-lock.json"), lockfile, "{home}");

        let resolved = project(&format!("{home}-resolved"), npmrc, &specs);
        resolved.write("package-lock.json", &lockfile);
        resolved.nub(&["install", "--no-frozen-lockfile"]);
        assert_eq!(resolved.load("locked"), "found", "{home}");
        let kept = format!("{host}locked/-/locked-1.0.0.tgz");
        assert!(resolved.read("package-lock.json").contains(&kept), "{home}");

        let unhashed = project(&format!("{home}-unhashed"), npmrc, &locked);
        let integrity = format!(r#""integrity":"{}","#, registry.integrity["locked@1.0.0"]);
        assert!(lockfile.contains(&integrity), "{lockfile}");
        unhashed.write("package-lock.json", &lockfile.replace(&integrity, ""));
        unhashed.nub(&["install", "--frozen-lockfile"]);
        assert_eq!(unhashed.load("locked"), "found", "{home}");
    }

    let other = project("other", "", &locked);
    other.write("package-lock.json", &npm(old));
    let error = other.nub_fails(&["install", "--frozen-lockfile"]);
    assert!(error.contains("old.invalid"), "{error}");

    let pnpm = project("pnpm", replaced, &locked);
    let integrity = &registry.integrity["locked@1.0.0"];
    let recorded = format!("{integrity}, tarball: {old}locked/-/locked-1.0.0.tgz");
    let lockfile = registry.lockfile(LockfileKind::Pnpm, &locked, &locked);
    pnpm.write("pnpm-lock.yaml", &lockfile.replace(integrity, &recorded));
    let error = pnpm.nub_fails(&["install", "--frozen-lockfile"]);
    assert!(error.contains("old.invalid"), "{error}");
}

/// npm 6 writes where a package comes from in place of its version, unless that is the
/// registry, and npm 7 and later read it so. The registry has no such version.
#[test]
fn an_npm_6_lockfile_installs_what_is_not_from_the_registry() {
    let registry = Registry::start(&[
        Package {
            spec: "leaf@1.0.0",
            source: "module.exports = 'leaf 1'",
            ..Default::default()
        },
        Package {
            spec: "leaf@2.0.0",
            source: "module.exports = 'leaf 2'",
            ..Default::default()
        },
        Package {
            spec: "branch@1.0.0",
            source: "module.exports = 'branch, ' + require('leaf')",
            dependencies: &["leaf@1.0.0"],
            ..Default::default()
        },
        Package {
            spec: "packed@1.0.0",
            source: "module.exports = 'packed, ' + require('leaf')",
            dependencies: &["leaf@1.0.0"],
            ..Default::default()
        },
        Package {
            spec: "added@1.0.0",
            ..Default::default()
        },
    ]);
    let package = |name: &str, dependency: &str| {
        let source = format!("module.exports = '{name}, ' + require('{dependency}')");
        let manifest = json!({
            "name": name, "version": "3.0.0", "dependencies": { dependency: "1.0.0" },
        });
        (manifest.to_string(), source)
    };
    let (manifest, source) = package("cloned", "leaf");
    let cloned = registry.repository(
        "cloned",
        &[("package.json", &manifest), ("index.js", &source)],
    );
    let gitconfig = registry.root.join("gitconfig");
    let commit = git(&registry.root.join("cloned"), &gitconfig, "rev-parse HEAD");

    let project = registry.project();
    let (manifest, source) = package("folder", "branch");
    std::fs::create_dir_all(project.dir.join("folder")).unwrap();
    project.write("folder/package.json", &manifest);
    project.write("folder/index.js", &source);
    let archive = |spec: &str| {
        let (name, version) = split(spec);
        format!("{}{name}/-/{name}-{version}.tgz", registry.url)
    };
    let packed = archive("packed@1.0.0");
    let specs = json!({
        "cloned": cloned, "folder": "file:folder", "leaf": "2.0.0", "other": "npm:leaf@1.0.0",
        "packed": packed,
    });
    let manifest = json!({ "name": "app", "version": "1.0.0", "dependencies": specs });
    project.write("package.json", &manifest.to_string());

    let published = |version: &str, spec: &str| {
        json!({
            "version": version, "resolved": archive(spec),
            "integrity": registry.integrity[spec],
        })
    };
    let leaf_1 = published("1.0.0", "leaf@1.0.0");
    let requires = json!({ "leaf": "1.0.0" });
    let mut branch = published("1.0.0", "branch@1.0.0");
    branch["requires"] = requires.clone();
    let lockfile = json!({
        "name": "app", "version": "1.0.0", "lockfileVersion": 1, "requires": true,
        "dependencies": {
            "cloned": {
                "version": format!("{cloned}#{commit}"), "from": cloned,
                "requires": requires, "dependencies": { "leaf": leaf_1 },
            },
            "folder": {
                "version": "file:folder", "requires": { "branch": "1.0.0" },
                "dependencies": { "branch": branch, "leaf": leaf_1 },
            },
            "leaf": published("2.0.0", "leaf@2.0.0"),
            "other": published("npm:leaf@1.0.0", "leaf@1.0.0"),
            "packed": {
                "version": packed, "integrity": registry.integrity["packed@1.0.0"],
                "requires": requires, "dependencies": { "leaf": leaf_1 },
            },
        },
    })
    .to_string();
    let loads = |after: &str| {
        for (name, loaded) in [
            ("cloned", "cloned, leaf 1"),
            ("folder", "folder, branch, leaf 1"),
            ("leaf", "leaf 2"),
            ("other", "leaf 1"),
            ("packed", "packed, leaf 1"),
        ] {
            assert_eq!(project.load(name), loaded, "{after}");
        }
    };
    project.write("package-lock.json", &lockfile);
    for args in [&["install", "--frozen-lockfile"][..], &["install"]] {
        project.nub(args);
        loads(&args.join(" "));
        assert_eq!(project.read("package-lock.json"), lockfile, "{args:?}");
        std::fs::remove_dir_all(project.dir.join("node_modules")).unwrap();
    }
    project.nub_outside_ci(&["add", "added@1.0.0"]);
    loads("add");
    let written = project.read("package-lock.json");
    let written: Value = serde_json::from_str(&written).unwrap();
    assert_eq!(written["lockfileVersion"], 3);
    std::fs::remove_dir_all(project.dir.join("node_modules")).unwrap();
    project.nub(&["install", "--frozen-lockfile"]);
    loads("a frozen install after it");
}

/// `published` early in 2020 or at the start of 2021. [`SUMMER_2020`] is between them.
fn releases(old: &[&'static str], new: &[&'static str]) -> Vec<Package> {
    let new = new.iter().map(|spec| (*spec, "2021-01-01T00:00:00.000Z"));
    let all = old.iter().map(|spec| (*spec, "")).chain(new);
    all.map(|(spec, published)| Package {
        spec,
        published,
        ..Default::default()
    })
    .collect()
}

const SUMMER_2020: &str = "before=2020-06-01\n";

fn minutes_since_summer_2020() -> u64 {
    let summer = std::time::SystemTime::UNIX_EPOCH + Duration::from_secs(1_590_969_600);
    summer.elapsed().unwrap().as_secs() / 60
}

/// npm's `before`, `min-release-age` and `min-release-age-exclude` hold in an npm project
/// and nowhere else. Measured on npm 11.20 and 12.2.
#[test]
fn an_npm_project_has_npms_limit_on_the_age_of_a_release() {
    let mut packages = releases(
        &["leaf@1.0.0", "other@1.0.0"],
        &["leaf@1.1.0", "other@1.1.0"],
    );
    packages[1].dependencies = &["leaf@^1.0.0"];
    packages[3].dependencies = &["leaf@^1.0.0"];
    let registry = Registry::start(&packages);
    let project = |home: &str, manager: &str, npmrc: &str, user: &str| {
        let project = registry.project_at_home(home);
        let manifest = json!({ "name": "app", "version": "1.0.0", "packageManager": manager,
            "dependencies": { "other": "^1.0.0" } });
        project.write("package.json", &manifest.to_string());
        let npmrc = project.read(".npmrc") + npmrc;
        project.write(".npmrc", &npmrc);
        std::fs::write(project.home.join(".npmrc"), user).unwrap();
        project
    };
    let versions = |project: &Project| {
        let other = found_from(&project.dir, "other");
        let leaf = found_from(&other, "leaf");
        [version_at(&other), version_at(&leaf)]
    };
    let (old, new) = (["1.0.0"; 2], ["1.1.0"; 2]);
    let ages = "min-release-age=36500\nmin-release-age-exclude=other";
    let excluded = format!("{ages},l*\n");
    let npm = "npm@11.20.0";
    let resolve = &["install", "--no-frozen-lockfile"];
    for (home, manager, npmrc, user, expected) in [
        ("none", npm, "", "", new),
        ("before", npm, SUMMER_2020, "", old),
        ("user", npm, "", SUMMER_2020, old),
        ("null", npm, "before=null\n", SUMMER_2020, new),
        ("excluded", npm, &excluded, "", new),
        ("pnpm", "pnpm@11.29.1", SUMMER_2020, "", new),
        ("bun", "bun@1.4.0", SUMMER_2020, "", new),
    ] {
        let project = project(home, manager, npmrc, user);
        project.nub(resolve);
        assert_eq!(versions(&project), expected, "{home}");
    }
    for (home, npmrc, error) in [
        ("age", format!("{ages}\n"), "36500 day(s)"),
        ("unit", "min-release-age=7d\n".into(), "min-release-age=7d"),
        ("word", "before=yesterday\n".into(), "before=yesterday"),
    ] {
        let stderr = project(home, npm, &npmrc, "").nub_fails(resolve);
        assert!(one_line(&stderr).contains(error), "{home}: {stderr}");
    }

    // npm holds a version it picks to the limit, never one the lockfile has.
    let own = format!("minimumReleaseAge={}\n", minutes_since_summer_2020());
    for (home, npmrc, args, expected) in [
        ("own", own.as_str(), &["install"][..], new),
        ("changed", SUMMER_2020, &["install"], new),
        ("resolved", SUMMER_2020, resolve, new),
        ("deduped", SUMMER_2020, &["dedupe"], new),
        ("one", SUMMER_2020, &["update", "other"], new),
        ("all", SUMMER_2020, &["update"], old),
    ] {
        let project = project(home, npm, "", "");
        project.nub(resolve);
        project.write(".npmrc", &(project.read(".npmrc") + npmrc));
        project.nub_outside_ci(args);
        assert_eq!(versions(&project), expected, "{home}");
    }
}

impl Registry {
    /// A repository with the package `tool`, and the address of the archive of `ui`.
    fn outside_sources(&self) -> (String, String) {
        let manifest = r#"{"name":"tool","version":"1.0.0"}"#;
        let git = self.repository("tool", &[("package.json", manifest)]);
        (git, format!("{}ui/-/ui-1.0.0.tgz", self.url))
    }
}

/// npm 12 takes nothing from git or a URL unless `allow-git` and `allow-remote` say so, and
/// npm 11 reads them too. Nub decides alike with a lockfile and without one. Measured on
/// npm 11.21 and 12.2.
#[test]
fn an_npm_project_takes_from_git_and_a_url_what_its_npm_takes() {
    let registry = Registry::start(&[
        Package {
            spec: "needs-ui@1.0.0",
            dependencies: &["ui@1.0.0"],
            ..Default::default()
        },
        Package {
            spec: "ui@1.0.0",
            ..Default::default()
        },
    ]);
    let (git, url) = registry.outside_sources();
    let both = |value: &str| match value {
        "" => String::new(),
        value => format!("allow-git={value}\nallow-remote={value}\n"),
    };
    // An override gives `needs-ui` its archive, which is the project's too in `$ui`.
    let shared = json!({ "dependencies": { "needs-ui": "1.0.0", "ui": url },
        "overrides": { "ui": "$ui" } });
    for (refuses, package, is_own, manifest) in [
        (
            "allow-git",
            "tool",
            true,
            json!({ "dependencies": { "tool": git } }),
        ),
        (
            "allow-remote",
            "ui",
            true,
            json!({ "devDependencies": { "ui": url } }),
        ),
        (
            "allow-remote",
            "ui",
            false,
            json!({ "dependencies": { "needs-ui": "1.0.0" }, "overrides": { "ui": url } }),
        ),
        ("allow-remote", "ui", true, shared),
    ] {
        let project = registry.project();
        let npmrc = project.read(".npmrc");
        let declare = |npm: &str, value: &str| {
            let mut manifest = manifest.clone();
            manifest["name"] = "app".into();
            manifest["devEngines"] = json!({ "packageManager": { "name": "npm", "version": npm } });
            project.write("package.json", &manifest.to_string());
            project.write(".npmrc", &(npmrc.clone() + &both(value)));
            let _ = std::fs::remove_dir_all(project.dir.join("node_modules"));
        };
        declare("12.2.3", "all");
        project.nub(&["install", "--no-frozen-lockfile"]);
        let lockfile = project.read("package-lock.json");
        for (npm, value, installs) in [
            ("12.2.3", "", false),
            ("12.2.3", "root", is_own),
            ("12.2.3", "all", true),
            ("^12.1.0 || ^13.0.0", "", false),
            (">=11.0.0", "", true),
            ("11.21.3", "", true),
            ("11.21.3", "root", is_own),
            ("11.21.3", "none", false),
        ] {
            for locked in [true, false] {
                let case = format!("{package}, npm {npm}, `{value}`, locked: {locked}");
                declare(npm, value);
                project.write("package-lock.json", &lockfile);
                if !locked {
                    std::fs::remove_file(project.dir.join("package-lock.json")).unwrap();
                }
                let out = project.run(&["install"]);
                let stderr = one_line(&String::from_utf8_lossy(&out.stderr));
                assert_eq!(out.status.success(), installs, "{case}: {stderr}");
                if !installs {
                    assert!(
                        stderr.contains("ERR_NUB_SOURCE_NOT_ALLOWED"),
                        "{case}: {stderr}"
                    );
                    let allowed = if is_own { "root" } else { "all" };
                    let advice = format!("`nub config set {refuses} {allowed}`");
                    assert!(stderr.contains(&advice), "{case}: {stderr}");
                }
            }
        }
    }
}

/// npm leaves out what is optional, and never fetches a development dependency that it
/// doesn't install. `add` writes nothing it can't install.
#[test]
fn what_an_npm_project_does_not_take_is_left_out_where_it_can_be() {
    let registry = Registry::start(&[
        Package {
            spec: "needs-ui@1.0.0",
            dependencies: &["ui@1.0.0"],
            ..Default::default()
        },
        Package {
            spec: "ui@1.0.0",
            ..Default::default()
        },
    ]);
    let (git, url) = registry.outside_sources();
    let project = |manager: &str, field: &str| {
        let project = registry.project();
        let manifest = json!({ "name": "app", "packageManager": manager,
            field: { "tool": git, "ui": "1.0.0" } });
        project.write("package.json", &manifest.to_string());
        project
    };
    let has_tool = |project: &Project| project.dir.join("node_modules/tool").exists();

    let optional = project("npm@12.2.3", "optionalDependencies");
    let install = &["install", "--no-frozen-lockfile"];
    optional.nub(install);
    assert!(!has_tool(&optional));
    // That lockfile lacks it, which `npm ci` refuses.
    optional.nub(&["ci"]);
    assert!(!has_tool(&optional));
    let allow = |value| {
        let mut command = optional.command(&["install"]);
        command
            .env("CI", "false")
            .env("npm_config_allow_git", value);
        let out = command.output().unwrap();
        assert!(out.status.success(), "{value:?}: {out:?}");
    };
    allow("");
    assert!(!has_tool(&optional));
    allow("root");
    assert!(has_tool(&optional));
    let locked = optional.read("package-lock.json");
    assert!(locked.contains("node_modules/tool"), "{locked}");
    let fetched = optional.run(&["fetch"]);
    let stderr = String::from_utf8_lossy(&fetched.stderr);
    assert!(stderr.contains("Fetching 1 of 2 packages"), "{stderr}");
    optional.nub(&["ci"]);
    assert!(!has_tool(&optional));
    // Neither the project nor its lockfile changed since.
    allow("root");
    assert!(has_tool(&optional));

    // An optional package goes with what it needs.
    let branch = registry.project();
    for (npm, installs) in [("npm@11.21.3", true), ("npm@12.2.3", false)] {
        let manifest = json!({ "name": "app", "packageManager": npm,
            "optionalDependencies": { "needs-ui": "1.0.0" }, "overrides": { "ui": url } });
        branch.write("package.json", &manifest.to_string());
        if installs {
            branch.nub(install);
        }
        branch.nub(&["ci"]);
        let installed = branch.dir.join("node_modules/needs-ui").exists();
        assert_eq!(installed, installs, "{npm}");
    }

    let development = project("npm@11.21.3", "devDependencies");
    development.nub(install);
    let manifest = development.read("package.json");
    development.write("package.json", &manifest.replace("11.21.3", "12.2.3"));
    for command in ["ci", "fetch"] {
        development.nub(&[command, "--prod"]);
        let stderr = development.nub_fails(&[command]);
        assert!(stderr.contains("ERR_NUB_SOURCE_NOT_ALLOWED"), "{stderr}");
    }
    development.nub(&["config", "set", "allow-git", "root"]);
    development.nub(&["ci"]);
    assert!(has_tool(&development));

    // Not even the name in the archive is read.
    registry.asked.lock().unwrap().clear();
    for source in [&git, &url, &format!("named@{url}")] {
        let before = development.read("package.json");
        development.write(".npmrc", &(optional.read(".npmrc") + "allow-git=none\n"));
        let stderr = development.nub_fails(&["add", source]);
        assert!(stderr.contains("ERR_NUB_SOURCE_NOT_ALLOWED"), "{stderr}");
        assert_eq!(development.read("package.json"), before);
    }
    let asked = registry.asked.lock().unwrap().join(" ");
    assert!(!asked.contains("ui-1.0.0.tgz"), "{asked}");
    development.write(".npmrc", &(optional.read(".npmrc") + "allow-git=yes\n"));
    let stderr = one_line(&development.nub_fails(&["ci"]));
    assert!(stderr.contains("`allow-git=yes`"), "{stderr}");

    // They are npm's, and nobody else reads them.
    for manager in ["pnpm@11.29.1", "bun@1.4.0", "nub@0.12.0"] {
        let other = project(manager, "dependencies");
        other.write(".npmrc", &(other.read(".npmrc") + "allow-git=none\n"));
        other.nub(install);
        assert!(has_tool(&other), "{manager}");
    }
}

/// What a tag stands for while its version is too new, see `aube_util::TagStandIn`.
#[test]
fn a_tag_that_is_too_new_stands_for_what_the_projects_manager_takes() {
    let old =
        ["1.0.0", "1.1.0", "1.5.0", "2.0.0-beta.1"].map(|v| format!("lib@{v}").leak() as &str);
    let mut packages = releases(&old, &["lib@2.0.0"]);
    packages[1].tag = "latest";
    packages[4].tag = "next";
    packages.extend(releases(&["new@1.1.0", "new@2.0.0-beta.1"], &["new@2.0.0"]));
    let registry = Registry::start(&packages);
    let limit = format!("--minimum-release-age={}m", minutes_since_summer_2020());
    for (manager, next, latest) in [
        ("npm@11.20.0", Some("^1.1.0"), "^1.1.0"),
        ("pnpm@10.34.10", None, "^1.1.0"),
        ("pnpm@11.28.2", None, "^1.1.0"),
        ("pnpm@11.29.1", Some("2.0.0-beta.1"), "2.0.0-beta.1"),
        ("bun@1.4.0", Some("^1.5.0"), "^1.1.0"),
        ("nub@0.12.0", Some("^1.5.0"), "^1.1.0"),
        ("", Some("^1.5.0"), "^1.1.0"),
    ] {
        for (package, saved) in [("lib@next", next), ("new", Some(latest))] {
            let project = registry.project();
            let mut manifest = json!({ "name": "app", "version": "1.0.0" });
            if !manager.is_empty() {
                manifest["packageManager"] = manager.into();
            }
            project.write("package.json", &manifest.to_string());
            let args = ["add", package, &limit];
            let case = format!("{manager}, {package}");
            let Some(saved) = saved else {
                let error = project.nub_fails(&args);
                assert!(
                    error.contains("NO_MATURE_MATCHING_VERSION"),
                    "{case}: {error}"
                );
                continue;
            };
            project.nub(&args);
            let manifest: Value = serde_json::from_str(&project.read("package.json")).unwrap();
            let name = package.trim_end_matches("@next");
            assert_eq!(manifest["dependencies"], json!({ name: saved }), "{case}");
            assert_eq!(
                version_at(&found_from(&project.dir, name)),
                saved.trim_start_matches('^'),
                "{case}"
            );
        }
    }
}

/// pnpm before 12 updates a git dependency that is added again, also where a catalog has it.
#[test]
fn a_git_dependency_of_a_catalog_is_fetched_anew_when_it_is_added_again() {
    let registry = Registry::start(&[]);
    let manifest = r#"{ "name": "lib", "version": "1.0.0" }"#;
    let files = [
        ("package.json", manifest),
        ("index.js", "module.exports = 'old'"),
    ];
    for (pnpm, expected) in [("11.29.1", "new"), ("12.30.1", "old")] {
        let url = registry.repository(&format!("lib-{pnpm}"), &files);
        let project = registry.project_at_home(pnpm);
        let manifest = json!({ "name": "app", "packageManager": format!("pnpm@{pnpm}"),
            "dependencies": { "lib": "catalog:" } });
        project.write("package.json", &manifest.to_string());
        let yaml = format!("catalogMode: prefer\ncatalog:\n  lib: {url}\n");
        project.write("pnpm-workspace.yaml", &yaml);
        project.nub(&["install", "--no-frozen-lockfile"]);
        assert_eq!(project.load("lib"), "old", "{pnpm}");

        let repo = registry.root.join(format!("lib-{pnpm}"));
        std::fs::write(repo.join("index.js"), "module.exports = 'new'").unwrap();
        git(&repo, &registry.root.join("gitconfig"), "commit -qam new");
        project.nub(&["install", "--no-frozen-lockfile"]);
        assert_eq!(project.load("lib"), "old", "{pnpm}");
        project.nub(&["add", &format!("lib@{url}")]);
        assert_eq!(project.load("lib"), expected, "{pnpm}");
        assert_eq!(project.read("pnpm-workspace.yaml"), yaml, "{pnpm}");
        let manifest: Value = serde_json::from_str(&project.read("package.json")).unwrap();
        assert_eq!(
            manifest["dependencies"],
            json!({ "lib": "catalog:" }),
            "{pnpm}"
        );
    }
}

/// The name is the one in its `package.json`, as every package manager has it, and the
/// repository's only where that has none, as in Bun.
#[test]
fn add_saves_a_git_package_under_its_own_name() {
    let registry = Registry::start(&[]);
    let named = [
        (
            "package.json",
            r#"{ "name": "@acme/lib", "version": "1.0.0" }"#,
        ),
        ("index.js", "module.exports = 'lib'"),
    ];
    let lib = registry.repository("node-lib", &named);
    let nameless =
        registry.repository("nameless", &[("package.json", r#"{ "version": "1.0.0" }"#)]);
    for manager in ["npm@11.21.3", "pnpm@11.29.1", "bun@1.4.0", "nub@0.12.0"] {
        let project = registry.project();
        let manifest = json!({ "name": "app", "packageManager": manager,
            "devDependencies": { "@acme/lib": lib } });
        project.write("package.json", &manifest.to_string());
        project.nub(&["install", "--no-frozen-lockfile"]);
        project.nub(&["add", &lib, &format!("other@{lib}"), &nameless]);
        let manifest: Value = serde_json::from_str(&project.read("package.json")).unwrap();
        let added = json!({ "nameless": nameless, "other": lib });
        assert_eq!(manifest["dependencies"], added, "{manager}");
        assert_eq!(
            manifest["devDependencies"],
            json!({ "@acme/lib": lib }),
            "{manager}"
        );
        assert_eq!(project.load("@acme/lib"), "lib", "{manager}");
    }
}

/// `formats` depends on `core`, which it also declares as an optional peer, as
/// `ajv-formats` does with `ajv`. The project's package manager settles which it loads:
/// beside `core` in the project, beside it in a package, and one level below the project.
#[test]
fn a_dependency_that_is_also_an_optional_peer_loads_as_the_projects_manager_has_it() {
    let registry = Registry::start(&[
        Package {
            spec: "formats@1.0.0",
            dependencies: &["core@1.0.0"],
            peers: &["core@*"],
            meta_peers: &["core"],
            source: "module.exports = require('core');",
            ..Default::default()
        },
        Package {
            spec: "beside@1.0.0",
            dependencies: &["core@2.0.0", "formats@1.0.0"],
            source: "module.exports = require('formats');",
            ..Default::default()
        },
        Package {
            spec: "holder@1.0.0",
            dependencies: &["formats@1.0.0"],
            source: "module.exports = require('formats');",
            ..Default::default()
        },
        Package {
            spec: "core@1.0.0",
            source: "module.exports = 'own';",
            ..Default::default()
        },
        Package {
            spec: "core@2.0.0",
            source: "module.exports = 'peer';",
            ..Default::default()
        },
    ]);
    let all = ["formats@1.0.0", "core@1.0.0", "core@2.0.0"];
    for (manager, expected) in [
        ("pnpm@11.29.1", ["peer", "own", "peer"]),
        ("pnpm@11.27.1", ["peer", "peer", "peer"]),
        ("npm@11.20.0", ["own", "own", "own"]),
        ("bun@1.4.0", ["own", "own", "own"]),
        ("yarn@1.22.22", ["own", "own", "own"]),
        ("yarn@4.12.0", ["peer", "peer", "own"]),
    ] {
        let layouts = [
            ("formats", &["core@2.0.0", "formats@1.0.0"][..]),
            ("beside", &["beside@1.0.0"]),
            ("holder", &["core@2.0.0", "holder@1.0.0"]),
        ];
        for ((package, dependencies), expected) in layouts.into_iter().zip(expected) {
            let case = format!("{package} with {manager}");
            let project = registry.project();
            let manifest = json!({ "name": "app", "version": "1.0.0", "packageManager": manager,
                "dependencies": ranges(dependencies) });
            project.write("package.json", &manifest.to_string());
            // Nub writes no `yarn.lock`.
            let yarn = match manager {
                "yarn@1.22.22" => Some(LockfileKind::Yarn),
                "yarn@4.12.0" => Some(LockfileKind::YarnBerry),
                _ => None,
            };
            if let Some(kind) = yarn {
                let specs = [dependencies, &all].concat();
                project.write("yarn.lock", &registry.lockfile(kind, dependencies, &specs));
                project.write(".yarnrc.yml", "nodeLinker: node-modules\n");
            } else {
                project.nub_outside_ci(&["install"]);
                assert_eq!(project.load(package), expected, "{case}");
                std::fs::remove_dir_all(project.dir.join("node_modules")).unwrap();
            }
            project.nub(&["install", "--frozen-lockfile"]);
            assert_eq!(project.load(package), expected, "{case}, frozen");
        }
    }

    // The dependency is back when the project drops what provided the peer, a package or
    // another project. It is a regular one, which an install without optional dependencies
    // has too.
    for (provider, provided) in [("core@2.0.0", "peer"), ("core@workspace:*", "project")] {
        let project = registry.project();
        let root = r#"{ "name": "root", "packageManager": "pnpm@11.29.1" }"#;
        project.write("package.json", root);
        project.write("pnpm-workspace.yaml", "packages: [packages/*]\n");
        let core = r#"{ "name": "core", "version": "2.0.0" }"#;
        project.write("packages/core/package.json", core);
        project.write("packages/core/index.js", "module.exports = 'project';");
        let app = project.member("app");
        for (dependencies, expected) in [
            (&[provider, "formats@1.0.0"][..], provided),
            (&["formats@1.0.0"], "own"),
        ] {
            let manifest = json!({ "name": "app", "dependencies": ranges(dependencies) });
            app.write("package.json", &manifest.to_string());
            project.nub_outside_ci(&["install"]);
            assert_eq!(
                app.load("formats"),
                expected,
                "{dependencies:?} after {provider}"
            );
        }
        std::fs::remove_dir_all(project.dir.join("node_modules")).unwrap();
        project.nub(&["install", "--frozen-lockfile", "--no-optional"]);
        assert_eq!(
            app.load("formats"),
            "own",
            "{provider}, without optional ones"
        );
    }
}

/// To pnpm a package behind an alias is the one it is, whoever has it. npm goes by the
/// folder in `node_modules`, and so does Bun as long as it has no lockfile.
#[test]
fn a_dependency_loads_its_own_package_beside_an_alias_of_the_same_name() {
    let registry = Registry::start(&[
        Package {
            spec: "needs@1.0.0",
            dependencies: &["core@^1.0.0"],
            source: "module.exports = require('core');",
            ..Default::default()
        },
        Package {
            spec: "aliases@1.0.0",
            dependencies: &["core@npm:other@^1.0.0"],
            source: "module.exports = require('core');",
            ..Default::default()
        },
        Package {
            spec: "core@1.0.0",
            source: "module.exports = 'core';",
            ..Default::default()
        },
        Package {
            spec: "other@1.5.0",
            source: "module.exports = 'other';",
            ..Default::default()
        },
    ]);
    let install = |manager: Option<&str>, project: &Project, dependencies: &[&str]| {
        let mut manifest = json!({ "name": "app", "version": "1.0.0" });
        manifest["dependencies"] = ranges(dependencies).into();
        if let Some(manager) = manager {
            manifest["packageManager"] = manager.into();
        }
        project.write("package.json", &manifest.to_string());
        project.nub_outside_ci(&["install"]);
        let needed = project.load("needs");
        std::fs::remove_dir_all(project.dir.join("node_modules")).unwrap();
        project.nub(&["install", "--frozen-lockfile"]);
        assert_eq!(project.load("needs"), needed, "{manager:?}, frozen");
        needed
    };
    for (manager, beside, later) in [
        (Some("pnpm@11.29.1"), "core", "core"),
        (None, "core", "core"),
        (Some("npm@11.20.0"), "other", "other"),
        (Some("bun@1.4.0"), "other", "core"),
    ] {
        let project = registry.project();
        let both = ["core@npm:other@1.5.0", "needs@1.0.0"];
        assert_eq!(install(manager, &project, &both), beside, "{manager:?}");
        assert_eq!(project.load("core"), "other", "{manager:?}");

        // A package that comes once the lockfile has the alias.
        let project = registry.project();
        let manifest = json!({ "name": "app", "version": "1.0.0", "packageManager": manager,
            "dependencies": { "aliases": "1.0.0" } });
        project.write("package.json", &manifest.to_string());
        project.nub_outside_ci(&["install"]);
        let both = ["aliases@1.0.0", "needs@1.0.0"];
        let needed = install(manager, &project, &both);
        assert_eq!(needed, later, "{manager:?}, added later");
        assert_eq!(project.load("aliases"), "other", "{manager:?}");
    }
}

/// An override changes what a project's own dependency is without a word in the manifest's
/// range.
#[test]
fn a_projects_own_dependency_follows_its_override() {
    let registry = Registry::start(&[
        Package {
            spec: "core@1.1.0",
            source: "module.exports = 'core';",
            ..Default::default()
        },
        Package {
            spec: "other@1.5.0",
            source: "module.exports = 'other';",
            ..Default::default()
        },
        Package {
            spec: "third@1.7.0",
            source: "module.exports = 'third';",
            ..Default::default()
        },
    ]);
    let dependencies = json!({ "core": "^1.0.0" });
    for (manager, lockfile) in [("bun@1.5.0", "bun.lock"), ("nub@0.12.0", "nub.lock")] {
        for asks in ["core", "./member"] {
            let project = registry.project();
            for (overrides, wanted) in [
                (json!({}), "core"),
                (json!({ "core": "npm:other@^1.0.0" }), "other"),
                (json!({ "core": "npm:third@^1.0.0" }), "third"),
                (json!({}), "core"),
            ] {
                let case = format!("{manager}, {asks} under {overrides}");
                let mut root = json!({ "name": "app", "version": "1.0.0", "private": true,
                    "packageManager": manager, "overrides": overrides });
                if asks == "core" {
                    root["dependencies"] = dependencies.clone();
                } else {
                    root["workspaces"] = json!(["member"]);
                    let member = json!({ "name": "member", "version": "1.0.0",
                        "dependencies": dependencies });
                    project.write("member/package.json", &member.to_string());
                    project.write("member/index.js", "module.exports = require('core');");
                }
                project.write("package.json", &root.to_string());
                project.nub_outside_ci(&["install"]);
                assert_eq!(project.load(asks), wanted, "{case}");
                let locked = project.read(lockfile);
                project.nub(&["install", "--frozen-lockfile"]);
                assert_eq!(project.load(asks), wanted, "{case}, frozen");
                assert_eq!(project.read(lockfile), locked, "{case}");
            }
        }
    }
}

/// pnpm 11.18 first applied an alias to a peer that it installs, and 11.28 and 12.7
/// first took an optional peer out altogether. Before, it stayed as one of any version.
#[test]
fn an_override_of_a_peer_does_what_it_does_in_the_projects_pnpm() {
    let registry = Registry::start(&[
        Package {
            spec: "needs@1.0.0",
            peers: &["core@1.0.0"],
            source: "module.exports = require('core');",
            ..Default::default()
        },
        Package {
            spec: "takes@1.0.0",
            peers: &["core@1.0.0"],
            meta_peers: &["core"],
            ..Default::default()
        },
        Package {
            spec: "core@1.0.0",
            source: "module.exports = 'core';",
            ..Default::default()
        },
        Package {
            spec: "other@1.0.0",
            source: "module.exports = 'other';",
            ..Default::default()
        },
    ]);
    let install = |pnpm: &str, package: &str, value: &str| {
        let project = registry.project();
        let manifest = json!({ "name": "app", "version": "1.0.0",
            "packageManager": format!("pnpm@{pnpm}"), "dependencies": { package: "1.0.0" } });
        project.write("package.json", &manifest.to_string());
        let overrides = format!("packages: [.]\noverrides:\n  core: '{value}'\n");
        project.write("pnpm-workspace.yaml", &overrides);
        project.nub_outside_ci(&["install"]);
        project
    };
    for (pnpm, installed) in [
        ("10.34.10", "core"),
        ("11.17.0", "core"),
        ("11.18.0", "other"),
    ] {
        let project = install(pnpm, "needs", "npm:other@1.0.0");
        assert_eq!(project.load("needs"), installed, "pnpm {pnpm}");
    }
    for (pnpm, stays) in [
        ("10.34.10", true),
        ("11.28.0", false),
        ("12.6.0", true),
        ("12.7.0", false),
    ] {
        let lockfile = install(pnpm, "takes", "-").read("pnpm-lock.yaml");
        let listed = lockfile.contains("peerDependencies:\n      core: '*'\n");
        assert_eq!(listed, stays, "pnpm {pnpm}:\n{lockfile}");
        assert_eq!(
            lockfile.contains("peerDependencies"),
            stays,
            "pnpm {pnpm}:\n{lockfile}"
        );
    }
}

/// A file of pnpm's makes a project pnpm's before it has a lockfile, for the settings that
/// count and for what its scripts are told. Without one the project is Nub's, also where it
/// names a package manager that Nub doesn't know.
#[test]
fn the_first_install_goes_by_the_settings_the_next_one_goes_by() {
    let registry = Registry::start(
        &["dep@1.0.0", "dep@2.0.0", "dep@3.0.0"].map(|spec| Package {
            spec,
            source: "module.exports = require('./package.json').version",
            ..Default::default()
        }),
    );
    let of_pnpm = ("pnpm-lock.yaml", "2.0.0", "pnpm/");
    let of_nub = ("nub.lock", "3.0.0", "nub/");
    for (file, declared, (lockfile, installed, agent)) in [
        (Some("pnpm-workspace.yaml"), None, of_pnpm),
        (Some(".pnpmfile.cjs"), None, of_pnpm),
        (Some(".pnpmrc"), Some("vlt@1.0.0"), of_pnpm),
        (None, None, of_nub),
        (None, Some("vlt@1.0.0"), of_nub),
    ] {
        let case = format!("{file:?}, {declared:?}");
        let project = registry.project();
        let print = "node -p process.env.npm_config_user_agent";
        let mut manifest = json!({ "name": "app", "version": "1.0.0",
            "scripts": { "agent": print, "postinstall": format!("{print} > agent") },
            "dependencies": { "dep": "1.0.0" }, "overrides": { "dep": "3.0.0" },
            "pnpm": { "overrides": { "dep": "2.0.0" } } });
        if let Some(declared) = declared {
            manifest["packageManager"] = declared.into();
        }
        project.write("package.json", &manifest.to_string());
        if let Some(file) = file {
            project.write(file, "");
        }
        let told = project.nub(&["run", "agent"]);
        assert!(told.contains(agent), "{case}: {told}");

        let first = project.nub_outside_ci(&["install"]);
        assert_eq!(project.load("dep"), installed, "{case}: {first}");
        let told = project.read("agent");
        assert!(told.starts_with(agent), "{case}: {told}");
        let locked = project.read(lockfile);

        project.nub_outside_ci(&["install", "--no-frozen-lockfile"]);
        assert_eq!(project.load("dep"), installed, "{case}");
        assert_eq!(project.read(lockfile), locked, "{case}");
    }
}

// npm and Bun ask whether the lockfile still installs what the project declares. A
// plain install brings the recorded range up to date, as theirs do.
#[test]
fn a_frozen_install_takes_a_changed_range_that_admits_the_locked_version() {
    let registry = Registry::start(&["sv@1.0.0", "sv@1.1.0", "sv@2.0.0"].map(|spec| Package {
        spec,
        source: "module.exports = require('./package.json').version",
        ..Default::default()
    }));
    for (pin, lockfile) in [
        ("npm@11.21.3", "package-lock.json"),
        ("bun@1.5.0", "bun.lock"),
    ] {
        let project = registry.project();
        let declare = |range: &str| {
            let deps = json!({ "sv": range });
            let manifest = json!({ "name": "app", "packageManager": pin, "dependencies": deps });
            project.write("package.json", &manifest.to_string());
        };
        let read = || std::fs::read_to_string(project.dir.join(lockfile)).expect(lockfile);
        declare("1.0.0");
        project.nub_shared_store(&["install"]);
        let locked = read();

        declare("^1.0.0");
        project.nub(&["install", "--frozen-lockfile"]);
        assert_eq!(project.load("sv"), "1.0.0", "{pin}");
        assert_eq!(read(), locked, "{pin}");
        project.nub_shared_store(&["install"]);
        assert_eq!(project.load("sv"), "1.0.0", "{pin}");
        assert!(read().contains(r#""sv": "^1.0.0""#), "{pin}:\n{}", read());

        declare("^2.0.0");
        let refusal = project.nub_fails(&["install", "--frozen-lockfile"]);
        assert!(refusal.contains("ERR_NUB_OUTDATED_LOCKFILE"), "{refusal}");
    }
}

/// A lockfile says more of a project than its dependencies, and `npm ci` and `bun install
/// --frozen-lockfile` refuse one without a member that has none.
#[test]
fn a_plain_install_records_every_change_that_its_lockfile_shows() {
    let registry = Registry::start(&[Package {
        spec: "leaf@1.0.0",
        ..Default::default()
    }]);
    let (one, two) = ("packages/one", "packages/two");
    let npm: &[&str] = &["package-lock.json"];
    let npm_and_bun: &[&str] = &["package-lock.json", "bun.lock"];
    let all: &[&str] = &[
        "pnpm-lock.yaml",
        "package-lock.json",
        "bun.lock",
        "nub.lock",
    ];
    let edits = [
        ("a member with nothing", two, json!({ "name": "two" }), all),
        ("another name", one, json!({ "name": "uno" }), npm_and_bun),
        (
            "another version",
            one,
            json!({ "version": "1.1.0" }),
            npm_and_bun,
        ),
        ("no version", one, json!({ "version": null }), npm_and_bun),
        ("a command", one, json!({ "bin": "index.js" }), npm_and_bun),
        ("a license", two, json!({ "license": "MIT" }), npm),
        (
            "the root's version",
            ".",
            json!({ "version": "2.0.0" }),
            npm,
        ),
        (
            "the root's engines",
            ".",
            json!({ "engines": { "node": ">=18" } }),
            npm,
        ),
        ("a description", one, json!({ "description": "one" }), &[]),
    ];
    for (manager, lockfile) in [
        ("pnpm@12.30.1", "pnpm-lock.yaml"),
        ("npm@12.2.3", "package-lock.json"),
        ("bun@1.5.0", "bun.lock"),
        ("nub@0.12.0", "nub.lock"),
    ] {
        let project = registry.project();
        let mut manifests: BTreeMap<&str, Map<String, Value>> = BTreeMap::new();
        let mut edit = |path: &'static str, fields: &Value| {
            let manifest = manifests.entry(path).or_default();
            manifest.extend(fields.as_object().unwrap().clone());
            manifest.retain(|_, value| !value.is_null());
            let text = Value::Object(manifest.clone()).to_string();
            project.write(&format!("{path}/package.json"), &text);
        };
        if lockfile == "pnpm-lock.yaml" {
            project.write("pnpm-workspace.yaml", "packages: ['packages/*']\n");
        }
        let workspaces = json!(["packages/*"]);
        edit(
            ".",
            &json!({ "name": "app", "packageManager": manager, "workspaces": workspaces }),
        );
        let leaf = json!({ "leaf": "^1.0.0" });
        edit(
            one,
            &json!({ "name": "one", "version": "1.0.0", "dependencies": leaf }),
        );
        project.nub_outside_ci(&["install"]);
        for (what, path, fields, recorded_in) in &edits {
            let case = format!("{manager}, {what}");
            let before = project.read(lockfile);
            edit(path, fields);
            project.nub_outside_ci(&["install"]);
            let after = project.read(lockfile);
            assert_eq!(
                after != before,
                recorded_in.contains(&lockfile),
                "{case}:\n{after}"
            );
            let again = project.nub_outside_ci(&["install"]);
            assert!(again.contains("Already up to date"), "{case}: {again}");
            // What an install without a lockfile writes.
            std::fs::remove_file(project.dir.join(lockfile)).unwrap();
            project.nub_outside_ci(&["install"]);
            assert_eq!(project.read(lockfile), after, "{case}");
        }
    }
}

/// The second copy of `leaf` is one that no install of Nub's writes, so a resolve would drop
/// it.
#[test]
fn a_new_version_is_all_that_changes_in_the_lockfile() {
    let registry = Registry::start(&[
        Package {
            spec: "leaf@1.0.0",
            ..Default::default()
        },
        Package {
            spec: "mid@1.0.0",
            dependencies: &["leaf@^1.0.0"],
            ..Default::default()
        },
    ]);
    for (manager, lockfile) in [
        ("npm@12.2.3", "package-lock.json"),
        ("bun@1.5.0", "bun.lock"),
    ] {
        let npm = lockfile == "package-lock.json";
        let project = registry.project();
        let root = |version: &str| {
            json!({ "name": "app", "version": version, "packageManager": manager,
                "workspaces": ["one"], "dependencies": { "leaf": "^1.0.0", "mid": "^1.0.0" } })
            .to_string()
        };
        let one = |version: &str| json!({ "name": "one", "version": version }).to_string();
        project.write("package.json", &root("3.0.0"));
        project.write("one/package.json", &one("4.0.0"));
        project.nub_outside_ci(&["install"]);
        let written = project.read(lockfile);
        let (start, name, second, end) = match npm {
            true => (
                "node_modules/",
                "leaf",
                "mid/node_modules/leaf",
                "\n    },\n",
            ),
            false => ("", "leaf", "mid/leaf", "\n\n"),
        };
        let from = written.find(&format!("\n    \"{start}{name}\": ")).unwrap() + 1;
        let to = from + written[from..].find(end).unwrap() + end.len();
        let copy = written[from..to].replacen(name, second, 1);
        let locked = format!("{}{copy}{}", &written[..to], &written[to..]);
        project.write(lockfile, &locked);
        project.nub_outside_ci(&["install"]);
        assert_eq!(project.read(lockfile), locked, "{manager}");

        project.write("package.json", &root("3.1.0"));
        project.write("one/package.json", &one("4.1.0"));
        project.nub_outside_ci(&["install"]);
        let bumped = locked.replace("\"3.0.0\"", "\"3.1.0\"");
        let bumped = bumped.replace("\"4.0.0\"", "\"4.1.0\"");
        assert_eq!(project.read(lockfile), bumped, "{manager}");
        assert_eq!(bumped.matches("3.1.0").count(), if npm { 2 } else { 0 });
        let again = project.nub_outside_ci(&["install"]);
        assert!(again.contains("Already up to date"), "{manager}: {again}");
    }
}

/// npm names a member without a name after its folder, and Bun leaves it out.
#[test]
fn a_member_without_a_name_is_what_it_is_to_the_projects_package_manager() {
    let registry = Registry::start(&[
        Package {
            spec: "leaf@1.0.0",
            source: "module.exports = 'leaf';",
            ..Default::default()
        },
        Package {
            spec: "other@1.0.0",
            ..Default::default()
        },
    ]);
    for (manager, lockfile) in [
        ("npm@12.2.3", "package-lock.json"),
        ("bun@1.5.0", "bun.lock"),
    ] {
        let npm = lockfile == "package-lock.json";
        for name in [None, Some("")] {
            let case = format!("{manager}, {name:?}");
            let project = registry.project();
            let root = json!({ "name": "app", "packageManager": manager,
                "workspaces": ["packages/*"], "dependencies": { "other": "1.0.0" } });
            project.write("package.json", &root.to_string());
            let mut member = json!({ "dependencies": { "leaf": "^1.0.0" } });
            if let Some(name) = name {
                member["name"] = name.into();
            }
            project.write("packages/one/package.json", &member.to_string());
            project.write("packages/one/index.js", "module.exports = require('leaf');");
            let said = project.nub_outside_ci(&["install"]);
            assert_eq!(
                said.contains("packages/one/package.json has no"),
                !npm,
                "{case}: {said}"
            );
            let written = project.read(lockfile);
            assert_eq!(written.contains("packages/one"), npm, "{case}:\n{written}");
            assert_eq!(written.contains("leaf"), npm, "{case}:\n{written}");
            if npm {
                let lock: Value = serde_json::from_str(&written).unwrap();
                let link = json!({ "resolved": "packages/one", "link": true });
                assert_eq!(lock["packages"]["node_modules/one"], link, "{case}");
                assert_eq!(lock["packages"]["packages/one"].get("name"), None, "{case}");
                assert_eq!(project.load("one"), "leaf", "{case}");
            }
            let again = project.nub_outside_ci(&["install"]);
            assert!(again.contains("Already up to date"), "{case}: {again}");
            assert!(!again.contains("has no"), "{case}: {again}");
            project.nub(&["install", "--frozen-lockfile"]);
            assert_eq!(project.read(lockfile), written, "{case}");

            member["name"] = "named".into();
            project.write("packages/one/package.json", &member.to_string());
            project.nub_outside_ci(&["install"]);
            assert_eq!(project.load("./packages/one"), "leaf", "{case}");
        }
    }
}

/// `package-lock.json` has no overrides, so a new one shows in nothing but the versions, and
/// `npm ci` refuses those.
#[test]
fn an_npm_install_follows_a_change_to_the_overrides() {
    let registry = Registry::start(&[
        Package {
            spec: "mid@1.0.0",
            dependencies: &["deep@^1.0.0"],
            source: "module.exports = require('deep/package.json').version;",
            ..Default::default()
        },
        Package {
            spec: "wide@1.0.0",
            peers: &["deep@*"],
            ..Default::default()
        },
        Package {
            spec: "deep@1.0.0",
            ..Default::default()
        },
        Package {
            spec: "deep@1.1.0",
            ..Default::default()
        },
        Package {
            spec: "deep@2.0.0",
            ..Default::default()
        },
    ]);
    for asks in ["mid", "./member"] {
        let project = registry.project();
        for (overrides, wanted) in [
            (json!({}), "1.1.0"),
            (json!({ "deep": "1.0.0" }), "1.0.0"),
            (json!({ "deep": "2.0.0" }), "2.0.0"),
            // The range that `mid` declares doesn't have the version any more.
            (json!({}), "1.1.0"),
            (json!({ "mid": { "deep": "2.0.0" } }), "2.0.0"),
            (json!({ "deep@1": "1.0.0" }), "1.0.0"),
            // As in npm, a version in range stays.
            (json!({}), "1.0.0"),
        ] {
            let case = format!("{asks} under {overrides}");
            let mut root = json!({ "name": "app", "version": "1.0.0",
                "packageManager": "npm@12.2.3", "overrides": overrides });
            let dependencies = json!({ "mid": "^1.0.0", "wide": "^1.0.0" });
            if asks == "mid" {
                root["dependencies"] = dependencies;
            } else {
                root["workspaces"] = json!(["member"]);
                let member = json!({ "name": "member", "version": "1.0.0",
                    "dependencies": dependencies });
                project.write("member/package.json", &member.to_string());
                project.write("member/index.js", "module.exports = require('mid');");
            }
            project.write("package.json", &root.to_string());
            project.nub_outside_ci(&["install"]);
            assert_eq!(project.load(asks), wanted, "{case}");
            let locked = project.read("package-lock.json");
            let again = project.nub_outside_ci(&["install"]);
            assert!(again.contains("Already up to date"), "{case}: {again}");
            project.nub(&["install", "--frozen-lockfile"]);
            assert_eq!(project.load(asks), wanted, "{case}, frozen");
            assert_eq!(project.read("package-lock.json"), locked, "{case}");
        }
    }
}

/// npm and Bun list every project and pnpm those that declare something, which up to
/// version 11 counts the peers. A project of Nub's own does as pnpm 12.
#[test]
fn a_frozen_install_refuses_what_the_projects_package_manager_refuses() {
    let registry = Registry::start(&[Package {
        spec: "leaf@1.0.0",
        ..Default::default()
    }]);
    let (npm, bun) = ("npm@12.2.3", "bun@1.5.0");
    let (pnpm_10, pnpm_11) = ("pnpm@10.34.4", "pnpm@11.29.1");
    let (pnpm_12, nub) = ("pnpm@12.30.1", "nub@0.12.0");
    let all = [npm, bun, pnpm_10, pnpm_11, pnpm_12, nub];
    let (one, two, new) = ("packages/one", "packages/two", "packages/new");
    let three = "packages/three";
    let (npm_and_bun, unlisted) = (&all[..2], "packages/new is in the workspace");
    let own_peer = json!({ "name": "new", "peerDependencies": { "leaf": "^1.0.0" } });
    let mut optional_peer = own_peer.clone();
    optional_peer["peerDependenciesMeta"] = json!({ "leaf": { "optional": true } });
    let published = json!({ "name": "new", "publishConfig": { "directory": "dist" } });
    let nobody_has = json!({ "name": "new", "optionalDependencies": { "nobody": "^1.0.0" } });
    let renamed = "packages/two is named zwei";
    let left_behind = "packages/one, which is at 2.0.0";
    let of_root = "packages/three, which is at 2.0.0";
    let edits = [
        (new, json!({ "name": "new" }), unlisted, npm_and_bun),
        (
            new,
            json!({ "name": "leaf", "version": "1.0.0" }),
            unlisted,
            npm_and_bun,
        ),
        (new, own_peer, unlisted, &all[..4]),
        (new, optional_peer, unlisted, &all[..4]),
        (new, published, unlisted, &all[..4]),
        (new, nobody_has, new, &[npm, bun, pnpm_10, pnpm_12, nub]),
        (
            new,
            json!({ "name": "new", "dependencies": { "leaf": "^1.0.0" } }),
            new,
            &all[..],
        ),
        (two, json!({ "name": "zwei" }), renamed, npm_and_bun),
        (
            one,
            json!({ "version": "2.0.0" }),
            left_behind,
            &[npm, bun, nub],
        ),
        (three, json!({ "version": "2.0.0" }), of_root, &[bun, nub]),
        (
            one,
            json!({ "version": "1.1.0", "license": "MIT", "bin": "cli.js" }),
            "",
            &[],
        ),
        (".", json!({ "name": "main", "version": "2.0.0" }), "", &[]),
        (".", json!({ "workspaces": [one, three] }), "", &[]),
    ];
    for manager in all {
        let project = registry.project();
        // Each `package.json`, with `fields` in the one at `path`.
        let write = |path: &str, fields: &Value| {
            let range = if manager.starts_with("pnpm") {
                "workspace:*"
            } else {
                "^1.0.0"
            };
            let leaf = json!({ "leaf": "^1.0.0" });
            let mut manifests = BTreeMap::from([
                (
                    ".",
                    json!({ "name": "app", "packageManager": manager, "workspaces": ["packages/*"],
                        "dependencies": { "three": range } }),
                ),
                (
                    one,
                    json!({ "name": "one", "version": "1.0.0", "dependencies": leaf }),
                ),
                (
                    two,
                    json!({ "name": "two", "dependencies": { "one": range } }),
                ),
                (three, json!({ "name": "three", "version": "1.0.0" })),
            ]);
            let edited = manifests.entry(path).or_insert_with(|| json!({}));
            let fields = fields.as_object().unwrap().clone();
            edited.as_object_mut().unwrap().extend(fields);
            let _ = std::fs::remove_dir_all(project.dir.join(new));
            for (path, manifest) in &manifests {
                project.write(&format!("{path}/package.json"), &manifest.to_string());
            }
            if manager.starts_with("pnpm") {
                let globs = manifests["."]["workspaces"].to_string();
                project.write("pnpm-workspace.yaml", &format!("packages: {globs}\n"));
            }
        };
        write(".", &json!({}));
        project.nub_outside_ci(&["install"]);
        let frozen = ["install", "--frozen-lockfile", "--lockfile-only"];
        for (path, fields, reason, refused_by) in &edits {
            let case = format!("{manager}, {path}: {fields}");
            write(path, fields);
            if refused_by.contains(&manager) {
                let refusal = project.nub_fails(&frozen);
                assert!(
                    refusal.contains("ERR_NUB_OUTDATED_LOCKFILE"),
                    "{case}: {refusal}"
                );
                let refusal = refusal.replace(['│', '\n'], " ");
                let refusal = refusal.split_whitespace().collect::<Vec<_>>().join(" ");
                assert!(refusal.contains(reason), "{case}: {refusal}");
            } else {
                project.nub(&frozen);
            }
        }
        // An install repairs the lockfile, whatever freezes the next one.
        write(new, &json!({ "name": "new" }));
        for frozen in [&["ci"][..], &["install"], &["install", "--frozen-lockfile"]] {
            if npm_and_bun.contains(&manager) {
                let refusal = project.nub_fails(frozen);
                assert!(
                    refusal.contains("`nub install` and commit"),
                    "{manager}: {refusal}"
                );
                assert!(refusal.contains("0.11.9"), "{manager}: {refusal}");
            } else {
                project.nub(frozen);
            }
        }
        project.nub_outside_ci(&["install"]);
        project.nub(&["ci"]);
    }
}

/// Bun before 1.4.4 leaves a project out of `bun.lock` where the root has the registry's
/// package of its name, in a range that the project doesn't meet. Its frozen install takes the
/// file whatever that project declares, and installs nothing for it. It refuses a file that has
/// both, so any other install leaves that one alone until there is something to install.
#[test]
fn an_install_takes_a_lockfile_that_bun_left_a_project_out_of() {
    let registry = Registry::start(&["leaf@1.0.0", "other@1.0.0"].map(|spec| Package {
        spec,
        ..Default::default()
    }));
    let locked = |manager: &str, section: &str, member: &str| {
        let root = json!({ section: { "leaf": "^1.0.0" } });
        let project = registry.workspace(manager, &root, &[(member, json!({}))]);
        project.nub(&["install"]);
        project
    };
    let add = |project: &Project, name: &str, version: &str, declared: &Value| {
        let mut manifest = json!({ "name": name, "version": version });
        let fields = declared.as_object().unwrap().clone();
        manifest.as_object_mut().unwrap().extend(fields);
        std::fs::create_dir_all(project.dir.join("packages/new")).unwrap();
        project.write("packages/new/package.json", &manifest.to_string());
    };
    let nothing = json!({});
    for section in ["dependencies", "peerDependencies"] {
        let project = locked("bun@1.4.0", section, "one");
        let lockfile = project.read("bun.lock");
        for (declared, warns) in [
            (&nothing, false),
            (&json!({ "dependencies": { "other": "1.0.0" } }), true),
            (&json!({ "peerDependencies": { "other": "1.0.0" } }), true),
        ] {
            let case = format!("{section}, {declared}");
            add(&project, "leaf", "2.0.0", declared);
            let said = project.nub_outside_ci(&["install", "--frozen-lockfile"]);
            let warning = "packages/new is not in bun.lock";
            assert_eq!(said.contains(warning), warns, "{case}: {said}");
            assert_eq!(project.read("bun.lock"), lockfile, "{case}");
            project.nub_outside_ci(&["install"]);
            let stays = project.read("bun.lock") == lockfile;
            assert_eq!(stays, !warns, "{case}: {}", project.read("bun.lock"));
            project.write("bun.lock", &lockfile);
        }
    }
    for (manager, section, member, name, version) in [
        ("bun@1.4.0", "dependencies", "one", "leaf", "1.5.0"),
        ("bun@1.4.0", "peerDependencies", "one", "leaf", "1.5.0"),
        ("bun@1.4.0", "dependencies", "one", "new", "2.0.0"),
        ("bun@1.4.0", "dependencies", "leaf", "leaf", "2.0.0"),
        ("npm@12.2.3", "dependencies", "one", "leaf", "2.0.0"),
    ] {
        let case = format!("{manager}, {section}, {member}, {name}@{version}");
        let project = locked(manager, section, member);
        if member == name {
            let moved = project.dir.join("packages/new");
            std::fs::rename(project.dir.join("packages/leaf"), moved).unwrap();
        }
        add(&project, name, version, &nothing);
        let refusal = project.nub_fails(&["ci"]);
        assert!(
            refusal.contains("ERR_NUB_OUTDATED_LOCKFILE"),
            "{case}: {refusal}"
        );
    }
}

/// The check goes by what the projects declare. `npm ci` also refuses a lockfile for what is
/// below them.
#[test]
fn a_frozen_npm_install_refuses_an_override_that_a_projects_own_dependency_lacks() {
    let registry = Registry::start(&[
        Package {
            spec: "mid@1.0.0",
            dependencies: &["deep@^1.0.0"],
            ..Default::default()
        },
        Package {
            spec: "deep@1.0.0",
            ..Default::default()
        },
        Package {
            spec: "deep@1.1.0",
            ..Default::default()
        },
        Package {
            spec: "gone@1.0.0",
            ..Default::default()
        },
    ]);
    let written = json!({ "mid": "^1.0.0", "gone": "^1.0.0" });
    let own = json!({ "mid": "^1.0.0", "gone": "^1.0.0", "deep": "^1.0.0" });
    for (in_root, in_member, overrides, asked_in) in [
        (&written, &written, json!({ "deep": "1.0.0" }), None),
        (&own, &written, json!({ "mid": { "deep": "1.0.0" } }), None),
        (&own, &written, json!({ "deep": "^1.1.0" }), None),
        (
            &own,
            &written,
            json!({ "deep": "1.0.0" }),
            Some("the root project"),
        ),
        (&written, &own, json!({ "deep": "1.0.0" }), Some("member")),
    ] {
        let case = format!("{in_root} {in_member} {overrides}");
        let project = registry.project();
        let write = |overrides: &Value| {
            let root = json!({ "name": "app", "packageManager": "npm@12.2.3",
                "workspaces": ["member"], "dependencies": in_root, "overrides": overrides });
            let member = json!({ "name": "member", "dependencies": in_member });
            project.write("package.json", &root.to_string());
            project.write("member/package.json", &member.to_string());
        };
        write(&json!({}));
        project.nub_outside_ci(&["install"]);
        write(&overrides);
        if let Some(owner) = asked_in {
            let refusal = project.nub_fails(&["ci"]);
            let refusal = refusal.replace(['│', '\n'], " ");
            let refusal = refusal.split_whitespace().collect::<Vec<_>>().join(" ");
            let reason = format!("an override asks for deep 1.0.0 in {owner}, but the lockfile");
            assert!(refusal.contains(&reason), "{case}: {refusal}");
        } else {
            let said = project.nub(&["ci"]);
            assert!(!said.contains("deep"), "{case}: {said}");
        }
        project.nub_outside_ci(&["install"]);
        project.nub(&["ci"]);
    }
}

/// What an install leaves behind has to pass in CI. Otherwise the next `nub ci` asks for an
/// install that changes nothing, whatever the lockfile says of an override and wherever.
#[test]
fn a_frozen_install_takes_what_an_install_left_for_every_kind_of_override() {
    let package = |spec, source| Package {
        spec,
        source,
        ..Default::default()
    };
    let manager = |spec| Package {
        spec,
        runs: true,
        ..Default::default()
    };
    // Each kind has a package of its own, so that one install is asked for all of them.
    const KINDS: [&str; 21] = [
        "version@^1.0.0",
        "range@^1.0.0",
        "tag@^1.0.0",
        "alias@^1.0.0",
        "address@^1.0.0",
        "repository@^1.0.0",
        "folder@^1.0.0",
        "folder-absolute@^1.0.0",
        "folder-dots@^1.0.0",
        "folder-outside@^1.0.0",
        "folder-outside-absolute@^1.0.0",
        "path-absolute@^1.0.0",
        "link@^1.0.0",
        "link-absolute@^1.0.0",
        "archive@^1.0.0",
        "archive-absolute@^1.0.0",
        "below@^1.0.0",
        "below-absolute@^1.0.0",
        "keyed@^1.0.0",
        "named@^1.0.0",
        "named-archive@^1.0.0",
    ];
    let mut packages = vec![
        Package {
            dependencies: &KINDS,
            source: "const { dependencies } = require('./package.json');
                module.exports = Object.keys(dependencies)
                    .map(name => `${name}: ${require(name)}`).join('\\n');",
            ..package("all@1.0.0", "")
        },
        package("other@1.0.0", "module.exports = 'other';"),
        manager("yarn@1.22.22"),
    ];
    for kind in KINDS {
        let spec: &'static str = Box::leak(kind.replace('^', "").into_boxed_str());
        packages.push(package(spec, "module.exports = 'published';"));
    }
    // The last one is the registry's `latest`.
    for spec in [
        "version@2.0.0",
        "range@2.0.0",
        "tag@2.0.0",
        "address@2.0.0",
        "repository@2.0.0",
    ] {
        packages.push(package(spec, "module.exports = '2.0.0';"));
    }
    let registry = Registry::start(&packages);
    let repository = git_repo_of(&registry, "repository@2.0.0");
    let clone = registry.root.join("repository-2.0.0-repo");
    let commit = git(&clone, &registry.root.join("gitconfig"), "rev-parse HEAD");

    for (manager, file) in [
        ("npm@11.21.3", "package-lock.json"),
        ("npm@11.21.3", "npm-shrinkwrap.json"),
        ("pnpm@10.34.9", "pnpm-lock.yaml"),
        ("pnpm@11.29.1", "pnpm-lock.yaml"),
        ("bun@1.5.0", "bun.lock"),
        ("nub", "nub.lock"),
        ("yarn@1.22.22", "yarn.lock"),
        ("yarn@4.19.0", "yarn.lock"),
    ] {
        let (pnpm, yarn) = (manager.starts_with("pnpm"), manager.starts_with("yarn"));
        let project = registry.project();
        let dir = project.dir.to_str().unwrap().replace('\\', "/");
        let outside = project.dir.with_file_name("outside");
        let _ = std::fs::remove_dir_all(&outside);
        let outside = outside.display();
        let kinds = [
            ("version", "2.0.0".to_string(), "2.0.0"),
            ("range", ">=2.0.0 <3.0.0".into(), "2.0.0"),
            ("tag", "latest".into(), "2.0.0"),
            ("alias", "npm:other@1.0.0".into(), "other"),
            (
                "address",
                format!("{}{}", registry.url, archive_path("address", "2.0.0")),
                "2.0.0",
            ),
            ("repository", repository.clone(), "2.0.0"),
            ("folder", "file:./stubs/x".into(), "stubs/x"),
            ("folder-absolute", format!("file:{dir}/stubs/x"), "stubs/x"),
            (
                "folder-dots",
                format!("file:{dir}/./stubs/../stubs/x"),
                "stubs/x",
            ),
            ("folder-outside", "file:../outside/x".into(), "../outside/x"),
            (
                "folder-outside-absolute",
                format!("file:{outside}/x"),
                "../outside/x",
            ),
            (
                "path-absolute",
                project.dir.join("stubs").join("x").display().to_string(),
                "stubs/x",
            ),
            ("link", "link:./stubs/x".into(), "stubs/x"),
            ("link-absolute", format!("link:{dir}/stubs/x"), "stubs/x"),
            ("archive", "file:./x.tgz".into(), "stubs/x"),
            ("archive-absolute", format!("file:{dir}/x.tgz"), "stubs/x"),
            ("below", "file:./stubs/x".into(), "stubs/x"),
            ("below-absolute", format!("file:{dir}/stubs/x"), "stubs/x"),
            ("keyed", format!("file:{dir}/stubs/x"), "stubs/x"),
            ("named", format!("file:{dir}/stubs/x"), "stubs/x"),
            ("named-archive", format!("file:{dir}/x.tgz"), "stubs/x"),
        ];
        assert_eq!(kinds.len(), KINDS.len());
        // Yarn has no such references, and Yarn 1 no ranges in a key.
        let unknown = |name: &str| yarn && (name.starts_with("named") || name == "keyed");
        for folder in ["stubs/x", "../outside/x"] {
            let source = format!("module.exports = '{folder}';");
            project.write(&format!("{folder}/index.js"), &source);
            // npm's lockfile always has a name that isn't the folder's.
            let stub = json!({ "name": "stub", "version": "9.0.0" });
            project.write(&format!("{folder}/package.json"), &stub.to_string());
        }
        std::fs::write(
            project.dir.join("x.tgz"),
            pack(&project.dir.join("stubs/x")),
        )
        .unwrap();

        let mut dependencies = json!({ "all": "1.0.0" });
        let mut overrides = json!({});
        let mut expected = Vec::new();
        for (name, value, loaded) in kinds.clone() {
            if unknown(name) {
                expected.push(format!("{name}: published"));
                continue;
            }
            expected.push(format!("{name}: {loaded}"));
            if name.starts_with("named") {
                dependencies[name] = value.into();
                overrides[name] = format!("${name}").into();
                continue;
            }
            let key = match name {
                "keyed" => "keyed@^1.0.0".to_string(),
                _ if !name.starts_with("below") => name.into(),
                _ if pnpm => format!("all>{name}"),
                _ if yarn => format!("all/{name}"),
                _ => {
                    overrides["all"][name] = value.into();
                    continue;
                }
            };
            overrides[key] = value.into();
        }
        let expected = expected.join("\n");
        let mut manifest = json!({ "name": "app", "version": "1.0.0", "private": true,
            "dependencies": dependencies });
        if !yarn && manager != "nub" {
            manifest["packageManager"] = manager.into();
        }
        let of_pnpm = json!({ "blockExoticSubdeps": false, "overrides": overrides });
        match (pnpm, yarn) {
            (true, _) => project.write("pnpm-workspace.yaml", &of_pnpm.to_string()),
            (_, true) => manifest["resolutions"] = overrides,
            _ => manifest["overrides"] = overrides,
        }
        project.write("package.json", &manifest.to_string());
        project.write(
            ".npmrc",
            &(project.read(".npmrc") + "\nblock-exotic-subdeps=false\n"),
        );
        project.name_npm_lockfile(file);
        // Nub starts no `yarn.lock` but in a switch, and none of Yarn 4's.
        if manager.starts_with("yarn@4") {
            let entry = |key: String, version: &str, resolution: String, dependencies: &str| {
                let [key, resolution] = [json!(key), json!(resolution)];
                format!(
                    "\n{key}:\n  version: {version}\n  resolution: {resolution}\n{dependencies}  \
                     languageName: node\n  linkType: hard\n"
                )
            };
            let locator = "locator=app%40workspace%3A.";
            let entries = kinds.iter().map(|(name, value, _)| {
                let path = value.strip_prefix("file:").unwrap_or(value);
                let (key, version, resolution) = match value.split(':').next().unwrap() {
                    _ if unknown(name) => ("npm:^1.0.0".into(), "1.0.0", "npm:1.0.0".into()),
                    "link" => {
                        let key = format!("{value}::{locator}");
                        (key.clone(), "0.0.0-use.local", key)
                    }
                    "http" => (value.clone(), "2.0.0", value.clone()),
                    "git+file" => (value.clone(), "2.0.0", format!("{value}#commit={commit}")),
                    "npm" => {
                        let resolution = "other@npm:1.0.0".to_string();
                        return entry(format!("{name}@{value}"), "1.0.0", resolution, "");
                    }
                    _ if path.contains(['/', '\\']) => (
                        format!("file:{path}::{locator}"),
                        "9.0.0",
                        format!("file:{path}#{path}::hash=1a2b3c&{locator}"),
                    ),
                    _ => (format!("npm:{value}"), "2.0.0", "npm:2.0.0".into()),
                };
                let [key, resolution] = [key, resolution].map(|it| format!("{name}@{it}"));
                entry(key, version, resolution, "")
            });
            let entries: String = entries.collect();
            let below = KINDS.map(|it| format!("    {}: \"npm:^1.0.0\"\n", split(it).0));
            let below = format!("  dependencies:\n{}", below.concat());
            let all = "all@npm:1.0.0".to_string();
            let all = entry(all.clone(), "1.0.0", all, &below);
            let root = "app@workspace:.".to_string();
            let of_root = "  dependencies:\n    all: \"npm:1.0.0\"\n";
            let root = entry(root.clone(), "0.0.0-use.local", root, of_root);
            let lockfile = format!("__metadata:\n  version: 8\n{all}{entries}{root}");
            project.write(file, &lockfile);
            project.write(".yarnrc.yml", "nodeLinker: node-modules\n");
            manifest["packageManager"] = manager.into();
            project.write("package.json", &manifest.to_string());
        }
        project.nub_outside_ci(&["install"]);
        if manager.starts_with("yarn@1") {
            project.nub(&["pm", "use", manager]);
            // Yarn writes another one again.
            let entry = "archive@^1.0.0, \"archive@file:./x.tgz\":\n  version \"9.0.0\"\n  \
                         resolved \"file:./x.tgz\"\n";
            let lockfile = project.read(file);
            assert!(lockfile.contains(entry), "{lockfile}");
            project.nub_outside_ci(&["install"]);
        }
        let case = format!("{manager}, {file}");
        assert_eq!(project.load("all"), expected, "{case}");
        let locked = project.read(file);
        let keeps = |lockfile: &str, about: &str| {
            let now = project.read(file);
            let lines = now.lines().zip(lockfile.lines());
            let changed: Vec<_> = lines.filter(|(now, before)| now != before).collect();
            assert!(now == lockfile, "{case}, {about}: {changed:#?}");
        };
        project.nub(&["ci"]);
        assert_eq!(project.load("all"), expected, "{case}, frozen");
        // An install takes the lockfile as well, and looks no package up.
        std::fs::remove_dir_all(project.dir.join("node_modules")).unwrap();
        registry.asked();
        project.nub_outside_ci(&["install"]);
        let asked = registry.asked();
        assert!(
            asked.iter().all(|it| it.ends_with(".tgz")),
            "{case}: {asked:?}"
        );
        assert_eq!(project.load("all"), expected, "{case}, again");
        keeps(&locked, "again");

        // Nub up to 0.11.8 recorded an absolute path of an archive as it was written.
        if manager.starts_with("npm") {
            let older = locked.replace("file:x.tgz", &format!("file:{dir}/x.tgz"));
            assert_ne!(older, locked);
            project.write(file, &older);
            project.nub(&["ci"]);
            assert_eq!(project.load("all"), expected, "{case}, older");
            keeps(&older, "older");
            project.nub_outside_ci(&["install"]);
            keeps(&locked, "corrected");
        }
    }
}

/// `remove` installs from the lockfile it has trimmed, unless that lacks more than what is
/// removed.
#[test]
fn a_removal_repairs_a_lockfile_that_lacks_what_the_project_asks_for() {
    let registry =
        Registry::start(
            &["leaf@1.0.0", "leaf@1.1.0", "gone@1.0.0"].map(|spec| Package {
                spec,
                ..Default::default()
            }),
        );
    for (manager, change) in [
        ("npm@12.2.3", json!({ "overrides": { "leaf": "1.0.0" } })),
        ("npm@12.2.3", json!({ "workspaces": ["empty"] })),
        ("bun@1.5.0", json!({ "workspaces": ["empty"] })),
    ] {
        let project = registry.project();
        let mut root = json!({ "name": "app", "packageManager": manager,
            "dependencies": { "leaf": "^1.0.0", "gone": "^1.0.0" } });
        project.write("package.json", &root.to_string());
        project.write(
            "empty/package.json",
            &json!({ "name": "empty" }).to_string(),
        );
        project.nub_outside_ci(&["install"]);
        root.as_object_mut()
            .unwrap()
            .extend(change.as_object().unwrap().clone());
        project.write("package.json", &root.to_string());
        project.nub_outside_ci(&["remove", "gone"]);
        project.nub(&["ci"]);
        let leaf = if change.get("overrides").is_some() {
            "1.0.0"
        } else {
            "1.1.0"
        };
        let version = project.load("leaf/package.json");
        assert!(
            version.contains(&format!("version: '{leaf}'")),
            "{manager}: {version}"
        );
    }
}

/// A git repository or an archive that the lockfile has below a package is installed by
/// every install, so a command that changes something else keeps it, as pnpm 10 and 12.22
/// do. What asks for it anew is refused. pnpm 11.29 and 12.23 refuse it in any case.
#[test]
fn a_locked_git_or_archive_dependency_stays_where_it_is() {
    let from = Registry::start(&["old@1.0.0", "new@1.0.0"].map(|spec| Package {
        spec,
        dependencies: &["leaf@^1.0.0"],
        source: "module.exports = 'its own';",
        ..Default::default()
    }));
    let archive =
        |name: &str| &*format!("{name}@{}{}", from.url, archive_path(name, "1.0.0")).leak();
    let repository = &*format!("old@{}", git_repo_of(&from, "old@1.0.0")).leak();
    let package = |spec, dependencies: &'static [&'static str]| Package {
        spec,
        dependencies,
        source: "module.exports = require('old');",
        ..Default::default()
    };
    let of_archive = &*vec![archive("old")].leak();
    let of_both = &*vec![archive("old"), archive("new")].leak();
    let registry = Registry::start(&[
        package("fetches@1.0.0", of_archive),
        package("fetches@1.1.0", of_archive),
        package("fetches@2.0.0", of_both),
        package("clones@1.0.0", &*vec![repository].leak()),
        Package {
            optional: of_archive,
            ..package("may-fetch@1.0.0", &[])
        },
        package("above@1.0.0", &["fetches@1.0.0"]),
        package("leaf@1.0.0", &[]),
        package("other@1.0.0", &[]),
        package("gone@1.0.0", &[]),
    ]);
    let names = ["fetches", "clones", "may-fetch"];
    let locked = json!({ "fetches": "1.0.0", "clones": "1.0.0", "may-fetch": "1.0.0" });
    let mut root = json!({ "dependencies": locked });
    root["dependencies"]["gone"] = "1.0.0".into();
    let depends = |on: &str| json!({ "dependencies": { on: "1.0.0" } });
    let (all_stay, all_refused) = ("", "blockExoticSubdeps: true\n");
    for (manager, setting, file, stays) in [
        ("npm@11.21.3", all_stay, "package-lock.json", true),
        ("bun@1.5.0", all_stay, "bun.lock", true),
        ("nub@0.12.0", all_stay, "nub.lock", true),
        ("pnpm@10.34.4", all_stay, "pnpm-lock.yaml", true),
        ("pnpm@10.34.4", all_refused, "pnpm-lock.yaml", false),
        ("pnpm@11.28.12", all_stay, "pnpm-lock.yaml", true),
        ("pnpm@11.29.1", all_stay, "pnpm-lock.yaml", false),
        ("pnpm@12.22.0", all_stay, "pnpm-lock.yaml", true),
        ("pnpm@12.30.1", all_stay, "pnpm-lock.yaml", false),
    ] {
        let project = registry.workspace(manager, &root, &[("one", json!({}))]);
        let manifest = project.read("package.json");
        let is_pnpm = manager.starts_with("pnpm");
        let yaml = is_pnpm.then(|| project.read("pnpm-workspace.yaml"));
        let npmrc = project.read(".npmrc");
        let set = |line: &str| match &yaml {
            Some(yaml) => project.write("pnpm-workspace.yaml", &format!("{yaml}{line}")),
            None => {
                let line = line.replace("blockExoticSubdeps: ", "block-exotic-subdeps=");
                project.write(".npmrc", &format!("{npmrc}{line}"));
            }
        };
        set("blockExoticSubdeps: false\n");
        project.nub(&["install"]);
        let lockfile = project.read(file);
        set(setting);
        let (one, new) = (project.member("one"), "packages/new/package.json");
        let run = |at: &Project, args: &[&str], is_new: &Value, lockfile: &str| {
            project.write("package.json", &manifest);
            project.write(file, lockfile);
            let member = json!({ "name": "one", "version": "1.0.0" }).to_string();
            one.write("package.json", &member);
            let _ = std::fs::remove_dir_all(project.dir.join("packages/new"));
            let _ = std::fs::remove_dir_all(project.dir.join("node_modules"));
            if let Some(fields) = is_new.as_object() {
                let mut member = json!({ "name": "new", "version": "1.0.0" });
                member.as_object_mut().unwrap().extend(fields.clone());
                project.write(new, &member.to_string());
            }
            from.asked();
            let out = at.command(args).env("CI", "false").output().unwrap();
            let stderr = one_line(&String::from_utf8_lossy(&out.stderr));
            (out.status.success(), stderr)
        };
        // Every line of the lockfile that has one of them.
        let sources = |lockfile: &str| -> Vec<String> {
            let is_theirs = |line: &&str| line.contains(&from.url) || line.contains("git+file:");
            let lines = lockfile.lines().filter(is_theirs);
            lines.map(|line| line.trim().to_string()).collect()
        };
        for (at, args, is_new) in [
            (&project, &["add", "-W", "other@1.0.0"][..], json!(null)),
            (&one, &["add", "other@1.0.0"], json!(null)),
            (&one, &["add", "fetches@1.0.0"], json!(null)),
            (&project, &["install"], depends("other")),
            (&project, &["install"], depends("clones")),
        ] {
            let case = format!("{manager}, {setting:?}, {args:?} with {is_new}");
            let resolves = [args, &["--lockfile-only"]].concat();
            for args in [resolves.as_slice(), args] {
                let (passes, stderr) = run(at, args, &is_new, &lockfile);
                assert_eq!(passes, stays, "{case}: {stderr}");
                if !stays {
                    assert!(stderr.contains("blockExoticSubdeps"), "{case}: {stderr}");
                    continue;
                }
                let now = project.read(file);
                assert_eq!(sources(&now), sources(&lockfile), "{case}\n{now}");
                if args == resolves {
                    assert_eq!(from.asked(), [""; 0], "{case}");
                }
            }
            for name in names.iter().filter(|_| stays) {
                assert_eq!(project.load(name), "its own", "{case}, {name}");
            }
        }
        for (at, args, is_new) in [
            (&project, &["add", "-W", "fetches@1.1.0"][..], json!(null)),
            (&project, &["add", "-W", "fetches@2.0.0"], json!(null)),
            (&project, &["update", "clones"], json!(null)),
            (&project, &["update", "fetches"], json!(null)),
            (&project, &["update", "old"], json!(null)),
            (
                &project,
                &["install"],
                json!({ "dependencies": { "fetches": "1.1.0" } }),
            ),
        ] {
            let (passes, stderr) = run(at, args, &is_new, &lockfile);
            let case = format!("{manager}, {setting:?}, {args:?} with {is_new}: {stderr}");
            assert!(!passes && stderr.contains("blockExoticSubdeps"), "{case}");
        }
        if stays {
            for (args, is_new) in [
                (&["remove", "gone"][..], json!(null)),
                (&["install"], depends("above")),
            ] {
                let (passes, stderr) = run(&project, args, &is_new, &lockfile);
                assert!(passes, "{manager}, {args:?} with {is_new}: {stderr}");
                assert_eq!(sources(&project.read(file)), sources(&lockfile));
            }
            // An update below the archive reads its `package.json` again, and it has to be
            // the locked archive.
            let (old, new) = (&from.integrity["old@1.0.0"], &from.integrity["new@1.0.0"]);
            for (locked, passes) in [
                (lockfile.clone(), true),
                (lockfile.replace(old, new), false),
            ] {
                let (updated, stderr) = run(&project, &["update", "leaf"], &json!(null), &locked);
                assert_eq!(updated, passes, "{manager}: {stderr}");
                assert!(
                    passes || stderr.contains("blockExoticSubdeps"),
                    "{manager}: {stderr}"
                );
            }
        }
    }
}

/// `allow-git` holds what the lockfile has as well, unlike `blockExoticSubdeps`.
#[test]
fn npm_12_has_the_last_word_on_a_locked_git_dependency() {
    let package = |spec, dependencies| Package {
        spec,
        dependencies,
        ..Default::default()
    };
    let from = Registry::start(&[package("old@1.0.0", &[])]);
    let repository = &*format!("old@{}", git_repo_of(&from, "old@1.0.0")).leak();
    let registry = Registry::start(&[
        package("clones@1.0.0", &*vec![repository].leak()),
        package("other@1.0.0", &[]),
    ]);
    let root = json!({ "dependencies": { "clones": "1.0.0" } });
    let project = registry.workspace("npm@12.2.3", &root, &[("one", json!({}))]);
    let npmrc = project.read(".npmrc");
    let set = |lines: &str| project.write(".npmrc", &format!("{npmrc}{lines}"));
    set("allow-git=all\nblock-exotic-subdeps=false\n");
    project.nub(&["install"]);
    for (setting, passes) in [
        ("", false),
        ("allow-git=root\n", false),
        ("allow-git=all\n", true),
    ] {
        set(setting);
        let add = project
            .member("one")
            .command(&["add", "other@1.0.0"])
            .output();
        let add = add.unwrap();
        let stderr = String::from_utf8_lossy(&add.stderr);
        assert_eq!(add.status.success(), passes, "{setting:?}: {stderr}");
        assert!(
            passes || stderr.contains("ERR_NUB_SOURCE_NOT_ALLOWED"),
            "{setting:?}: {stderr}"
        );
    }
}
