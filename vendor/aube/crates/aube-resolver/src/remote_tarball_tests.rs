//! A package fetched from a tarball URL resolves like its registry copy
//! would: optional deps (platform-filtered), peers and platform fields.

use super::*;
use crate::tests::make_packument;
use aube_lockfile::{LockedPackage, LockfileGraph};
use aube_manifest::PackageJson;
use std::collections::BTreeMap;
use std::sync::Mutex;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

fn tgz(manifest: serde_json::Value, padding: usize) -> Vec<u8> {
    let mut builder = tar::Builder::new(Vec::new());
    let mut add = |path: &str, data: &[u8]| {
        let mut header = tar::Header::new_gnu();
        header.set_size(data.len() as u64);
        header.set_mode(0o644);
        header.set_cksum();
        builder.append_data(&mut header, path, data).unwrap();
    };
    add("package/package.json", manifest.to_string().as_bytes());
    if padding > 0 {
        add("package/native.node", &vec![0_u8; padding]);
    }
    let tar = builder.into_inner().unwrap();
    let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::none());
    std::io::Write::write_all(&mut gz, &tar).unwrap();
    gz.finish().unwrap()
}

struct Fixture {
    base: String,
    /// Request paths whose whole body reached the client.
    completed: Arc<Mutex<Vec<String>>>,
    server: tokio::task::JoinHandle<()>,
}

/// `parent` (a URL tarball) with three URL-tarball optionals — one any
/// platform can use, one for an OS nothing runs, padded to 32 MiB so a
/// full download is observable, and one for that OS whose connection
/// drops after the manifest — plus a required peer and an optional
/// meta-only peer. `peer-a` itself comes from the registry.
async fn fixture() -> Fixture {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let mut routes: BTreeMap<String, Vec<u8>> = BTreeMap::new();
    routes.insert(
        "/parent.tgz".to_string(),
        tgz(
            serde_json::json!({
                "name": "parent",
                "version": "1.0.0",
                "optionalDependencies": {
                    "native-any": format!("{base}/native-any.tgz"),
                    "native-elsewhere": format!("{base}/native-elsewhere.tgz"),
                    "native-broken": format!("{base}/native-broken.tgz"),
                    "opt-registry": "^1.0.0",
                },
                "peerDependencies": { "peer-a": "^1.0.0" },
                "peerDependenciesMeta": { "peer-opt": { "optional": true } },
            }),
            0,
        ),
    );
    routes.insert(
        "/native-any.tgz".to_string(),
        tgz(
            serde_json::json!({ "name": "native-any", "version": "1.0.0" }),
            0,
        ),
    );
    routes.insert(
        "/native-elsewhere.tgz".to_string(),
        tgz(
            serde_json::json!({
                "name": "native-elsewhere",
                "version": "1.0.0",
                "os": ["plan9"],
            }),
            32 << 20,
        ),
    );
    routes.insert(
        "/native-broken.tgz".to_string(),
        tgz(
            serde_json::json!({
                "name": "native-broken",
                "version": "1.0.0",
                "os": ["plan9"],
            }),
            1 << 20,
        ),
    );
    routes.insert(
        "/opt-registry".to_string(),
        serde_json::to_vec(&make_packument("opt-registry", &["1.0.0"], "1.0.0")).unwrap(),
    );
    routes.insert(
        "/peer-a.tgz".to_string(),
        tgz(
            serde_json::json!({ "name": "peer-a", "version": "1.0.0" }),
            0,
        ),
    );
    // Two packages named `mid`. Both have `needs-a`, but only one its `peer-a`,
    // and a `peer-u` that is not on the registry.
    routes.insert(
        "/peer-u.tgz".to_string(),
        tgz(
            serde_json::json!({ "name": "peer-u", "version": "1.0.0" }),
            0,
        ),
    );
    let peer = r#""peerDependencies": { "peer-a": "^1.0.0" }"#;
    for (file, name, fields) in [
        ("needs-a", "needs-a", peer.to_string()),
        ("also-needs-a", "also-needs-a", peer.to_string()),
        ("needs-u", "needs-u", peer.replace("peer-a", "peer-u")),
        (
            "mid-with-a",
            "mid",
            format!(
                r#""dependencies": {{ "peer-a": "{base}/peer-a.tgz", "needs-a": "{base}/needs-a.tgz", "peer-u": "{base}/peer-u.tgz", "needs-u": "{base}/needs-u.tgz" }}"#
            ),
        ),
        (
            "mid-without-a",
            "mid",
            format!(
                r#""dependencies": {{ "needs-a": "{base}/needs-a.tgz", "also-needs-a": "{base}/also-needs-a.tgz" }}"#
            ),
        ),
        (
            "left",
            "left",
            format!(r#""dependencies": {{ "mid": "{base}/mid-with-a.tgz" }}"#),
        ),
        (
            "right",
            "right",
            format!(r#""dependencies": {{ "mid": "{base}/mid-without-a.tgz" }}"#),
        ),
    ] {
        let manifest = format!(r#"{{ "name": "{name}", "version": "1.0.0", {fields} }}"#);
        let manifest = serde_json::from_str(&manifest).unwrap();
        routes.insert(format!("/{file}.tgz"), tgz(manifest, 0));
    }
    routes.insert(
        "/peer-a".to_string(),
        serde_json::to_vec(&make_packument("peer-a", &["1.0.0"], "1.0.0")).unwrap(),
    );

    let routes = Arc::new(routes);
    let completed = Arc::new(Mutex::new(Vec::new()));
    let done = completed.clone();
    let server = tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            let routes = routes.clone();
            let done = done.clone();
            tokio::spawn(async move {
                let mut buf = [0_u8; 4096];
                let n = socket.read(&mut buf).await.unwrap_or(0);
                let request = String::from_utf8_lossy(&buf[..n]);
                let path = request.split(' ').nth(1).unwrap_or("/").to_string();
                let Some(body) = routes.get(&path) else {
                    let _ = socket
                        .write_all(b"HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\n\r\n")
                        .await;
                    return;
                };
                let head = format!(
                    "HTTP/1.1 200 OK\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                    body.len()
                );
                if socket.write_all(head.as_bytes()).await.is_err() {
                    return;
                }
                // Serves the manifest, then drops the connection mid-body.
                let body = if path == "/native-broken.tgz" {
                    &body[..64 * 1024]
                } else {
                    &body[..]
                };
                for chunk in body.chunks(64 * 1024) {
                    if socket.write_all(chunk).await.is_err() {
                        return;
                    }
                }
                if body.len() == routes[&path].len() {
                    done.lock().unwrap().push(path);
                }
            });
        }
    });
    Fixture {
        base,
        completed,
        server,
    }
}

fn client(fx: &Fixture) -> Arc<aube_registry::client::RegistryClient> {
    use aube_registry::config::{FetchPolicy, NpmConfig, normalize_registry_url_pub};
    // No retries: the truncated tarball would otherwise sit through the
    // client's backoff before its failure reaches the resolver.
    Arc::new(
        aube_registry::client::RegistryClient::from_config_with_policy(
            NpmConfig {
                registry: normalize_registry_url_pub(&format!("{}/", fx.base)),
                ..Default::default()
            },
            FetchPolicy {
                retries: 0,
                ..Default::default()
            },
        ),
    )
}

async fn resolve(fx: &Fixture, accept_all: bool) -> LockfileGraph {
    resolve_all(fx, accept_all, &["parent"]).await
}

async fn resolve_all(fx: &Fixture, accept_all: bool, names: &[&str]) -> LockfileGraph {
    let mut resolver = Resolver::new(client(fx))
        .with_supported_architectures(SupportedArchitectures {
            accept_all,
            ..Default::default()
        })
        .with_dependency_policy(DependencyPolicy {
            block_exotic_subdeps: false,
            ..Default::default()
        });
    let mut manifest = PackageJson::default();
    for name in names {
        manifest
            .dependencies
            .insert(name.to_string(), format!("{}/{name}.tgz", fx.base));
    }
    resolver.resolve(&manifest, None).await.unwrap()
}

fn package<'a>(graph: &'a LockfileGraph, name: &str) -> Option<&'a LockedPackage> {
    graph.packages.values().find(|p| p.name == name)
}

#[tokio::test]
async fn url_tarball_optionals_and_peers_resolve_like_registry_ones() {
    let fx = fixture().await;
    let graph = resolve(&fx, false).await;

    let parent = package(&graph, "parent").expect("parent resolved");
    assert!(
        parent.optional_dependencies.contains_key("native-any"),
        "host-compatible URL optional is wired as optional: {:?}",
        parent.optional_dependencies
    );
    assert!(package(&graph, "native-any").is_some());
    assert_eq!(
        parent
            .optional_dependencies
            .get("opt-registry")
            .map(String::as_str),
        Some("1.0.0"),
        "a registry optional of a URL package resolves to a pin"
    );
    assert_eq!(
        parent
            .declared_dependencies
            .get("opt-registry")
            .map(String::as_str),
        Some("^1.0.0"),
        "the manifest's declared range survives for the npm / bun / yarn writers"
    );
    assert!(
        package(&graph, "native-elsewhere").is_none(),
        "an optional for another OS is dropped when the lockfile is host-only"
    );

    assert_eq!(
        parent.peer_dependencies.get("peer-a").map(String::as_str),
        Some("^1.0.0")
    );
    assert!(parent.peer_dependencies_meta["peer-opt"].optional);
    assert!(
        parent.dependencies.contains_key("peer-a"),
        "the auto-installed peer is linked beside the package: {:?}",
        parent.dependencies
    );
    assert!(
        parent.dep_path.contains("(peer-a@1.0.0)"),
        "the peer lands in the dep_path suffix: {}",
        parent.dep_path
    );

    assert!(
        !fx.completed
            .lock()
            .unwrap()
            .contains(&"/native-elsewhere.tgz".to_string()),
        "the other-OS tarball was downloaded in full"
    );
    fx.server.abort();
}

#[tokio::test]
async fn portable_lockfile_records_other_platform_url_optionals_with_integrity() {
    // A URL tarball's integrity exists only in its bytes, so a lockfile
    // meant for every platform downloads each variant once, as npm and
    // pnpm do. An entry without integrity is refused by the strict reader.
    let fx = fixture().await;
    let graph = resolve(&fx, true).await;

    let elsewhere = package(&graph, "native-elsewhere").expect("other-OS variant recorded");
    assert!(
        elsewhere.integrity.is_some(),
        "the recorded variant carries its integrity"
    );
    assert_eq!(elsewhere.os.as_slice(), ["plan9".to_string()]);
    assert!(
        package(&graph, "native-broken").is_none(),
        "an optional whose download fails is skipped, not fatal"
    );
    assert!(package(&graph, "native-any").unwrap().integrity.is_some());
    fx.server.abort();
}

/// The copy of a peer that a package's own parent takes from a URL is the one it
/// gets below that parent, and only there: another parent of the same name and
/// version leaves it the registry's.
#[tokio::test]
async fn a_peer_the_parent_takes_from_a_url_is_provided() {
    let fx = fixture().await;
    let graph = resolve_all(&fx, false, &["left", "right"]).await;

    let below = |project: &str, name: &str, peer: &str| {
        let mid = &package(&graph, project).unwrap().dependencies["mid"];
        let mid = &graph.packages[&graph.edge_target("mid", mid).unwrap()];
        let needs = graph.edge_target(name, &mid.dependencies[name]).unwrap();
        let tail = &graph.packages[&needs].dependencies[peer];
        let provider = &graph.packages[&graph.edge_target(peer, tail).unwrap()];
        provider.local_source.is_some()
    };
    assert!(below("left", "needs-a", "peer-a"));
    assert!(below("left", "needs-u", "peer-u"));
    assert!(!below("right", "needs-a", "peer-a"));
    assert!(!below("right", "also-needs-a", "peer-a"));

    assert_eq!(crate::detect_unmet_peers(&graph), []);
    let mut graph = graph;
    for pkg in graph.packages.values_mut() {
        if pkg.name == "peer-u" {
            pkg.version = "2.0.0".to_string();
        }
    }
    let unmet = crate::detect_unmet_peers(&graph);
    let found: Vec<_> = unmet.iter().map(|peer| peer.found.as_deref()).collect();
    assert_eq!(found, [Some("2.0.0")]);
    fx.server.abort();
}

/// A member's missing peer takes the copy the workspace root has from a URL, though
/// another member brings the same version from the registry.
#[tokio::test]
async fn a_members_peer_takes_the_url_copy_of_the_root() {
    let fx = fixture().await;
    let url = |name: &str| format!("{}/{name}.tgz", fx.base);
    let manifests = [
        (".", "peer-a", url("peer-a")),
        ("app", "needs-a", url("needs-a")),
        ("other", "peer-a", "1.0.0".to_string()),
    ]
    .map(|(path, name, spec)| {
        let mut manifest = PackageJson::default();
        manifest.dependencies.insert(name.to_string(), spec);
        (path.to_string(), manifest)
    });
    let graph = Resolver::new(client(&fx))
        .resolve_workspace(&manifests, None, &Default::default())
        .await
        .unwrap();

    let needs = package(&graph, "needs-a").unwrap();
    let provider = graph.edge_target("peer-a", &needs.dependencies["peer-a"]);
    assert_eq!(provider.unwrap(), graph.importers["."][0].dep_path);
    fx.server.abort();
}

// A registry package's lockfile edge to a peer holds what the peer resolved to,
// here the URL the root pins it to. Reusing the lockfile read that edge as the
// package's own URL dependency, which `blockExoticSubdeps` refuses, so every
// resolve after the first failed (nubjs/nub#1108).
#[tokio::test]
async fn a_peer_the_root_pins_to_a_url_does_not_block_the_next_resolve() {
    let fx = fixture().await;
    let url = format!("{}/peer-a.tgz", fx.base);
    let lockfile = format!(
        r#"lockfileVersion: '9.0'

importers:

  .:
    dependencies:
      consumer:
        specifier: 1.0.0
        version: 1.0.0(peer-a@{url})
      peer-a:
        specifier: {url}
        version: {url}

packages:

  consumer@1.0.0:
    resolution: {{integrity: sha512-consumer}}
    peerDependencies:
      peer-a: ^1.0.0

  peer-a@{url}:
    resolution: {{integrity: sha512-peer-a, tarball: {url}}}
    version: 1.0.0

snapshots:

  consumer@1.0.0(peer-a@{url}):
    dependencies:
      peer-a: {url}

  peer-a@{url}: {{}}
"#
    );
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("pnpm-lock.yaml");
    std::fs::write(&path, lockfile).unwrap();
    let existing = aube_lockfile::pnpm::parse(&path).unwrap();

    let mut consumer = make_packument("consumer", &["1.0.0"], "1.0.0");
    consumer
        .versions
        .get_mut("1.0.0")
        .unwrap()
        .peer_dependencies
        .insert("peer-a".to_string(), "^1.0.0".to_string());
    let mut resolver = Resolver::new(client(&fx));
    resolver
        .cache
        .insert(RegistryPackage::configured("consumer"), consumer);
    let mut manifest = PackageJson::default();
    manifest
        .dependencies
        .insert("peer-a".to_string(), url.clone());
    manifest
        .dependencies
        .insert("consumer".to_string(), "1.0.0".to_string());

    let graph = resolver
        .resolve(&manifest, Some(&existing))
        .await
        .expect("the consumer's peer edge is not a dependency of its own");

    let peer = package(&graph, "peer-a").expect("peer-a resolved");
    assert!(
        matches!(&peer.local_source, Some(LocalSource::RemoteTarball(t)) if t.url == url),
        "the peer is the root's URL package: {:?}",
        peer.local_source
    );
    let consumer = package(&graph, "consumer").expect("consumer resolved");
    assert!(
        consumer.dependencies.contains_key("peer-a"),
        "the consumer's peer is linked beside it: {:?}",
        consumer.dependencies
    );
    fx.server.abort();
}

// A URL the lockfile pins with an integrity, whose bytes the store still
// holds, resolves from the store instead of being downloaded on every
// resolve (nubjs/nub#1192).
#[tokio::test]
async fn a_locked_url_tarball_in_the_store_resolves_without_a_download() {
    let fx = fixture().await;
    let url = format!("{}/native-any.tgz", fx.base);
    let mut manifest = PackageJson::default();
    manifest
        .dependencies
        .insert("native-any".to_string(), url.clone());
    let downloads = || {
        fx.completed
            .lock()
            .unwrap()
            .iter()
            .filter(|p| *p == "/native-any.tgz")
            .count()
    };

    let first = Resolver::new(client(&fx))
        .resolve(&manifest, None)
        .await
        .unwrap();
    let locked = package(&first, "native-any").expect("resolved");
    let integrity = locked.integrity.clone().expect("integrity recorded");

    // What the install leaves in the store after importing the tarball.
    let dir = tempfile::tempdir().unwrap();
    let store = aube_store::Store::at(dir.path().join("files"));
    store.prepare_for_write().unwrap();
    let bytes = tgz(
        serde_json::json!({ "name": "native-any", "version": "1.0.0" }),
        0,
    );
    assert_eq!(aube_store::sha512_integrity(&bytes), integrity);
    let index = store.import_tarball(&bytes).unwrap();
    store
        .save_index("native-any", &locked.version, Some(&integrity), &index)
        .unwrap();

    Resolver::new(client(&fx))
        .resolve(&manifest, Some(&first))
        .await
        .unwrap();
    assert_eq!(downloads(), 2, "without a store the tarball is downloaded");

    let second = Resolver::new(client(&fx))
        .with_store(store)
        .resolve(&manifest, Some(&first))
        .await
        .unwrap();
    assert_eq!(downloads(), 2, "the store answered for the locked tarball");
    let resolved = package(&second, "native-any").expect("resolved");
    assert_eq!(resolved.integrity.as_deref(), Some(integrity.as_str()));
    assert!(
        matches!(&resolved.local_source, Some(LocalSource::RemoteTarball(t)) if t.url == url),
        "{:?}",
        resolved.local_source
    );
    fx.server.abort();
}
