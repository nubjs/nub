use super::layout::package_name_from_install_path;
use super::source::local_git_source_from_resolved;
use super::*;
use crate::{
    DepType, DirectDep, DriftStatus, Error, GitSource, LocalSource, LockedPackage, LockfileGraph,
    LockfileKind,
};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// Test shim shadowing the manifest-taking `read::parse`. Every v2/v3
/// reader test predates the manifest param (consulted only on the
/// legacy `<v2` path), so default it. Legacy-path tests below call
/// `super::read::parse` with an explicit manifest. A local item beats
/// the `use super::*` glob import, so this requires no churn at the 30+
/// existing call sites.
fn from_disk(path: &Path) -> Option<aube_manifest::PackageJson> {
    aube_manifest::PackageJson::from_path(path).ok()
}

fn parse(path: &Path) -> Result<LockfileGraph, Error> {
    super::read::parse(path, &aube_manifest::PackageJson::default())
}

#[test]
fn test_package_name_from_install_path() {
    assert_eq!(
        package_name_from_install_path("node_modules/foo"),
        Some("foo".to_string())
    );
    assert_eq!(
        package_name_from_install_path("node_modules/@scope/pkg"),
        Some("@scope/pkg".to_string())
    );
    assert_eq!(
        package_name_from_install_path("node_modules/foo/node_modules/bar"),
        Some("bar".to_string())
    );
    assert_eq!(
        package_name_from_install_path("node_modules/foo/node_modules/@scope/pkg"),
        Some("@scope/pkg".to_string())
    );
}

#[test]
fn test_parse_simple() {
    let tmp = tempfile::NamedTempFile::new().unwrap();
    let content = r#"{
            "name": "test",
            "version": "1.0.0",
            "lockfileVersion": 3,
            "packages": {
                "": {
                    "name": "test",
                    "version": "1.0.0",
                    "dependencies": { "foo": "^1.0.0" },
                    "devDependencies": { "bar": "^2.0.0" }
                },
                "node_modules/foo": {
                    "version": "1.2.3",
                    "integrity": "sha512-aaa",
                    "dependencies": { "nested": "^3.0.0" }
                },
                "node_modules/nested": {
                    "version": "3.1.0",
                    "integrity": "sha512-bbb"
                },
                "node_modules/bar": {
                    "version": "2.5.0",
                    "integrity": "sha512-ccc",
                    "dev": true
                }
            }
        }"#;
    std::fs::write(tmp.path(), content).unwrap();

    let graph = parse(tmp.path()).unwrap();

    assert_eq!(graph.packages.len(), 3);
    assert!(graph.packages.contains_key("foo@1.2.3"));
    assert!(graph.packages.contains_key("nested@3.1.0"));
    assert!(graph.packages.contains_key("bar@2.5.0"));

    let foo = &graph.packages["foo@1.2.3"];
    assert_eq!(foo.integrity.as_deref(), Some("sha512-aaa"));
    // `LockedPackage.dependencies` values are dep_path *tails* (the
    // substring after `<name>@`), not full dep_paths — matches the
    // pnpm parser and the linker's sibling-symlink builder.
    assert_eq!(
        foo.dependencies.get("nested").map(String::as_str),
        Some("3.1.0")
    );

    let root = graph.importers.get(".").unwrap();
    assert_eq!(root.len(), 2);
    let foo_dep = root.iter().find(|d| d.name == "foo").unwrap();
    assert_eq!(foo_dep.dep_type, DepType::Production);
    // The declared range from the root entry's `dependencies` value
    // must survive as the importer specifier — the pnpm writer needs it
    // to emit a non-empty `specifiers:` map, or pnpm frozen-install
    // rejects the converted lockfile.
    assert_eq!(foo_dep.specifier.as_deref(), Some("^1.0.0"));
    let bar_dep = root.iter().find(|d| d.name == "bar").unwrap();
    assert_eq!(bar_dep.dep_type, DepType::Dev);
    assert_eq!(bar_dep.specifier.as_deref(), Some("^2.0.0"));
}

#[test]
fn test_parse_root_specifiers_drive_drift() {
    let tmp = tempfile::NamedTempFile::new().unwrap();
    let content = r#"{
            "name": "test",
            "version": "1.0.0",
            "lockfileVersion": 3,
            "packages": {
                "": {
                    "name": "test",
                    "version": "1.0.0",
                    "dependencies": { "@raycast/api": "^1.104.13" }
                },
                "node_modules/@raycast/api": {
                    "version": "1.104.20",
                    "integrity": "sha512-aaa"
                }
            }
        }"#;
    std::fs::write(tmp.path(), content).unwrap();

    let graph = parse(tmp.path()).unwrap();
    let root = &graph.importers["."];
    let raycast = root.iter().find(|d| d.name == "@raycast/api").unwrap();
    assert_eq!(raycast.specifier.as_deref(), Some("^1.104.13"));

    let manifest = aube_manifest::PackageJson {
        dependencies: [("@vicinae/api".to_string(), "^0.21.5".to_string())]
            .into_iter()
            .collect(),
        ..Default::default()
    };
    assert_eq!(
        graph.check_drift_for_kind(
            &manifest,
            &BTreeMap::new(),
            &[],
            &BTreeMap::new(),
            LockfileKind::Npm,
        ),
        DriftStatus::Stale {
            reason: "manifest adds @vicinae/api@^0.21.5".to_string()
        }
    );
}

/// `npm install --prefix <proj>` invoked from a different cwd writes
/// every `packages` key as a climb back to the project
/// (`../../../abs/proj/node_modules/foo`) instead of the canonical
/// `node_modules/foo`. The reader must normalize those so root direct
/// deps still resolve — otherwise importers come out empty, which
/// produced a pnpm-lock with an empty `specifiers:` map (pnpm frozen
/// install rejects it) and a bun.lock with `"packages": {}` (bun
/// `InvalidPackageInfo`). Regression guard for the cross-format
/// conversion harness (`tests/conversion/run.sh`, npm→pnpm + npm→bun).
#[test]
fn prefix_install_climb_paths_still_populate_importers_and_packages() {
    let tmp = tempfile::NamedTempFile::new().unwrap();
    let content = r#"{
            "name": "test",
            "version": "1.0.0",
            "lockfileVersion": 3,
            "packages": {
                "": {
                    "name": "test",
                    "version": "1.0.0",
                    "dependencies": { "foo": "^1.0.0" },
                    "devDependencies": { "bar": "^2.0.0" }
                },
                "../../../abs/path/proj/node_modules/foo": {
                    "version": "1.2.3",
                    "integrity": "sha512-aaa",
                    "dependencies": { "nested": "^3.0.0" }
                },
                "../../../abs/path/proj/node_modules/nested": {
                    "version": "3.1.0",
                    "integrity": "sha512-bbb"
                },
                "../../../abs/path/proj/node_modules/bar": {
                    "version": "2.5.0",
                    "integrity": "sha512-ccc"
                }
            }
        }"#;
    std::fs::write(tmp.path(), content).unwrap();

    let graph = parse(tmp.path()).unwrap();

    // Package resolution (version + integrity) lands under the
    // canonical name@version key — what the bun writer needs.
    assert_eq!(graph.packages.len(), 3);
    assert_eq!(
        graph.packages["foo@1.2.3"].integrity.as_deref(),
        Some("sha512-aaa")
    );
    // Transitive resolution survives the climb-prefix walk too.
    assert_eq!(
        graph.packages["foo@1.2.3"]
            .dependencies
            .get("nested")
            .map(String::as_str),
        Some("3.1.0")
    );

    // Root importer direct deps resolve, carrying their dep_path and
    // declared specifier — what the pnpm writer needs.
    let root = graph.importers.get(".").unwrap();
    assert_eq!(root.len(), 2);
    let foo_dep = root.iter().find(|d| d.name == "foo").unwrap();
    assert_eq!(foo_dep.dep_path, "foo@1.2.3");
    assert_eq!(foo_dep.specifier.as_deref(), Some("^1.0.0"));
    let bar_dep = root.iter().find(|d| d.name == "bar").unwrap();
    assert_eq!(bar_dep.dep_type, DepType::Dev);
    assert_eq!(bar_dep.specifier.as_deref(), Some("^2.0.0"));
}

#[test]
fn test_parse_git_resolved_package() {
    let tmp = tempfile::NamedTempFile::new().unwrap();
    let sha = "abcdef1234567890abcdef1234567890abcdef12";
    let content = format!(
        r#"{{
            "name": "test",
            "version": "1.0.0",
            "lockfileVersion": 2,
            "packages": {{
                "": {{
                    "name": "test",
                    "version": "1.0.0",
                    "dependencies": {{ "git-only": "github:owner/repo#{sha}" }}
                }},
                "node_modules/git-only": {{
                    "version": "1.2.3",
                    "resolved": "git+ssh://git@github.com/owner/repo.git#{sha}",
                    "integrity": "sha512-aaa"
                }}
            }}
        }}"#
    );
    std::fs::write(tmp.path(), content).unwrap();

    let graph = parse(tmp.path()).unwrap();
    let root = &graph.importers["."];
    assert_eq!(root.len(), 1);
    assert_eq!(root[0].name, "git-only");
    assert!(!graph.packages.contains_key("git-only@1.2.3"));

    let pkg = &graph.packages[&root[0].dep_path];
    assert_eq!(pkg.name, "git-only");
    assert_eq!(pkg.version, "1.2.3");
    assert_eq!(pkg.integrity.as_deref(), Some("sha512-aaa"));
    assert!(pkg.tarball_url.is_none());

    let Some(LocalSource::Git(git)) = &pkg.local_source else {
        panic!("expected git local source, got {:?}", pkg.local_source);
    };
    assert_eq!(git.url, "ssh://git@github.com/owner/repo.git");
    assert_eq!(git.committish.as_deref(), Some(sha));
    assert_eq!(git.resolved, sha);
}

#[test]
fn test_unpinned_git_resolved_url_is_not_locked_git_source() {
    assert!(local_git_source_from_resolved("git+https://github.com/owner/repo.git").is_none());
}

#[test]
fn test_write_preserves_git_resolved_url() {
    let sha = "abcdef1234567890abcdef1234567890abcdef12";
    let mut graph = LockfileGraph::default();
    let local = LocalSource::Git(GitSource {
        url: "ssh://git@github.com/owner/repo.git".to_string(),
        committish: Some(sha.to_string()),
        resolved: sha.to_string(),
        integrity: None,
        subpath: None,
    });
    let dep_path = local.dep_path("git-only");
    graph.packages.insert(
        dep_path.clone(),
        LockedPackage {
            name: "git-only".to_string(),
            version: "1.2.3".to_string(),
            dep_path: dep_path.clone(),
            local_source: Some(local),
            ..Default::default()
        },
    );
    graph.importers.insert(
        ".".to_string(),
        vec![DirectDep {
            name: "git-only".to_string(),
            dep_path,
            dep_type: DepType::Production,
            specifier: Some(format!("github:owner/repo#{sha}")),
        }],
    );

    let manifest = aube_manifest::PackageJson {
        name: Some("test".to_string()),
        version: Some("1.0.0".to_string()),
        dependencies: [("git-only".to_string(), format!("github:owner/repo#{sha}"))]
            .into_iter()
            .collect(),
        ..Default::default()
    };
    let out = tempfile::NamedTempFile::new().unwrap();
    write(out.path(), &graph, &manifest).unwrap();

    let body = std::fs::read_to_string(out.path()).unwrap();
    assert!(
        body.contains(&format!(
            "\"resolved\": \"git+ssh://git@github.com/owner/repo.git#{sha}\""
        )),
        "expected git resolved URL emitted; got:\n{body}"
    );

    let reparsed = parse(out.path()).unwrap();
    let pkg = &reparsed.packages[&graph.importers["."][0].dep_path];
    assert!(matches!(pkg.local_source, Some(LocalSource::Git(_))));
}

// npm canonicalizes a hosted git dep's `resolved` to the provider's
// sshurl form no matter what protocol the spec used — `github:owner/
// repo#tag` and `git+https://github.com/owner/repo.git#tag` both land
// as `git+ssh://git@github.com/owner/repo.git#<sha>` (verified against
// npm 11.13.0). The resolver stores the https clone URL for the
// `github:` shorthand, so the writer must re-derive the canonical form
// or `npm install` rewrites the line on its first run.
#[test]
fn test_write_canonicalizes_hosted_git_resolved_to_sshurl() {
    let sha = "1c6264b795492e8fdecbc82cb8802fcfbfc08d26";
    let mut graph = LockfileGraph::default();
    let local = LocalSource::Git(GitSource {
        url: "https://github.com/vercel/ms.git".to_string(),
        committish: Some("2.1.3".to_string()),
        resolved: sha.to_string(),
        integrity: None,
        subpath: None,
    });
    let dep_path = local.dep_path("ms");
    graph.packages.insert(
        dep_path.clone(),
        LockedPackage {
            name: "ms".to_string(),
            version: "2.1.3".to_string(),
            dep_path: dep_path.clone(),
            local_source: Some(local),
            ..Default::default()
        },
    );
    graph.importers.insert(
        ".".to_string(),
        vec![DirectDep {
            name: "ms".to_string(),
            dep_path,
            dep_type: DepType::Production,
            specifier: Some("github:vercel/ms#2.1.3".to_string()),
        }],
    );

    let manifest = aube_manifest::PackageJson {
        name: Some("test".to_string()),
        version: Some("1.0.0".to_string()),
        dependencies: [("ms".to_string(), "github:vercel/ms#2.1.3".to_string())]
            .into_iter()
            .collect(),
        ..Default::default()
    };
    let out = tempfile::NamedTempFile::new().unwrap();
    write(out.path(), &graph, &manifest).unwrap();

    let body = std::fs::read_to_string(out.path()).unwrap();
    assert!(
        body.contains(&format!(
            "\"resolved\": \"git+ssh://git@github.com/vercel/ms.git#{sha}\""
        )),
        "hosted git resolved URL must use npm's canonical sshurl form; got:\n{body}"
    );

    // A non-hosted git URL keeps its stored form — only the three
    // hosted providers get the sshurl identity.
    let self_hosted = LocalSource::Git(GitSource {
        url: "https://git.example.com/owner/repo.git".to_string(),
        committish: None,
        resolved: sha.to_string(),
        integrity: None,
        subpath: None,
    });
    let pkg = LockedPackage {
        name: "repo".to_string(),
        version: "1.0.0".to_string(),
        dep_path: self_hosted.dep_path("repo"),
        local_source: Some(self_hosted),
        ..Default::default()
    };
    assert_eq!(
        super::source::npm_resolved_field(&pkg).as_deref(),
        Some(format!("git+https://git.example.com/owner/repo.git#{sha}").as_str())
    );
}

// Upstream #857 reclassified github/gitlab/bitbucket-shorthand git deps
// to resolve via a codeload archive — `LocalSource::RemoteTarball { url:
// "https://codeload.github.com/<o>/<r>/tar.gz/<sha>", git_hosted: true }`
// rather than `LocalSource::Git`. The npm writer must still (a) PLACE the
// dep in the lockfile (the bug: it was dropped, so `npm ci` rejected the
// lock with `Missing: ms from lock file`) and (b) emit npm's canonical
// `git+ssh://…#<sha>` resolved field, NOT the codeload archive URL.
#[test]
fn test_write_places_git_hosted_codeload_dep_with_sshurl_resolved() {
    let sha = "1c6264b795492e8fdecbc82cb8802fcfbfc08d26";
    let codeload = format!("https://codeload.github.com/vercel/ms/tar.gz/{sha}");
    let local = LocalSource::RemoteTarball(crate::RemoteTarballSource {
        url: codeload.clone(),
        integrity: "sha512-deadbeef".to_string(),
        git_hosted: true,
    });
    let dep_path = local.dep_path("ms");
    let mut graph = LockfileGraph::default();
    graph.packages.insert(
        dep_path.clone(),
        LockedPackage {
            name: "ms".to_string(),
            version: "2.1.3".to_string(),
            dep_path: dep_path.clone(),
            tarball_url: Some(codeload),
            local_source: Some(local),
            ..Default::default()
        },
    );
    graph.importers.insert(
        ".".to_string(),
        vec![DirectDep {
            name: "ms".to_string(),
            dep_path,
            dep_type: DepType::Production,
            specifier: Some("github:vercel/ms#2.1.3".to_string()),
        }],
    );

    let manifest = aube_manifest::PackageJson {
        name: Some("test".to_string()),
        version: Some("1.0.0".to_string()),
        dependencies: [("ms".to_string(), "github:vercel/ms#2.1.3".to_string())]
            .into_iter()
            .collect(),
        ..Default::default()
    };
    let out = tempfile::NamedTempFile::new().unwrap();
    write(out.path(), &graph, &manifest).unwrap();
    let body = std::fs::read_to_string(out.path()).unwrap();

    assert!(
        body.contains("\"node_modules/ms\""),
        "git-hosted codeload dep must be placed in the lockfile; got:\n{body}"
    );
    assert!(
        body.contains(&format!(
            "\"resolved\": \"git+ssh://git@github.com/vercel/ms.git#{sha}\""
        )),
        "git-hosted codeload dep must emit npm's canonical sshurl, not the codeload URL; got:\n{body}"
    );
    assert!(
        !body.contains("codeload.github.com"),
        "the codeload archive URL must NOT leak into the npm resolved field; got:\n{body}"
    );
}

// `npm_resolved_field` inverts each provider's codeload archive form back
// to the canonical sshurl. A plain (non-git) remote tarball, and a
// git-hosted URL whose shape isn't a recognized pinned archive, must NOT
// be turned into a git resolved field — they fall through to the
// `tarball_url`/None paths unchanged.
#[test]
fn test_npm_resolved_field_inverts_codeload_per_host() {
    let sha = "1c6264b795492e8fdecbc82cb8802fcfbfc08d26";
    let field = |url: &str, git_hosted: bool| {
        let local = LocalSource::RemoteTarball(crate::RemoteTarballSource {
            url: url.to_string(),
            integrity: String::new(),
            git_hosted,
        });
        let pkg = LockedPackage {
            name: "pkg".to_string(),
            version: "1.0.0".to_string(),
            dep_path: local.dep_path("pkg"),
            tarball_url: Some(url.to_string()),
            local_source: Some(local),
            ..Default::default()
        };
        super::source::npm_resolved_field(&pkg)
    };

    assert_eq!(
        field(
            &format!("https://codeload.github.com/vercel/ms/tar.gz/{sha}"),
            true
        )
        .as_deref(),
        Some(format!("git+ssh://git@github.com/vercel/ms.git#{sha}").as_str())
    );
    assert_eq!(
        field(
            &format!("https://gitlab.com/o/r/-/archive/{sha}/r-{sha}.tar.gz"),
            true
        )
        .as_deref(),
        Some(format!("git+ssh://git@gitlab.com/o/r.git#{sha}").as_str())
    );
    assert_eq!(
        field(&format!("https://bitbucket.org/o/r/get/{sha}.tar.gz"), true).as_deref(),
        Some(format!("git+ssh://git@bitbucket.org/o/r.git#{sha}").as_str())
    );

    // Non-git remote tarball: keep its tarball URL, never a git form.
    let plain = "https://registry.example.com/pkg/-/pkg-1.0.0.tgz";
    assert_eq!(field(plain, false).as_deref(), Some(plain));
    // git_hosted but unrecognized/unpinned shape: fall through, no git form.
    let weird = "https://codeload.github.com/o/r/zip/main";
    assert_eq!(field(weird, true).as_deref(), Some(weird));
}

/// A `file:` directory dep must serialize as npm's two-entry pair: a
/// `<path>: { name, version }` package record keyed by the on-disk
/// path, plus a `node_modules/<name>: { resolved: "<path>", link: true }`
/// link node. Emitting neither (the prior behavior) made `npm ci` reject
/// nub's lockfile with `Missing: <name>@<version> from lock file`, since
/// the root `dependencies` entry had no matching `packages` record.
#[test]
fn test_write_emits_file_dir_dep_as_link_pair() {
    let local = LocalSource::Directory(PathBuf::from("./local-pkg"));
    let dep_path = local.dep_path("local-utils");
    let mut graph = LockfileGraph::default();
    graph.packages.insert(
        dep_path.clone(),
        LockedPackage {
            name: "local-utils".to_string(),
            version: "1.0.0".to_string(),
            dep_path: dep_path.clone(),
            local_source: Some(local),
            ..Default::default()
        },
    );
    graph.importers.insert(
        ".".to_string(),
        vec![DirectDep {
            name: "local-utils".to_string(),
            dep_path,
            dep_type: DepType::Production,
            specifier: Some("file:./local-pkg".to_string()),
        }],
    );

    let manifest = aube_manifest::PackageJson {
        name: Some("test".to_string()),
        version: Some("1.0.0".to_string()),
        dependencies: [("local-utils".to_string(), "file:./local-pkg".to_string())]
            .into_iter()
            .collect(),
        ..Default::default()
    };
    let out = tempfile::NamedTempFile::new().unwrap();
    write(out.path(), &graph, &manifest).unwrap();

    let body = std::fs::read_to_string(out.path()).unwrap();
    let doc: serde_json::Value = serde_json::from_str(&body).unwrap();
    let packages = &doc["packages"];

    // npm strips `file:` and the leading `./`, keying the metadata
    // entry by the bare path `local-pkg` with only name + version.
    assert_eq!(packages["local-pkg"]["name"], "local-utils");
    assert_eq!(packages["local-pkg"]["version"], "1.0.0");
    assert!(
        packages["local-pkg"].get("resolved").is_none(),
        "file: metadata entry carries no resolved field, got {}",
        packages["local-pkg"]
    );

    // The link node points back at that path.
    assert_eq!(
        packages["node_modules/local-utils"]["resolved"],
        "local-pkg"
    );
    assert_eq!(packages["node_modules/local-utils"]["link"], true);
}

/// A `link:` dep to a plain directory gets the SAME pair. npm has no
/// separate encoding for it — a `file:` directory dep is already written
/// as a link record — so the two differ only inside aube, where `Link`
/// skips the virtual store.
///
/// Emitting nothing (the prior behavior) did not merely lose bytes: the
/// importer parsed back with zero direct deps, so nub's own freshness
/// check read the manifest's dep as newly added and failed every later
/// `--frozen-lockfile` with `manifest adds local-utils@link:./local-pkg`
/// — on a project nub itself had just installed. Reproduce with
/// `nub add ./dep && nub install --frozen-lockfile`.
#[test]
fn test_write_emits_link_dir_dep_as_link_pair() {
    let local = LocalSource::Link(PathBuf::from("./local-pkg"));
    let dep_path = local.dep_path("local-utils");
    let mut graph = LockfileGraph::default();
    graph.packages.insert(
        dep_path.clone(),
        LockedPackage {
            name: "local-utils".to_string(),
            version: "1.0.0".to_string(),
            dep_path: dep_path.clone(),
            local_source: Some(local),
            ..Default::default()
        },
    );
    graph.importers.insert(
        ".".to_string(),
        vec![DirectDep {
            name: "local-utils".to_string(),
            dep_path,
            dep_type: DepType::Production,
            specifier: Some("link:./local-pkg".to_string()),
        }],
    );

    let manifest = aube_manifest::PackageJson {
        name: Some("test".to_string()),
        version: Some("1.0.0".to_string()),
        dependencies: [("local-utils".to_string(), "link:./local-pkg".to_string())]
            .into_iter()
            .collect(),
        ..Default::default()
    };
    let out = tempfile::NamedTempFile::new().unwrap();
    write(out.path(), &graph, &manifest).unwrap();

    let doc: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(out.path()).unwrap()).unwrap();
    let packages = &doc["packages"];

    assert_eq!(packages["local-pkg"]["version"], "1.0.0");
    assert_eq!(
        packages["node_modules/local-utils"]["resolved"],
        "local-pkg"
    );
    assert_eq!(packages["node_modules/local-utils"]["link"], true);
}

/// A workspace MEMBER is also reached as a `link:` — its target is an
/// importer — so widening the link emitter must not change what a member
/// serializes to. This pins that shape.
///
/// The member's entry is the importer pass's, and its link record the one
/// placement holds at the root before anything else is placed.
#[test]
fn test_write_leaves_workspace_member_links_to_the_workspace_pass() {
    let local = LocalSource::Link(PathBuf::from("packages/a"));
    let dep_path = local.dep_path("@w/a");
    let mut graph = LockfileGraph::default();
    graph.packages.insert(
        dep_path.clone(),
        LockedPackage {
            name: "@w/a".to_string(),
            version: "1.0.0".to_string(),
            dep_path: dep_path.clone(),
            local_source: Some(local),
            ..Default::default()
        },
    );
    graph.importers.insert(
        ".".to_string(),
        vec![DirectDep {
            name: "@w/a".to_string(),
            dep_path,
            dep_type: DepType::Production,
            specifier: Some("*".to_string()),
        }],
    );
    graph.importers.insert("packages/a".to_string(), vec![]);

    let manifest = aube_manifest::PackageJson {
        name: Some("root".to_string()),
        version: Some("1.0.0".to_string()),
        dependencies: [("@w/a".to_string(), "*".to_string())]
            .into_iter()
            .collect(),
        ..Default::default()
    };
    let out = tempfile::NamedTempFile::new().unwrap();
    write(out.path(), &graph, &manifest).unwrap();

    let doc: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(out.path()).unwrap()).unwrap();
    let packages = &doc["packages"];

    // The member keeps the workspace pass's spelling — keyed by importer
    // path — rather than a second, competing entry from the link emitter.
    assert_eq!(packages["packages/a"]["name"], "@w/a");
    assert_eq!(packages["node_modules/@w/a"]["resolved"], "packages/a");
    assert_eq!(packages["node_modules/@w/a"]["link"], true);
}

/// A NON-root importer's local dep is keyed in the project-root frame,
/// not the importer's. `LocalSource` paths arrive project-root-relative
/// (`rebase_local`) and npm's keys are project-root-relative, so the two
/// already agree — prepending the importer produced
/// `packages/app/vendor/local-pkg`, a path matching nothing on disk,
/// where npm 11.19.0 writes `vendor/local-pkg` (measured).
#[test]
fn test_write_keys_a_member_local_dep_in_the_project_root_frame() {
    let local = LocalSource::Directory(PathBuf::from("vendor/local-pkg"));
    let dep_path = local.dep_path("local-utils");
    let mut graph = LockfileGraph::default();
    graph.packages.insert(
        dep_path.clone(),
        LockedPackage {
            name: "local-utils".to_string(),
            version: "1.0.0".to_string(),
            dep_path: dep_path.clone(),
            local_source: Some(local),
            ..Default::default()
        },
    );
    graph.importers.insert(".".to_string(), vec![]);
    graph.importers.insert(
        "packages/app".to_string(),
        vec![DirectDep {
            name: "local-utils".to_string(),
            dep_path,
            dep_type: DepType::Production,
            specifier: Some("file:../../vendor/local-pkg".to_string()),
        }],
    );

    let manifest = aube_manifest::PackageJson {
        name: Some("root".to_string()),
        version: Some("1.0.0".to_string()),
        ..Default::default()
    };
    // `write` recovers a member's identity from its `package.json` on
    // disk, so the importer needs to exist for the member pass to run.
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join("packages/app")).unwrap();
    std::fs::write(
        dir.path().join("packages/app/package.json"),
        r#"{"name":"@w/app","version":"1.0.0"}"#,
    )
    .unwrap();
    let out = dir.path().join("package-lock.json");
    write(&out, &graph, &manifest).unwrap();

    let doc: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&out).unwrap()).unwrap();
    let packages = &doc["packages"];

    assert_eq!(packages["vendor/local-pkg"]["version"], "1.0.0");
    assert!(
        packages.get("packages/app/vendor/local-pkg").is_none(),
        "the importer prefix must not be prepended to an already-root-relative \
         path, got {packages}"
    );
    assert_eq!(
        packages["node_modules/local-utils"]["resolved"],
        "vendor/local-pkg"
    );
}

/// Two members depending on the same NAME at different paths: npm hoists
/// the first to the root and NESTS the conflicting one under the importer
/// that wants it. Measured, npm 11.19.0 — `node_modules/shared` →
/// `vendor/one`, `packages/b/node_modules/shared` → `vendor/two`.
///
/// Keying every link at the root made the last writer win, so the first
/// member silently resolved to the other's package: no error, a wrong
/// module. That is the failure this pins.
#[test]
fn test_write_nests_a_conflicting_member_local_dep() {
    let one = LocalSource::Directory(PathBuf::from("vendor/one"));
    let two = LocalSource::Directory(PathBuf::from("vendor/two"));
    let (one_path, two_path) = (one.dep_path("shared"), two.dep_path("shared"));
    let mut graph = LockfileGraph::default();
    for (dp, src, ver) in [(&one_path, one, "1.0.0"), (&two_path, two, "2.0.0")] {
        graph.packages.insert(
            dp.clone(),
            LockedPackage {
                name: "shared".to_string(),
                version: ver.to_string(),
                dep_path: dp.clone(),
                local_source: Some(src),
                ..Default::default()
            },
        );
    }
    graph.importers.insert(".".to_string(), vec![]);
    for (importer, dp, spec) in [
        ("packages/a", &one_path, "file:../../vendor/one"),
        ("packages/b", &two_path, "file:../../vendor/two"),
    ] {
        graph.importers.insert(
            importer.to_string(),
            vec![DirectDep {
                name: "shared".to_string(),
                dep_path: dp.clone(),
                dep_type: DepType::Production,
                specifier: Some(spec.to_string()),
            }],
        );
    }

    let manifest = aube_manifest::PackageJson {
        name: Some("root".to_string()),
        version: Some("1.0.0".to_string()),
        ..Default::default()
    };
    let dir = tempfile::tempdir().unwrap();
    for (d, n) in [("packages/a", "@w/a"), ("packages/b", "@w/b")] {
        std::fs::create_dir_all(dir.path().join(d)).unwrap();
        std::fs::write(
            dir.path().join(d).join("package.json"),
            format!(r#"{{"name":"{n}","version":"1.0.0"}}"#),
        )
        .unwrap();
    }
    let out = dir.path().join("package-lock.json");
    write(&out, &graph, &manifest).unwrap();

    let doc: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&out).unwrap()).unwrap();
    let packages = &doc["packages"];

    assert_eq!(packages["node_modules/shared"]["resolved"], "vendor/one");
    assert_eq!(
        packages["packages/b/node_modules/shared"]["resolved"], "vendor/two",
        "the conflicting target nests under its own importer rather than \
         overwriting the root slot, got {packages}"
    );
}

/// A root dep and a member-local dep sharing an ALIAS. The root one wins
/// `node_modules/<alias>` and the member's link nests, exactly as with two
/// local targets. A writer that put the link at the root while the slot
/// still looked free, before the root's tree was written over it, lost the
/// link entirely, leaving the member resolving to the registry package.
/// Measured, npm 11.19.0, root
/// `shared = npm:is-number@7.0.0` + member `shared = file:../../vendor/local`:
///
///     "node_modules/shared":              <the registry package>
///     "packages/app/node_modules/shared": { resolved: "vendor/local", link: true }
#[test]
fn test_write_nests_a_member_local_dep_under_a_root_registry_alias() {
    let local = LocalSource::Directory(PathBuf::from("vendor/local"));
    let local_dp = local.dep_path("shared");
    let mut graph = LockfileGraph::default();
    graph.packages.insert(
        local_dp.clone(),
        LockedPackage {
            name: "shared".to_string(),
            version: "1.0.0".to_string(),
            dep_path: local_dp.clone(),
            local_source: Some(local),
            ..Default::default()
        },
    );
    graph.packages.insert(
        "shared@7.0.0".to_string(),
        LockedPackage {
            name: "shared".to_string(),
            version: "7.0.0".to_string(),
            dep_path: "shared@7.0.0".to_string(),
            ..Default::default()
        },
    );
    graph.importers.insert(
        ".".to_string(),
        vec![DirectDep {
            name: "shared".to_string(),
            dep_path: "shared@7.0.0".to_string(),
            dep_type: DepType::Production,
            specifier: Some("^7.0.0".to_string()),
        }],
    );
    graph.importers.insert(
        "packages/app".to_string(),
        vec![DirectDep {
            name: "shared".to_string(),
            dep_path: local_dp,
            dep_type: DepType::Production,
            specifier: Some("file:../../vendor/local".to_string()),
        }],
    );

    let manifest = aube_manifest::PackageJson {
        name: Some("root".to_string()),
        version: Some("1.0.0".to_string()),
        dependencies: [("shared".to_string(), "^7.0.0".to_string())]
            .into_iter()
            .collect(),
        ..Default::default()
    };
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join("packages/app")).unwrap();
    std::fs::write(
        dir.path().join("packages/app/package.json"),
        r#"{"name":"@w/app","version":"1.0.0"}"#,
    )
    .unwrap();
    let out = dir.path().join("package-lock.json");
    write(&out, &graph, &manifest).unwrap();

    let doc: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&out).unwrap()).unwrap();
    let packages = &doc["packages"];

    assert_eq!(
        packages["node_modules/shared"]["version"], "7.0.0",
        "the root dep keeps the root alias, got {packages}"
    );
    assert_eq!(
        packages["packages/app/node_modules/shared"]["resolved"], "vendor/local",
        "the member's local link must survive, nested under its own \
         importer, got {packages}"
    );
}

/// The root occupant reached the alias TRANSITIVELY — nothing in the root
/// importer's own dependency list is named `shared`, but a dep of a dep
/// hoists there.
///
/// Sibling of the test above and a distinct hole: predicting the root's
/// occupants from the root importer's DIRECT deps missed every hoisted
/// transitive, so the member's link went to root and the root's tree
/// erased it. Measured, npm 11.19.0, root
/// `fill-range@7.1.1` (which pulls `to-regex-range`) + member
/// `to-regex-range = file:../../vendor/local`:
///
///     "node_modules/to-regex-range":              <the registry package>
///     "packages/app/node_modules/to-regex-range": { resolved: "vendor/local", link: true }
#[test]
fn test_write_nests_a_member_local_dep_under_a_transitive_hoist() {
    let local = LocalSource::Directory(PathBuf::from("vendor/local"));
    let local_dp = local.dep_path("shared");
    let mut graph = LockfileGraph::default();
    graph.packages.insert(
        local_dp.clone(),
        LockedPackage {
            name: "shared".to_string(),
            version: "1.0.0".to_string(),
            dep_path: local_dp.clone(),
            local_source: Some(local),
            ..Default::default()
        },
    );
    // `outer` is the root's only direct dep; `shared@2.0.0` rides in
    // underneath it and hoists to the root alongside it.
    graph.packages.insert(
        "outer@1.0.0".to_string(),
        LockedPackage {
            name: "outer".to_string(),
            version: "1.0.0".to_string(),
            dep_path: "outer@1.0.0".to_string(),
            dependencies: [("shared".to_string(), "shared@2.0.0".to_string())]
                .into_iter()
                .collect(),
            ..Default::default()
        },
    );
    graph.packages.insert(
        "shared@2.0.0".to_string(),
        LockedPackage {
            name: "shared".to_string(),
            version: "2.0.0".to_string(),
            dep_path: "shared@2.0.0".to_string(),
            ..Default::default()
        },
    );
    graph.importers.insert(
        ".".to_string(),
        vec![DirectDep {
            name: "outer".to_string(),
            dep_path: "outer@1.0.0".to_string(),
            dep_type: DepType::Production,
            specifier: Some("^1.0.0".to_string()),
        }],
    );
    graph.importers.insert(
        "packages/app".to_string(),
        vec![DirectDep {
            name: "shared".to_string(),
            dep_path: local_dp,
            dep_type: DepType::Production,
            specifier: Some("file:../../vendor/local".to_string()),
        }],
    );

    let manifest = aube_manifest::PackageJson {
        name: Some("root".to_string()),
        version: Some("1.0.0".to_string()),
        dependencies: [("outer".to_string(), "^1.0.0".to_string())]
            .into_iter()
            .collect(),
        ..Default::default()
    };
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join("packages/app")).unwrap();
    std::fs::write(
        dir.path().join("packages/app/package.json"),
        r#"{"name":"@w/app","version":"1.0.0"}"#,
    )
    .unwrap();
    let out = dir.path().join("package-lock.json");
    write(&out, &graph, &manifest).unwrap();

    let doc: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&out).unwrap()).unwrap();
    let packages = &doc["packages"];

    assert_eq!(
        packages["node_modules/shared"]["version"], "2.0.0",
        "the hoisted transitive keeps the root alias, got {packages}"
    );
    assert_eq!(
        packages["packages/app/node_modules/shared"]["resolved"], "vendor/local",
        "a transitive hoist claims the root slot just as a direct dep does, \
         so the member's link nests rather than being erased, got {packages}"
    );
}

/// The root occupant is a workspace MEMBER's own name, on a graph that was
/// freshly resolved rather than read back from a lockfile.
///
/// Third shape of the same collision, and the one that survived the first
/// two fixes. A member is linked at `node_modules/<its name>`, so its name
/// claims the root — but the roster was built from
/// `workspace_package_for_importer`, which only answers on a graph READ
/// from an npm lockfile (it looks for the synthesized `link: true`
/// package). On a fresh resolve every member was invisible to it, so a
/// sibling's local link took the root slot and the member pass erased it.
/// The roster now falls back to the on-disk manifests, exactly as the
/// member pass itself does.
///
/// Ordering matters to the reproduction: `packages/a` (the local dep) must
/// serialize BEFORE `packages/z` (the name), or the member entry is
/// already in the map and the plain occupancy check catches it.
///
/// Measured, npm 11.19.0, member `packages/z` named `shared` + member
/// `packages/a` with `shared = file:../../vendor/local`:
///
///     "node_modules/shared":            { resolved: "packages/z",  link: true }
///     "packages/a/node_modules/shared": { resolved: "vendor/local", link: true }
#[test]
fn test_write_nests_a_member_local_dep_under_a_sibling_member_name() {
    let local = LocalSource::Directory(PathBuf::from("vendor/local"));
    let local_dp = local.dep_path("shared");
    let mut graph = LockfileGraph::default();
    graph.packages.insert(
        local_dp.clone(),
        LockedPackage {
            name: "shared".to_string(),
            version: "1.0.0".to_string(),
            dep_path: local_dp.clone(),
            local_source: Some(local),
            ..Default::default()
        },
    );
    graph.importers.insert(".".to_string(), vec![]);
    graph.importers.insert(
        "packages/a".to_string(),
        vec![DirectDep {
            name: "shared".to_string(),
            dep_path: local_dp,
            dep_type: DepType::Production,
            specifier: Some("file:../../vendor/local".to_string()),
        }],
    );
    // No `LocalSource::Link` package for either member: this is what a
    // fresh resolve from package.json looks like.
    graph.importers.insert("packages/z".to_string(), vec![]);

    let manifest = aube_manifest::PackageJson {
        name: Some("root".to_string()),
        version: Some("1.0.0".to_string()),
        ..Default::default()
    };
    let dir = tempfile::tempdir().unwrap();
    for (d, n, v) in [
        ("packages/a", "@w/a", "1.0.0"),
        ("packages/z", "shared", "2.0.0"),
    ] {
        std::fs::create_dir_all(dir.path().join(d)).unwrap();
        std::fs::write(
            dir.path().join(d).join("package.json"),
            format!(r#"{{"name":"{n}","version":"{v}"}}"#),
        )
        .unwrap();
    }
    let out = dir.path().join("package-lock.json");
    write(&out, &graph, &manifest).unwrap();

    let doc: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&out).unwrap()).unwrap();
    let packages = &doc["packages"];

    assert_eq!(
        packages["node_modules/shared"]["resolved"], "packages/z",
        "the member named `shared` keeps the root alias, got {packages}"
    );
    assert_eq!(
        packages["packages/a/node_modules/shared"]["resolved"], "vendor/local",
        "a member name claims the root slot even when only the on-disk \
         manifest knows it, so the sibling's link nests, got {packages}"
    );
}

#[test]
fn test_parse_file_resolved_without_link() {
    // npm writes `resolved: "file:..."` without `link: true` for
    // local tarball deps (`npm install file:../foo-1.0.0.tgz`) and
    // for some directory deps. Both shapes must surface as a
    // LocalSource so the resolver dispatches the local-source
    // branch and doesn't fall through to a registry fetch.
    let tmp = tempfile::NamedTempFile::new().unwrap();
    let content = r#"{
            "lockfileVersion": 3,
            "packages": {
                "": {
                    "dependencies": {
                        "tar-dep": "file:../utils/tar-dep-1.0.0.tgz",
                        "dir-dep": "file:../utils"
                    }
                },
                "node_modules/tar-dep": {
                    "version": "1.0.0",
                    "resolved": "file:../utils/tar-dep-1.0.0.tgz",
                    "integrity": "sha512-aaa"
                },
                "node_modules/dir-dep": {
                    "version": "1.0.0",
                    "resolved": "file:../utils"
                }
            }
        }"#;
    std::fs::write(tmp.path(), content).unwrap();

    let graph = parse(tmp.path()).unwrap();

    let tar_pkg = graph
        .packages
        .values()
        .find(|p| p.name == "tar-dep")
        .expect("tar-dep entry");
    assert!(
        matches!(&tar_pkg.local_source, Some(LocalSource::Tarball(p)) if p == Path::new("../utils/tar-dep-1.0.0.tgz")),
        "expected Tarball source, got {:?}",
        tar_pkg.local_source,
    );
    assert!(
        tar_pkg.dep_path.starts_with("tar-dep@file+"),
        "tarball dep_path should be local-source-keyed, got {}",
        tar_pkg.dep_path,
    );

    let dir_pkg = graph
        .packages
        .values()
        .find(|p| p.name == "dir-dep")
        .expect("dir-dep entry");
    assert!(
        matches!(&dir_pkg.local_source, Some(LocalSource::Directory(p)) if p == Path::new("../utils")),
        "expected Directory source, got {:?}",
        dir_pkg.local_source,
    );
    assert!(
        dir_pkg.dep_path.starts_with("dir-dep@file+"),
        "directory dep_path should be local-source-keyed, got {}",
        dir_pkg.dep_path,
    );

    let root = graph.importers.get(".").unwrap();
    let tar_direct = root.iter().find(|d| d.name == "tar-dep").unwrap();
    assert_eq!(tar_direct.dep_path, tar_pkg.dep_path);
    let dir_direct = root.iter().find(|d| d.name == "dir-dep").unwrap();
    assert_eq!(dir_direct.dep_path, dir_pkg.dep_path);
}

#[test]
fn test_parse_remote_tarball_from_declared_url() {
    let tmp = tempfile::NamedTempFile::new().unwrap();
    let url = "https://cdn.sheetjs.com/xlsx-0.20.3/xlsx-0.20.3.tgz";
    let content = format!(
        r#"{{
            "lockfileVersion": 3,
            "packages": {{
                "": {{
                    "dependencies": {{
                        "xlsx": "{url}",
                        "semver": "^7.7.0"
                    }}
                }},
                "node_modules/xlsx": {{
                    "version": "0.20.3",
                    "resolved": "{url}",
                    "integrity": "sha512-sheetjs"
                }},
                "node_modules/semver": {{
                    "version": "7.7.2",
                    "resolved": "https://registry.npmjs.org/semver/-/semver-7.7.2.tgz",
                    "integrity": "sha512-semver"
                }}
            }}
        }}"#
    );
    std::fs::write(tmp.path(), content).unwrap();

    let graph = parse(tmp.path()).unwrap();
    let direct = graph.importers["."]
        .iter()
        .find(|dep| dep.name == "xlsx")
        .unwrap();
    let pkg = &graph.packages[&direct.dep_path];

    assert_eq!(pkg.version, "0.20.3");
    assert!(pkg.tarball_url.is_none());
    let Some(LocalSource::RemoteTarball(source)) = &pkg.local_source else {
        panic!("expected remote tarball source, got {:?}", pkg.local_source);
    };
    assert_eq!(source.url, url);
    assert_eq!(source.integrity, "sha512-sheetjs");
    let registry_pkg = graph
        .packages
        .values()
        .find(|pkg| pkg.name == "semver")
        .unwrap();
    assert!(registry_pkg.local_source.is_none());

    let manifest = aube_manifest::PackageJson {
        dependencies: [
            ("xlsx".to_string(), url.to_string()),
            ("semver".to_string(), "^7.7.0".to_string()),
        ]
        .into_iter()
        .collect(),
        ..Default::default()
    };
    let out = tempfile::NamedTempFile::new().unwrap();
    write(out.path(), &graph, &manifest).unwrap();
    let reparsed = parse(out.path()).unwrap();
    let reparsed_direct = reparsed.importers["."]
        .iter()
        .find(|dep| dep.name == "xlsx")
        .unwrap();
    let reparsed_pkg = &reparsed.packages[&reparsed_direct.dep_path];
    let Some(LocalSource::RemoteTarball(reparsed_source)) = &reparsed_pkg.local_source else {
        panic!(
            "expected remote tarball source, got {:?}",
            reparsed_pkg.local_source
        );
    };
    assert_eq!(reparsed_source.url, url);
    assert_eq!(reparsed_source.integrity, "sha512-sheetjs");
}

#[test]
fn test_parse_scoped_package() {
    let tmp = tempfile::NamedTempFile::new().unwrap();
    let content = r#"{
            "lockfileVersion": 3,
            "packages": {
                "": {
                    "dependencies": { "@scope/pkg": "^1.0.0" }
                },
                "node_modules/@scope/pkg": {
                    "version": "1.0.0",
                    "integrity": "sha512-zzz"
                }
            }
        }"#;
    std::fs::write(tmp.path(), content).unwrap();

    let graph = parse(tmp.path()).unwrap();
    assert!(graph.packages.contains_key("@scope/pkg@1.0.0"));
    let root = graph.importers.get(".").unwrap();
    assert_eq!(root[0].name, "@scope/pkg");
    assert_eq!(root[0].dep_path, "@scope/pkg@1.0.0");
}

#[test]
fn test_parse_multi_version_nested() {
    // bar exists at two versions: 2.0.0 hoisted to root, 1.0.0 nested under foo.
    // foo's transitive dep on bar must resolve to 1.0.0, not 2.0.0.
    let tmp = tempfile::NamedTempFile::new().unwrap();
    let content = r#"{
            "lockfileVersion": 3,
            "packages": {
                "": {
                    "dependencies": { "foo": "^1.0.0", "bar": "^2.0.0" }
                },
                "node_modules/bar": {
                    "version": "2.0.0",
                    "integrity": "sha512-top-bar"
                },
                "node_modules/foo": {
                    "version": "1.0.0",
                    "integrity": "sha512-foo",
                    "dependencies": { "bar": "^1.0.0" }
                },
                "node_modules/foo/node_modules/bar": {
                    "version": "1.0.0",
                    "integrity": "sha512-nested-bar"
                }
            }
        }"#;
    std::fs::write(tmp.path(), content).unwrap();

    let graph = parse(tmp.path()).unwrap();
    // Both versions of bar should be present.
    assert!(graph.packages.contains_key("bar@2.0.0"));
    assert!(graph.packages.contains_key("bar@1.0.0"));
    assert!(graph.packages.contains_key("foo@1.0.0"));

    // foo's transitive dep must point to the nested (1.0.0), not the hoisted (2.0.0).
    // Value is the dep_path tail (version) — see the `LockedPackage.dependencies` doc.
    let foo = &graph.packages["foo@1.0.0"];
    assert_eq!(
        foo.dependencies.get("bar").map(String::as_str),
        Some("1.0.0")
    );

    // Root's direct bar dep points to the hoisted 2.0.0.
    let root = graph.importers.get(".").unwrap();
    let root_bar = root.iter().find(|d| d.name == "bar").unwrap();
    assert_eq!(root_bar.dep_path, "bar@2.0.0");
}

#[test]
fn test_write_preserves_reachable_existing_root_version() {
    let tmp = tempfile::NamedTempFile::new().unwrap();
    let content = r#"{
        "lockfileVersion": 3,
        "packages": {
            "": { "dependencies": { "app": "1.0.0" } },
            "node_modules/app": {
                "version": "1.0.0",
                "dependencies": { "a-newer": "1.0.0", "z-older": "1.0.0" }
            },
            "node_modules/a-newer": {
                "version": "1.0.0",
                "dependencies": { "shared": "^2.0.0" }
            },
            "node_modules/a-newer/node_modules/shared": { "version": "2.0.0" },
            "node_modules/shared": { "version": "1.0.0" },
            "node_modules/z-older": {
                "version": "1.0.0",
                "dependencies": { "shared": "^1.0.0" }
            }
        }
    }"#;
    std::fs::write(tmp.path(), content).unwrap();

    let mut graph = parse(tmp.path()).unwrap();
    let manifest = aube_manifest::PackageJson {
        dependencies: [("app".to_string(), "1.0.0".to_string())]
            .into_iter()
            .collect(),
        ..Default::default()
    };
    write(tmp.path(), &graph, &manifest).unwrap();

    let json: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(tmp.path()).unwrap()).unwrap();
    assert_eq!(json["packages"]["node_modules/shared"]["version"], "1.0.0");
    assert_eq!(
        json["packages"]["node_modules/a-newer/node_modules/shared"]["version"],
        "2.0.0"
    );

    // Once the last edge to the preferred version disappears, it must not be
    // kept merely because the previous lockfile had hoisted it.
    graph
        .packages
        .get_mut("app@1.0.0")
        .unwrap()
        .dependencies
        .remove("z-older");
    graph.packages.remove("z-older@1.0.0");
    write(tmp.path(), &graph, &manifest).unwrap();
    let json: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(tmp.path()).unwrap()).unwrap();
    assert_eq!(json["packages"]["node_modules/shared"]["version"], "2.0.0");
    assert!(
        json["packages"]
            .get("node_modules/a-newer/node_modules/shared")
            .is_none(),
        "the stale preferred root must be replaced instead of nested"
    );
}

/// Regression: a package reachable from both a dev root and
/// an optional root (but *not* from any production root) must
/// be written with `devOptional: true`, not with both `dev: true`
/// and `optional: true`. Emitting both trips `npm install
/// --omit=dev` (and `--omit=optional`) into dropping a package
/// the other chain still needs.
#[test]
fn test_write_dev_and_optional_reachable_uses_dev_optional() {
    let mut graph = LockfileGraph::default();
    let mk = |name: &str| LockedPackage {
        name: name.to_string(),
        version: "1.0.0".to_string(),
        integrity: Some(format!("sha512-{name}")),
        dep_path: format!("{name}@1.0.0"),
        dependencies: [("shared".to_string(), "1.0.0".to_string())]
            .into_iter()
            .collect(),
        ..Default::default()
    };
    graph
        .packages
        .insert("dev-root@1.0.0".to_string(), mk("dev-root"));
    graph
        .packages
        .insert("opt-root@1.0.0".to_string(), mk("opt-root"));
    graph.packages.insert(
        "shared@1.0.0".to_string(),
        LockedPackage {
            name: "shared".to_string(),
            version: "1.0.0".to_string(),
            integrity: Some("sha512-shared".to_string()),
            dep_path: "shared@1.0.0".to_string(),
            ..Default::default()
        },
    );
    graph.importers.insert(
        ".".to_string(),
        vec![
            DirectDep {
                name: "dev-root".to_string(),
                dep_path: "dev-root@1.0.0".to_string(),
                dep_type: DepType::Dev,
                specifier: None,
            },
            DirectDep {
                name: "opt-root".to_string(),
                dep_path: "opt-root@1.0.0".to_string(),
                dep_type: DepType::Optional,
                specifier: None,
            },
        ],
    );

    let manifest = aube_manifest::PackageJson {
        name: Some("test".to_string()),
        version: Some("1.0.0".to_string()),
        dev_dependencies: [("dev-root".to_string(), "^1.0.0".to_string())]
            .into_iter()
            .collect(),
        optional_dependencies: [("opt-root".to_string(), "^1.0.0".to_string())]
            .into_iter()
            .collect(),
        ..Default::default()
    };

    let out = tempfile::NamedTempFile::new().unwrap();
    write(out.path(), &graph, &manifest).unwrap();
    let json: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(out.path()).unwrap()).unwrap();

    let shared = &json["packages"]["node_modules/shared"];
    assert_eq!(shared["devOptional"], true, "expected devOptional flag");
    assert!(
        shared.get("dev").is_none(),
        "must not emit dev: true alongside devOptional",
    );
    assert!(
        shared.get("optional").is_none(),
        "must not emit optional: true alongside devOptional",
    );

    // Roots themselves retain their specific flag.
    assert_eq!(json["packages"]["node_modules/dev-root"]["dev"], true);
    assert_eq!(json["packages"]["node_modules/opt-root"]["optional"], true);
}

/// npm's flags are path-based, and below the root the only typed edge
/// is a package's `optionalDependencies`: a production dep's optional
/// child is `optional: true` (verified against npm 11: chokidar ⇒
/// fsevents carries the flag), and a package reachable only via a dev
/// chain *and* a transitive-optional chain is `devOptional: true`
/// (arborist's calc-dep-flags: no pure-production path, but neither
/// "every path dev" nor "every path optional" holds).
#[test]
fn test_write_transitive_optional_edges_set_optional_and_dev_optional() {
    let mut graph = LockfileGraph::default();
    graph.packages.insert(
        "parent@1.0.0".to_string(),
        LockedPackage {
            name: "parent".to_string(),
            version: "1.0.0".to_string(),
            integrity: Some("sha512-parent".to_string()),
            dep_path: "parent@1.0.0".to_string(),
            dependencies: [("shared".to_string(), "1.0.0".to_string())]
                .into_iter()
                .collect(),
            optional_dependencies: [("shared".to_string(), "^1.0.0".to_string())]
                .into_iter()
                .collect(),
            ..Default::default()
        },
    );
    graph.packages.insert(
        "shared@1.0.0".to_string(),
        LockedPackage {
            name: "shared".to_string(),
            version: "1.0.0".to_string(),
            integrity: Some("sha512-shared".to_string()),
            dep_path: "shared@1.0.0".to_string(),
            ..Default::default()
        },
    );
    graph.importers.insert(
        ".".to_string(),
        vec![DirectDep {
            name: "parent".to_string(),
            dep_path: "parent@1.0.0".to_string(),
            dep_type: DepType::Production,
            specifier: None,
        }],
    );
    let manifest = aube_manifest::PackageJson {
        name: Some("test".to_string()),
        version: Some("1.0.0".to_string()),
        dependencies: [("parent".to_string(), "^1.0.0".to_string())]
            .into_iter()
            .collect(),
        ..Default::default()
    };

    // Production root → optional edge: every path to `shared` crosses an
    // optional edge ⇒ `optional: true` (the parent itself stays unflagged).
    let out = tempfile::NamedTempFile::new().unwrap();
    write(out.path(), &graph, &manifest).unwrap();
    let json: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(out.path()).unwrap()).unwrap();
    assert_eq!(
        json["packages"]["node_modules/shared"]["optional"], true,
        "a production dep's optionalDependencies child must be optional"
    );
    assert!(
        json["packages"]["node_modules/parent"]
            .get("optional")
            .is_none()
    );

    // Add a dev root depending on `shared` directly: now no pure-production
    // path exists, but neither flag holds alone ⇒ `devOptional: true`.
    graph.packages.insert(
        "dev-root@1.0.0".to_string(),
        LockedPackage {
            name: "dev-root".to_string(),
            version: "1.0.0".to_string(),
            integrity: Some("sha512-dev".to_string()),
            dep_path: "dev-root@1.0.0".to_string(),
            dependencies: [("shared".to_string(), "1.0.0".to_string())]
                .into_iter()
                .collect(),
            ..Default::default()
        },
    );
    graph.importers.get_mut(".").unwrap().push(DirectDep {
        name: "dev-root".to_string(),
        dep_path: "dev-root@1.0.0".to_string(),
        dep_type: DepType::Dev,
        specifier: None,
    });
    let manifest = aube_manifest::PackageJson {
        dev_dependencies: [("dev-root".to_string(), "^1.0.0".to_string())]
            .into_iter()
            .collect(),
        ..manifest
    };
    let out = tempfile::NamedTempFile::new().unwrap();
    write(out.path(), &graph, &manifest).unwrap();
    let json: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(out.path()).unwrap()).unwrap();
    let shared = &json["packages"]["node_modules/shared"];
    assert_eq!(
        shared["devOptional"], true,
        "dev chain + transitive-optional chain must collapse to devOptional"
    );
    assert!(shared.get("dev").is_none() && shared.get("optional").is_none());
}

/// An optional dep of a dev dep is dev on every path and optional on
/// every path, so it takes both flags. `npm ci` skips a platform-mismatched
/// package only when it is flagged `optional`; written as `devOptional` it
/// fails with EBADPLATFORM.
#[test]
fn test_write_optional_child_of_dev_dep_keeps_dev_and_optional() {
    let mut graph = LockfileGraph::default();
    graph.packages.insert(
        "tool@1.0.0".to_string(),
        LockedPackage {
            name: "tool".to_string(),
            version: "1.0.0".to_string(),
            integrity: Some("sha512-tool".to_string()),
            dep_path: "tool@1.0.0".to_string(),
            dependencies: [("tool-aix".to_string(), "1.0.0".to_string())]
                .into_iter()
                .collect(),
            optional_dependencies: [("tool-aix".to_string(), "1.0.0".to_string())]
                .into_iter()
                .collect(),
            ..Default::default()
        },
    );
    graph.packages.insert(
        "tool-aix@1.0.0".to_string(),
        LockedPackage {
            name: "tool-aix".to_string(),
            version: "1.0.0".to_string(),
            integrity: Some("sha512-tool-aix".to_string()),
            dep_path: "tool-aix@1.0.0".to_string(),
            ..Default::default()
        },
    );
    graph.importers.insert(
        ".".to_string(),
        vec![DirectDep {
            name: "tool".to_string(),
            dep_path: "tool@1.0.0".to_string(),
            dep_type: DepType::Dev,
            specifier: None,
        }],
    );
    let manifest = aube_manifest::PackageJson {
        name: Some("test".to_string()),
        version: Some("1.0.0".to_string()),
        dev_dependencies: [("tool".to_string(), "^1.0.0".to_string())]
            .into_iter()
            .collect(),
        ..Default::default()
    };

    let out = tempfile::NamedTempFile::new().unwrap();
    write(out.path(), &graph, &manifest).unwrap();
    let json: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(out.path()).unwrap()).unwrap();

    let child = &json["packages"]["node_modules/tool-aix"];
    assert_eq!(child["dev"], true, "expected dev flag, got {child}");
    assert_eq!(
        child["optional"], true,
        "expected optional flag, got {child}"
    );
    assert!(
        child.get("devOptional").is_none(),
        "devOptional must not replace dev and optional, got {child}",
    );
    let parent = &json["packages"]["node_modules/tool"];
    assert_eq!(parent["dev"], true, "expected dev flag, got {parent}");
    assert!(
        parent.get("optional").is_none(),
        "a dev dep's own entry must not be optional, got {parent}",
    );
}

/// Regression: the npm writer must drop `dependencies` entries
/// whose target isn't in the canonical map. Platform-filtered
/// optionals and `ignoredOptionalDependencies` leave the parent's
/// declared `dependencies` map pointing at packages the resolver
/// already removed; emitting them anyway produces a lockfile
/// where `npm ci` sees a reference with no matching `packages`
/// entry and refuses to install. Must match the bun/yarn
/// writers, which already filter this way.
#[test]
fn test_write_filters_missing_canonical_deps() {
    let mut graph = LockfileGraph::default();
    // Root has one real package, `foo`, which declares a dep on
    // `ghost@1.0.0` — but `ghost` was filtered out of the graph
    // (e.g. a platform-gated optional). The canonical map won't
    // contain it.
    graph.packages.insert(
        "foo@1.0.0".to_string(),
        LockedPackage {
            name: "foo".to_string(),
            version: "1.0.0".to_string(),
            integrity: Some("sha512-foo".to_string()),
            dep_path: "foo@1.0.0".to_string(),
            dependencies: [("ghost".to_string(), "1.0.0".to_string())]
                .into_iter()
                .collect(),
            ..Default::default()
        },
    );
    graph.importers.insert(
        ".".to_string(),
        vec![DirectDep {
            name: "foo".to_string(),
            dep_path: "foo@1.0.0".to_string(),
            dep_type: DepType::Production,
            specifier: None,
        }],
    );

    let manifest = test_manifest();
    let out = tempfile::NamedTempFile::new().unwrap();
    write(out.path(), &graph, &manifest).unwrap();

    // Parse the raw JSON directly — the aube reparser tolerates
    // dangling references so we assert on the serialized shape.
    let json: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(out.path()).unwrap()).unwrap();
    let foo_entry = &json["packages"]["node_modules/foo"];
    assert!(
        foo_entry
            .get("dependencies")
            .and_then(|d| d.get("ghost"))
            .is_none(),
        "writer emitted a ghost dep that has no packages entry: {foo_entry}",
    );
    // And there should be no node_modules/ghost entry at all.
    assert!(
        json["packages"].get("node_modules/ghost").is_none(),
        "writer hallucinated a ghost entry",
    );
}

/// Regression for the shadow-nesting bug: if an intermediate
/// ancestor carries the *wrong* version of a dep, Node's
/// runtime walk stops there and never reaches a correct entry
/// at root. The writer must nest a fresh entry inside the
/// current parent's own `node_modules` instead of assuming
/// hoisting is fine just because root happens to have the
/// right version.
///
/// Shape:
///   root → foo → baz, baz depends on bar@2.0.0
///   foo already pulled in bar@1.0.0 for a sibling, so bar@1.0.0
///     lives at node_modules/foo/node_modules/bar
///   root has bar@2.0.0 at node_modules/bar
///
///   When we walk baz's deps and get to bar@2.0.0, the nearest
///   ancestor hit is bar@1.0.0 (shadowing), not root. We must
///   place a fresh entry at
///   `node_modules/foo/node_modules/baz/node_modules/bar` so
///   Node resolves the right version.
#[test]
fn test_nested_shadow_forces_nested_placement() {
    // Build a graph by hand to control the dep order deterministically.
    let mut graph = LockfileGraph::default();
    let mk = |name: &str, version: &str, deps: &[(&str, &str)]| LockedPackage {
        name: name.to_string(),
        version: version.to_string(),
        integrity: Some(format!("sha512-{name}-{version}")),
        dep_path: format!("{name}@{version}"),
        dependencies: deps
            .iter()
            .map(|(n, v)| (n.to_string(), (*v).to_string()))
            .collect(),
        ..Default::default()
    };
    graph.packages.insert(
        "foo@1.0.0".to_string(),
        mk(
            "foo",
            "1.0.0",
            &[
                // foo pulls in bar@1.0.0 and baz@1.0.0 as siblings.
                ("bar", "1.0.0"),
                ("baz", "1.0.0"),
            ],
        ),
    );
    graph.packages.insert(
        "baz@1.0.0".to_string(),
        // baz wants bar@2.0.0, which matches the root version.
        mk("baz", "1.0.0", &[("bar", "2.0.0")]),
    );
    graph
        .packages
        .insert("bar@1.0.0".to_string(), mk("bar", "1.0.0", &[]));
    graph
        .packages
        .insert("bar@2.0.0".to_string(), mk("bar", "2.0.0", &[]));
    graph.importers.insert(
        ".".to_string(),
        vec![
            DirectDep {
                name: "foo".to_string(),
                dep_path: "foo@1.0.0".to_string(),
                dep_type: DepType::Production,
                specifier: None,
            },
            DirectDep {
                name: "bar".to_string(),
                dep_path: "bar@2.0.0".to_string(),
                dep_type: DepType::Production,
                specifier: None,
            },
        ],
    );

    let manifest = test_manifest();
    let out = tempfile::NamedTempFile::new().unwrap();
    write(out.path(), &graph, &manifest).unwrap();
    let reparsed = parse(out.path()).unwrap();

    // baz's transitive dep must resolve to bar@2.0.0, not the
    // shadowing bar@1.0.0 under foo. Value is the dep_path tail
    // (version) so the linker can recombine it with the dep name.
    let baz = &reparsed.packages["baz@1.0.0"];
    assert_eq!(
        baz.dependencies.get("bar").map(String::as_str),
        Some("2.0.0"),
        "baz's bar dep was shadowed by foo/bar@1.0.0 — shadow-nest fix regressed",
    );
}

#[test]
fn test_parse_npm_preserves_platform_optional_metadata() {
    let tmp = tempfile::NamedTempFile::new().unwrap();
    let content = r#"{
            "name": "platform-optional-root",
            "version": "1.0.0",
            "lockfileVersion": 3,
            "packages": {
                "": {
                    "name": "platform-optional-root",
                    "version": "1.0.0",
                    "dependencies": { "host": "file:host" }
                },
                "node_modules/host": {
                    "resolved": "host",
                    "link": true
                },
                "host": {
                    "name": "host",
                    "version": "1.0.0",
                    "optionalDependencies": { "native-win": "1.0.0" }
                },
                "node_modules/native-win": {
                    "version": "1.0.0",
                    "resolved": "https://registry.npmjs.org/native-win/-/native-win-1.0.0.tgz",
                    "integrity": "sha512-native",
                    "optional": true,
                    "os": ["win32"],
                    "cpu": ["x64"],
                    "libc": ["glibc"]
                }
            }
        }"#;
    std::fs::write(tmp.path(), content).unwrap();

    let graph = parse(tmp.path()).unwrap();
    let host_dep_path = &graph.importers["."][0].dep_path;
    let host = &graph.packages[host_dep_path];
    assert_eq!(
        host.dependencies.get("native-win").map(String::as_str),
        Some("1.0.0")
    );
    assert_eq!(
        host.optional_dependencies
            .get("native-win")
            .map(String::as_str),
        Some("1.0.0")
    );

    let native = &graph.packages["native-win@1.0.0"];
    assert_eq!(
        native.os.iter().map(String::as_str).collect::<Vec<_>>(),
        vec!["win32"]
    );
    assert_eq!(
        native.cpu.iter().map(String::as_str).collect::<Vec<_>>(),
        vec!["x64"]
    );
    assert_eq!(
        native.libc.iter().map(String::as_str).collect::<Vec<_>>(),
        vec!["glibc"]
    );
}

/// npm sometimes emits `os` / `cpu` / `libc` as scalar strings instead
/// of arrays (e.g. `sass-embedded-linux-arm@1.99.0` ships
/// `"libc": "glibc"`). Verbatim-roundtripped into package-lock.json,
/// the field stays scalar — accept both shapes the same way the
/// pnpm + bun parsers already do.
/// npm copies `os`, `cpu` and `libc` from a package's `package.json` as
/// declared, so a package that publishes `"os": "linux"` keeps a string in
/// the lockfile, which a rewrite must keep, while platform checks read it as
/// the one-entry list it means.
#[test]
fn npm_package_platform_fields_keep_scalar_strings_through_a_rewrite() {
    let tmp = tempfile::NamedTempFile::new().unwrap();
    let content = r#"{
            "name": "scalar-platform-root",
            "version": "1.0.0",
            "lockfileVersion": 3,
            "packages": {
                "": {
                    "name": "scalar-platform-root",
                    "version": "1.0.0",
                    "dependencies": { "sass-embedded-linux-arm": "1.99.0" }
                },
                "node_modules/sass-embedded-linux-arm": {
                    "version": "1.99.0",
                    "resolved": "https://registry.npmjs.org/sass-embedded-linux-arm/-/sass-embedded-linux-arm-1.99.0.tgz",
                    "integrity": "sha512-native",
                    "cpu": "arm",
                    "os": "linux",
                    "libc": [null]
                }
            }
        }"#;
    std::fs::write(tmp.path(), content).unwrap();

    let graph = parse(tmp.path()).unwrap();
    let pkg = &graph.packages["sass-embedded-linux-arm@1.99.0"];
    assert_eq!(pkg.os.as_slice(), ["linux"]);
    assert_eq!(pkg.cpu.as_slice(), ["arm"]);
    assert!(
        pkg.libc.is_empty(),
        "a null entry names no libc: {:?}",
        pkg.libc
    );

    let manifest = aube_manifest::PackageJson {
        name: Some("scalar-platform-root".to_string()),
        version: Some("1.0.0".to_string()),
        dependencies: [("sass-embedded-linux-arm".to_string(), "1.99.0".to_string())]
            .into_iter()
            .collect(),
        ..Default::default()
    };
    let out = tempfile::NamedTempFile::new().unwrap();
    write(out.path(), &graph, &manifest).unwrap();
    let json: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(out.path()).unwrap()).unwrap();
    let entry = &json["packages"]["node_modules/sass-embedded-linux-arm"];
    assert_eq!(entry["cpu"], "arm", "entry: {entry}");
    assert_eq!(entry["os"], "linux", "entry: {entry}");
    assert_eq!(entry["libc"], serde_json::json!([null]), "entry: {entry}");
}

#[test]
fn test_write_npm_preserves_platform_optional_metadata() {
    let mut graph = LockfileGraph::default();
    graph.packages.insert(
        "host@1.0.0".to_string(),
        LockedPackage {
            name: "host".to_string(),
            version: "1.0.0".to_string(),
            integrity: Some("sha512-host".to_string()),
            dep_path: "host@1.0.0".to_string(),
            dependencies: [("native-win".to_string(), "1.0.0".to_string())]
                .into_iter()
                .collect(),
            optional_dependencies: [("native-win".to_string(), "1.0.0".to_string())]
                .into_iter()
                .collect(),
            declared_dependencies: [("native-win".to_string(), "1.0.0".to_string())]
                .into_iter()
                .collect(),
            ..Default::default()
        },
    );
    graph.packages.insert(
        "native-win@1.0.0".to_string(),
        LockedPackage {
            name: "native-win".to_string(),
            version: "1.0.0".to_string(),
            integrity: Some("sha512-native".to_string()),
            dep_path: "native-win@1.0.0".to_string(),
            os: vec!["win32".to_string()].into(),
            cpu: vec!["x64".to_string()].into(),
            libc: vec!["glibc".to_string()].into(),
            ..Default::default()
        },
    );
    graph.importers.insert(
        ".".to_string(),
        vec![DirectDep {
            name: "host".to_string(),
            dep_path: "host@1.0.0".to_string(),
            dep_type: DepType::Production,
            specifier: Some("1.0.0".to_string()),
        }],
    );
    let manifest = aube_manifest::PackageJson {
        name: Some("platform-optional-root".to_string()),
        version: Some("1.0.0".to_string()),
        dependencies: [("host".to_string(), "1.0.0".to_string())]
            .into_iter()
            .collect(),
        ..Default::default()
    };

    let out = tempfile::NamedTempFile::new().unwrap();
    write(out.path(), &graph, &manifest).unwrap();
    let json: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(out.path()).unwrap()).unwrap();

    let host = &json["packages"]["node_modules/host"];
    assert_eq!(host["optionalDependencies"]["native-win"], "1.0.0");
    assert!(
        host.get("dependencies")
            .and_then(|deps| deps.get("native-win"))
            .is_none(),
        "optional child must not be duplicated as a required dependency: {host}",
    );

    let native = &json["packages"]["node_modules/native-win"];
    assert_eq!(native["os"], serde_json::json!(["win32"]));
    assert_eq!(native["cpu"], serde_json::json!(["x64"]));
    assert_eq!(native["libc"], serde_json::json!(["glibc"]));

    let reparsed = parse(out.path()).unwrap();
    let host = &reparsed.packages["host@1.0.0"];
    assert_eq!(
        host.optional_dependencies
            .get("native-win")
            .map(String::as_str),
        Some("1.0.0")
    );
    assert_eq!(
        host.dependencies.get("native-win").map(String::as_str),
        Some("1.0.0")
    );
    let native = &reparsed.packages["native-win@1.0.0"];
    assert_eq!(
        native.os.iter().map(String::as_str).collect::<Vec<_>>(),
        vec!["win32"]
    );
    assert_eq!(
        native.cpu.iter().map(String::as_str).collect::<Vec<_>>(),
        vec!["x64"]
    );
    assert_eq!(
        native.libc.iter().map(String::as_str).collect::<Vec<_>>(),
        vec!["glibc"]
    );
}

/// Regression: `canonical_key_from_dep_path` must strip the
/// peer-context suffix *before* splitting on `@`. A naive
/// `rfind('@')` lands inside the peer suffix and returns the
/// input unchanged, which silently drops every peer-contextualized
/// root dep from the written lockfile. The capped hash form
/// `(<short-hash>)` shares the same canonical identity and is
/// stripped the same way — it also begins at the first `(`.
#[test]
fn test_canonical_key_strips_peer_suffix() {
    assert_eq!(canonical_key_from_dep_path("foo@1.0.0"), "foo@1.0.0");
    assert_eq!(
        canonical_key_from_dep_path("styled-components@6.1.0(react@18.2.0)"),
        "styled-components@6.1.0"
    );
    assert_eq!(
        canonical_key_from_dep_path("@scope/pkg@2.0.0(peer@1.0.0)"),
        "@scope/pkg@2.0.0"
    );
    // Capped suffix: a single parenthesized short hash (pnpm's
    // `createPeerDepGraphHash`), stripped like any other `(…)` tail.
    let hashed = "expo-router@4.0.22(94c00fd028a1b2c3d4e5f60718293a4b)";
    assert_eq!(canonical_key_from_dep_path(hashed), "expo-router@4.0.22");
    assert_eq!(
        child_canonical_key("expo-router", "4.0.22(94c00fd028a1b2c3d4e5f60718293a4b)"),
        "expo-router@4.0.22"
    );
    assert_eq!(
        dep_value_as_version(
            "expo-router",
            "expo-router@4.0.22(94c00fd028a1b2c3d4e5f60718293a4b)"
        ),
        "4.0.22"
    );
}

fn test_manifest() -> aube_manifest::PackageJson {
    aube_manifest::PackageJson {
        name: Some("test".to_string()),
        version: Some("1.0.0".to_string()),
        dependencies: [
            ("foo".to_string(), "^1.0.0".to_string()),
            ("bar".to_string(), "^2.0.0".to_string()),
        ]
        .into_iter()
        .collect(),
        ..Default::default()
    }
}

/// Parse a fixture, write it back, re-parse: the resulting graph
/// must have the same packages, direct deps, and integrity hashes.
/// Catches silent data loss in the hoist/nest walk.
#[test]
fn test_write_roundtrip_multi_version() {
    let tmp = tempfile::NamedTempFile::new().unwrap();
    let content = r#"{
            "name": "test",
            "version": "1.0.0",
            "lockfileVersion": 3,
            "packages": {
                "": {
                    "name": "test",
                    "version": "1.0.0",
                    "dependencies": { "foo": "^1.0.0", "bar": "^2.0.0" }
                },
                "node_modules/bar": {
                    "version": "2.0.0",
                    "integrity": "sha512-top-bar"
                },
                "node_modules/foo": {
                    "version": "1.0.0",
                    "integrity": "sha512-foo",
                    "dependencies": { "bar": "^1.0.0" }
                },
                "node_modules/foo/node_modules/bar": {
                    "version": "1.0.0",
                    "integrity": "sha512-nested-bar"
                }
            }
        }"#;
    std::fs::write(tmp.path(), content).unwrap();

    let graph = parse(tmp.path()).unwrap();
    let manifest = test_manifest();

    let out = tempfile::NamedTempFile::new().unwrap();
    write(out.path(), &graph, &manifest).unwrap();
    let reparsed = parse(out.path()).unwrap();

    // Both versions of bar survived the round-trip.
    assert!(reparsed.packages.contains_key("bar@1.0.0"));
    assert!(reparsed.packages.contains_key("bar@2.0.0"));
    assert!(reparsed.packages.contains_key("foo@1.0.0"));
    assert_eq!(
        reparsed.packages["bar@2.0.0"].integrity.as_deref(),
        Some("sha512-top-bar")
    );
    assert_eq!(
        reparsed.packages["bar@1.0.0"].integrity.as_deref(),
        Some("sha512-nested-bar")
    );
    // foo's nested bar dep still resolves to 1.0.0, not the
    // hoisted 2.0.0. If the writer failed to nest, reparse would
    // snap this to bar@2.0.0. Value is the dep_path tail.
    assert_eq!(
        reparsed.packages["foo@1.0.0"]
            .dependencies
            .get("bar")
            .map(String::as_str),
        Some("1.0.0")
    );
}

/// Dev-only and optional-only packages get the right flags after
/// round-trip so `npm install --omit=dev` on the written file
/// does the right thing.
#[test]
fn test_write_dev_optional_flags() {
    let mut graph = LockfileGraph::default();
    graph.packages.insert(
        "foo@1.0.0".to_string(),
        LockedPackage {
            name: "foo".to_string(),
            version: "1.0.0".to_string(),
            integrity: Some("sha512-foo".to_string()),
            dep_path: "foo@1.0.0".to_string(),
            ..Default::default()
        },
    );
    graph.packages.insert(
        "devdep@1.0.0".to_string(),
        LockedPackage {
            name: "devdep".to_string(),
            version: "1.0.0".to_string(),
            integrity: Some("sha512-dev".to_string()),
            dep_path: "devdep@1.0.0".to_string(),
            ..Default::default()
        },
    );
    graph.importers.insert(
        ".".to_string(),
        vec![
            DirectDep {
                name: "foo".to_string(),
                dep_path: "foo@1.0.0".to_string(),
                dep_type: DepType::Production,
                specifier: None,
            },
            DirectDep {
                name: "devdep".to_string(),
                dep_path: "devdep@1.0.0".to_string(),
                dep_type: DepType::Dev,
                specifier: None,
            },
        ],
    );

    let manifest = aube_manifest::PackageJson {
        name: Some("test".to_string()),
        version: Some("1.0.0".to_string()),
        dependencies: [("foo".to_string(), "^1.0.0".to_string())]
            .into_iter()
            .collect(),
        dev_dependencies: [("devdep".to_string(), "^1.0.0".to_string())]
            .into_iter()
            .collect(),
        ..Default::default()
    };

    let out = tempfile::NamedTempFile::new().unwrap();
    write(out.path(), &graph, &manifest).unwrap();

    let json: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(out.path()).unwrap()).unwrap();
    let packages = &json["packages"];
    assert_eq!(packages["node_modules/devdep"]["dev"], true);
    // Prod dep should have no dev field (skipped when false).
    assert!(packages["node_modules/foo"].get("dev").is_none());
}

/// `lockfileVersion 1` is now SUPPORTED (was rejected before the legacy
/// reader landed). An empty v1 lockfile lifts to an empty graph rather
/// than erroring — the legacy branch fires and the manifest (empty here)
/// drives the importer.
#[test]
fn legacy_v1_empty_lockfile_parses() {
    let tmp = tempfile::NamedTempFile::new().unwrap();
    let content = r#"{
            "name": "test",
            "lockfileVersion": 1,
            "dependencies": {}
        }"#;
    std::fs::write(tmp.path(), content).unwrap();

    let graph = read::parse(tmp.path(), &aube_manifest::PackageJson::default()).unwrap();
    assert!(graph.packages.is_empty());
    assert!(graph.importers["."].is_empty());
}

/// Pre-npm-2.x packages (e.g. `ansi-html-community@0.0.8`) ship
/// `"engines": ["node >= 0.8.0"]` as an array; npm preserves that
/// shape verbatim in v2/v3 lockfiles, and one such entry must not fail
/// the whole read.
#[test]
fn test_parse_legacy_array_engines() {
    let tmp = tempfile::NamedTempFile::new().unwrap();
    let content = r#"{
            "name": "test",
            "version": "1.0.0",
            "lockfileVersion": 3,
            "packages": {
                "": {
                    "name": "test",
                    "version": "1.0.0",
                    "dependencies": { "ansi-html-community": "0.0.8" }
                },
                "node_modules/ansi-html-community": {
                    "version": "0.0.8",
                    "integrity": "sha512-aaa",
                    "engines": ["node >= 0.8.0"]
                }
            }
        }"#;
    std::fs::write(tmp.path(), content).unwrap();

    let graph = parse(tmp.path()).unwrap();
    let pkg = &graph.packages["ansi-html-community@0.0.8"];
    // The array is kept for the rewrite, and constrains nothing, as in npm.
    assert_eq!(
        pkg.engines.declared(),
        Some(&serde_json::json!(["node >= 0.8.0"]))
    );
    assert_eq!(pkg.engines.iter().count(), 0);
}

/// npm writes `"h3-v2": "npm:h3@..."` aliases as a packages entry
/// at `node_modules/h3-v2` with `name: "h3"` and the real registry
/// `resolved:` URL. Aube keys the graph on the *alias* (so
/// `node_modules/h3-v2` ends up at `.aube/h3-v2@.../node_modules/h3-v2`)
/// but remembers the real package name in `alias_of` so fetches
/// and store-index lookups use the URL that actually exists.
#[test]
fn test_parse_npm_alias_dependency() {
    let tmp = tempfile::NamedTempFile::new().unwrap();
    let content = r#"{
            "name": "test",
            "version": "1.0.0",
            "lockfileVersion": 3,
            "packages": {
                "": {
                    "name": "test",
                    "version": "1.0.0",
                    "dependencies": { "h3-v2": "npm:h3@2.0.1-rc.20" }
                },
                "node_modules/h3-v2": {
                    "name": "h3",
                    "version": "2.0.1-rc.20",
                    "resolved": "https://registry.npmjs.org/h3/-/h3-2.0.1-rc.20.tgz",
                    "integrity": "sha512-aliased"
                }
            }
        }"#;
    std::fs::write(tmp.path(), content).unwrap();

    let graph = parse(tmp.path()).unwrap();
    assert_eq!(graph.packages.len(), 1);
    // Graph key and LockedPackage.name both carry the alias —
    // that's what consumers (and the linker's folder-name logic)
    // refer to when they say "h3-v2".
    let pkg = graph
        .packages
        .get("h3-v2@2.0.1-rc.20")
        .expect("aliased entry should be keyed by the alias dep_path");
    assert_eq!(pkg.name, "h3-v2");
    assert_eq!(pkg.version, "2.0.1-rc.20");
    assert_eq!(pkg.alias_of.as_deref(), Some("h3"));
    assert_eq!(pkg.registry_name(), "h3");
    // `resolved:` round-trips into `tarball_url` so the fetcher
    // skips re-deriving from the alias-qualified name (which
    // would 404 the registry).
    assert_eq!(
        pkg.tarball_url.as_deref(),
        Some("https://registry.npmjs.org/h3/-/h3-2.0.1-rc.20.tgz")
    );

    let root = graph.importers.get(".").unwrap();
    assert_eq!(root.len(), 1);
    assert_eq!(root[0].name, "h3-v2");
    assert_eq!(root[0].dep_path, "h3-v2@2.0.1-rc.20");
}

/// Non-aliased entries (the common case) leave `alias_of` unset
/// and `registry_name()` degenerates to `name`. Regression guard
/// against over-aggressive alias detection that would flag every
/// entry carrying an explicit `name:` field (npm sometimes emits
/// one for non-aliased roots too).
#[test]
fn test_parse_non_alias_preserves_empty_alias_of() {
    let tmp = tempfile::NamedTempFile::new().unwrap();
    let content = r#"{
            "name": "test",
            "version": "1.0.0",
            "lockfileVersion": 3,
            "packages": {
                "": {
                    "name": "test",
                    "version": "1.0.0",
                    "dependencies": { "foo": "^1.0.0" }
                },
                "node_modules/foo": {
                    "name": "foo",
                    "version": "1.2.3",
                    "integrity": "sha512-foo"
                }
            }
        }"#;
    std::fs::write(tmp.path(), content).unwrap();

    let graph = parse(tmp.path()).unwrap();
    let pkg = &graph.packages["foo@1.2.3"];
    assert_eq!(pkg.name, "foo");
    assert!(pkg.alias_of.is_none());
    assert_eq!(pkg.registry_name(), "foo");
    assert!(pkg.tarball_url.is_none());
}

/// Round-trip: writer must emit `name:` and `resolved:` for the
/// aliased entry so a subsequent `parse()` still recognizes it as
/// an alias. Without both fields the re-parser would see
/// `node_modules/h3-v2` with no `name:` and treat it as a plain
/// package called `h3-v2` — which doesn't exist on the registry.
#[test]
fn test_write_roundtrip_npm_alias() {
    let mut graph = LockfileGraph::default();
    graph.packages.insert(
        "h3-v2@2.0.1-rc.20".to_string(),
        LockedPackage {
            name: "h3-v2".to_string(),
            version: "2.0.1-rc.20".to_string(),
            integrity: Some("sha512-aliased".to_string()),
            dep_path: "h3-v2@2.0.1-rc.20".to_string(),
            alias_of: Some("h3".to_string()),
            tarball_url: Some("https://registry.npmjs.org/h3/-/h3-2.0.1-rc.20.tgz".to_string()),
            ..Default::default()
        },
    );
    graph.importers.insert(
        ".".to_string(),
        vec![DirectDep {
            name: "h3-v2".to_string(),
            dep_path: "h3-v2@2.0.1-rc.20".to_string(),
            dep_type: DepType::Production,
            specifier: Some("npm:h3@2.0.1-rc.20".to_string()),
        }],
    );

    let manifest = test_manifest();
    let out = tempfile::NamedTempFile::new().unwrap();
    write(out.path(), &graph, &manifest).unwrap();

    let body = std::fs::read_to_string(out.path()).unwrap();
    assert!(
        body.contains("\"name\": \"h3\""),
        "expected `name: h3` emitted for aliased entry; got:\n{body}"
    );
    assert!(
        body.contains("\"resolved\": \"https://registry.npmjs.org/h3/-/h3-2.0.1-rc.20.tgz\""),
        "expected `resolved:` URL emitted for aliased entry; got:\n{body}"
    );

    let reparsed = parse(out.path()).unwrap();
    let pkg = &reparsed.packages["h3-v2@2.0.1-rc.20"];
    assert_eq!(pkg.alias_of.as_deref(), Some("h3"));
    assert_eq!(pkg.registry_name(), "h3");
}

/// npm v7+ writes `peerDependencies` / `peerDependenciesMeta` onto
/// every package entry. The parser must populate the matching
/// `LockedPackage` fields so the resolver's `apply_peer_contexts`
/// pass (run on npm-lockfile installs to wire peer siblings in the
/// isolated virtual store) actually has peer info to work with.
/// Before this parser change, peer-dependent packages like
/// `@tanstack/devtools-vite` would install without a sibling
/// `vite` link and die at runtime.
#[test]
fn test_parse_peer_dependencies() {
    let tmp = tempfile::NamedTempFile::new().unwrap();
    let content = r#"{
            "name": "peer-test",
            "version": "1.0.0",
            "lockfileVersion": 3,
            "packages": {
                "": {
                    "name": "peer-test",
                    "version": "1.0.0",
                    "dependencies": { "devtools-vite": "0.6.0", "vite": "8.0.0" }
                },
                "node_modules/devtools-vite": {
                    "version": "0.6.0",
                    "integrity": "sha512-a",
                    "peerDependencies": {
                        "vite": "^6.0.0 || ^7.0.0 || ^8.0.0"
                    },
                    "peerDependenciesMeta": {
                        "vite": { "optional": false }
                    }
                },
                "node_modules/vite": {
                    "version": "8.0.0",
                    "integrity": "sha512-b"
                }
            }
        }"#;
    std::fs::write(tmp.path(), content).unwrap();

    let graph = parse(tmp.path()).unwrap();
    let devtools = &graph.packages["devtools-vite@0.6.0"];
    assert_eq!(
        devtools.peer_dependencies.get("vite").map(String::as_str),
        Some("^6.0.0 || ^7.0.0 || ^8.0.0")
    );
    assert_eq!(
        devtools
            .peer_dependencies_meta
            .get("vite")
            .map(|m| m.optional),
        Some(false)
    );
}

/// npm records the copy of a peer each dependent sees — hoisted to the
/// root when it satisfies, nested beside the dependent when the root's
/// copy does not — and never through a regular dependency edge. The
/// reader carries that placement as a dependency edge: `react-dom`,
/// reached only through a transitive package's peer, stays reachable, and
/// the peer pass takes the nested `eslint` 9 instead of the root's 10.
#[test]
fn test_parse_records_peer_placement_as_dependency_edge() {
    let tmp = tempfile::NamedTempFile::new().unwrap();
    let content = r#"{
            "name": "peer-placement",
            "version": "1.0.0",
            "lockfileVersion": 3,
            "packages": {
                "": {
                    "name": "peer-placement",
                    "version": "1.0.0",
                    "dependencies": { "tcompare": "^15.0.0", "eslint": "^10.0.0", "plugin": "^1.0.0" }
                },
                "node_modules/tcompare": {
                    "version": "15.0.0",
                    "dependencies": { "react-element-to-jsx-string": "^15.0.0" }
                },
                "node_modules/react-element-to-jsx-string": {
                    "version": "15.0.0",
                    "peerDependencies": { "react": "^18.0.0", "react-dom": "^18.0.0", "absent": "*", "extra": "*" },
                    "peerDependenciesMeta": { "extra": { "optional": true } }
                },
                "node_modules/extra": { "version": "1.0.0", "peer": true },
                "node_modules/react": { "version": "18.3.1", "peer": true },
                "node_modules/react-dom": {
                    "version": "18.3.1",
                    "peer": true,
                    "peerDependencies": { "react": "^18.3.1" }
                },
                "node_modules/eslint": { "version": "10.0.0" },
                "node_modules/plugin": {
                    "version": "1.0.0",
                    "peerDependencies": { "eslint": "^9.0.0" }
                },
                "node_modules/plugin/node_modules/eslint": { "version": "9.0.0", "peer": true }
            }
        }"#;
    std::fs::write(tmp.path(), content).unwrap();

    let graph = parse(tmp.path()).unwrap();
    let jsx = &graph.packages["react-element-to-jsx-string@15.0.0"];
    assert_eq!(
        jsx.dependencies,
        [
            ("extra".to_string(), "1.0.0".to_string()),
            ("react".to_string(), "18.3.1".to_string()),
            ("react-dom".to_string(), "18.3.1".to_string()),
        ]
        .into_iter()
        .collect::<BTreeMap<_, _>>(),
        "hoisted peers are recorded by placement; an unplaced one is not invented"
    );
    assert_eq!(
        jsx.optional_dependencies,
        [("extra".to_string(), "1.0.0".to_string())]
            .into_iter()
            .collect::<BTreeMap<_, _>>(),
        "an optional peer is an optional edge"
    );
    assert!(
        jsx.declared_dependencies.is_empty(),
        "a placed peer carries no declared range"
    );
    assert_eq!(
        graph.packages["plugin@1.0.0"]
            .dependencies
            .get("eslint")
            .map(String::as_str),
        Some("9.0.0"),
        "the nested copy beside the dependent wins over the root's"
    );

    // The placement is a graph edge, not a declared dependency: the
    // re-emitted entry lists the peer under `peerDependencies` only.
    let out = tempfile::NamedTempFile::new().unwrap();
    let manifest = aube_manifest::PackageJson {
        name: Some("peer-placement".to_string()),
        version: Some("1.0.0".to_string()),
        dependencies: [
            ("tcompare".to_string(), "^15.0.0".to_string()),
            ("eslint".to_string(), "^10.0.0".to_string()),
            ("plugin".to_string(), "^1.0.0".to_string()),
        ]
        .into_iter()
        .collect(),
        ..Default::default()
    };
    write(out.path(), &graph, &manifest).unwrap();
    let written: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(out.path()).unwrap()).unwrap();
    let entry = &written["packages"]["node_modules/react-element-to-jsx-string"];
    assert!(
        entry.get("dependencies").is_none() && entry.get("optionalDependencies").is_none(),
        "a placed peer must not be re-emitted as a dependency; got {entry}"
    );
    assert_eq!(entry["peerDependencies"]["react-dom"], "^18.0.0");
    // npm flags a package every path reaches through a peer edge; a root
    // dependency and a package below it are not flagged.
    for key in [
        "node_modules/react",
        "node_modules/react-dom",
        "node_modules/extra",
    ] {
        assert_eq!(written["packages"][key]["peer"], true, "{key} is peer-only");
    }
    for key in [
        "node_modules/eslint",
        "node_modules/tcompare",
        "node_modules/react-element-to-jsx-string",
    ] {
        assert!(
            written["packages"][key].get("peer").is_none(),
            "{key} is not peer-only"
        );
    }
    assert_eq!(
        written["packages"]["node_modules/plugin/node_modules/eslint"]["peer"],
        true
    );
}

/// A lockfile real npm wrote for a project whose only peer (`react`,
/// under `react-dom` and `react-redux`) npm auto-installed and flagged
/// `peer: true` must come back byte-identical: the flag is recomputed
/// from reachability, and the peer edge the reader records stays out of
/// every `dependencies` section.
#[test]
fn test_write_byte_identical_to_native_npm_with_peer_flags() {
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/npm-native-peer.json");
    let original = std::fs::read_to_string(&fixture)
        .unwrap()
        .replace("\r\n", "\n");
    let graph = parse(&fixture).unwrap();
    let manifest = aube_manifest::PackageJson {
        name: Some("aube-lockfile-peer-flags".to_string()),
        version: Some("1.0.0".to_string()),
        dependencies: [("react-dom".to_string(), "18.3.1".to_string())]
            .into_iter()
            .collect(),
        dev_dependencies: [("react-redux".to_string(), "9.2.0".to_string())]
            .into_iter()
            .collect(),
        ..Default::default()
    };
    let tmp = tempfile::NamedTempFile::new().unwrap();
    write(tmp.path(), &graph, &manifest).unwrap();
    let written = std::fs::read_to_string(tmp.path()).unwrap();
    if written != original {
        panic!(
            "npm writer drifted from native npm output.\n\n--- expected ---\n{original}\n--- got ---\n{written}"
        );
    }
}

/// The root's own declared peer, and a workspace member's, are entered
/// on their importers as production direct deps — the shape the resolver
/// seeds under auto-install-peers — but real npm flags the providers
/// `peer: true`, because no dependency edge reaches them. Lockfile from
/// npm 11.19.0 for a root with `peerDependencies: { react }` and a member
/// with `peerDependencies: { react-dom }`, and nothing else declared: every
/// package in it carries the flag, and the round trip keeps each one.
#[test]
fn test_write_byte_identical_to_native_npm_with_importer_peers() {
    let fixture =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/npm-native-root-peer.json");
    let original = std::fs::read_to_string(&fixture)
        .unwrap()
        .replace("\r\n", "\n");
    let graph = parse(&fixture).unwrap();
    let manifest: aube_manifest::PackageJson = serde_json::from_str(
        r#"{
            "name": "root-peer",
            "version": "1.0.0",
            "workspaces": ["packages/*"],
            "peerDependencies": { "react": "18.3.1" }
        }"#,
    )
    .unwrap();
    // Rewritten in place, as an install rewrites the project's lockfile:
    // the writer keeps the existing file's root placements.
    let dir = tempfile::tempdir().unwrap();
    let lock = dir.path().join("package-lock.json");
    std::fs::copy(&fixture, &lock).unwrap();
    write(&lock, &graph, &manifest).unwrap();
    let written = std::fs::read_to_string(&lock).unwrap();
    if written != original {
        panic!(
            "npm writer drifted from native npm output.\n\n--- expected ---\n{original}\n--- got ---\n{written}"
        );
    }
}

/// npm can record a package linked to itself one level down —
/// puppeteer's lockfile carries `…/browserslist/node_modules/browserslist`
/// as a `link` back to `…/browserslist`. The registry package must still
/// be registered as such, with its dependency resolved to it, rather than
/// be taken for a local source.
#[test]
fn test_parse_self_link_under_a_registry_package() {
    let tmp = tempfile::NamedTempFile::new().unwrap();
    let content = r#"{
            "name": "self-link",
            "version": "1.0.0",
            "lockfileVersion": 3,
            "packages": {
                "": {
                    "name": "self-link",
                    "version": "1.0.0",
                    "dependencies": { "a": "^1.0.0" }
                },
                "node_modules/a": {
                    "version": "1.0.0",
                    "resolved": "https://registry.npmjs.org/a/-/a-1.0.0.tgz",
                    "integrity": "sha512-a",
                    "dependencies": { "b": "^4.0.0" }
                },
                "node_modules/a/node_modules/b": {
                    "version": "4.28.8",
                    "resolved": "https://registry.npmjs.org/b/-/b-4.28.8.tgz",
                    "integrity": "sha512-b"
                },
                "node_modules/a/node_modules/b/node_modules/b": {
                    "resolved": "node_modules/a/node_modules/b",
                    "link": true
                },
                "node_modules/a/node_modules/b/node_modules/c": {
                    "version": "1.0.0",
                    "resolved": "https://registry.npmjs.org/c/-/c-1.0.0.tgz",
                    "integrity": "sha512-c",
                    "peerDependencies": { "b": ">=4.0.0" }
                }
            }
        }"#;
    std::fs::write(tmp.path(), content).unwrap();

    let graph = parse(tmp.path()).unwrap();
    let b = graph.packages.get("b@4.28.8").unwrap_or_else(|| {
        panic!(
            "b@4.28.8 missing; packages: {:?}",
            graph.packages.keys().collect::<Vec<_>>()
        )
    });
    assert!(
        b.local_source.is_none(),
        "b is a registry package: {:?}",
        b.local_source
    );
    assert_eq!(b.integrity.as_deref(), Some("sha512-b"));
    assert_eq!(
        graph.packages["a@1.0.0"]
            .dependencies
            .get("b")
            .map(String::as_str),
        Some("4.28.8")
    );
    // The link is what a nested dependent's peer resolves through.
    assert_eq!(
        graph.packages["c@1.0.0"]
            .dependencies
            .get("b")
            .map(String::as_str),
        Some("4.28.8")
    );
    assert!(
        !graph.packages.keys().any(|k| k.starts_with("b@link")),
        "no local package is synthesized for the pointer: {:?}",
        graph.packages.keys().collect::<Vec<_>>()
    );
}

/// Packages without peer fields keep both maps empty — guard
/// against accidental defaulting to `optional: true` or spurious
/// keys showing up in the LockedPackage from serde leak paths.
#[test]
fn test_parse_no_peer_fields_stays_empty() {
    let tmp = tempfile::NamedTempFile::new().unwrap();
    let content = r#"{
            "name": "no-peers",
            "version": "1.0.0",
            "lockfileVersion": 3,
            "packages": {
                "": { "name": "no-peers", "version": "1.0.0", "dependencies": { "foo": "1.0.0" } },
                "node_modules/foo": { "version": "1.0.0", "integrity": "sha512-x" }
            }
        }"#;
    std::fs::write(tmp.path(), content).unwrap();

    let graph = parse(tmp.path()).unwrap();
    let foo = &graph.packages["foo@1.0.0"];
    assert!(foo.peer_dependencies.is_empty());
    assert!(foo.peer_dependencies_meta.is_empty());
}

/// Writer round-trips `peerDependencies` so a second `parse()` on
/// the rewritten lockfile still feeds the peer-context pass. The
/// install path writes out the lockfile after every install; if
/// peers vanished on the first write-back, the *next* install
/// would ship without peer siblings again.
#[test]
fn test_write_roundtrip_peer_dependencies() {
    let mut graph = LockfileGraph::default();
    let mut peer_deps = BTreeMap::new();
    peer_deps.insert("vite".to_string(), "^6.0.0 || ^7.0.0 || ^8.0.0".to_string());
    // Include an `optional: true` entry so the round-trip covers
    // `peerDependenciesMeta` — without it, the writer's meta
    // block isn't exercised and the round-trip would silently
    // re-flag the peer as required on every subsequent install
    // (see `hoist_auto_installed_peers` + `detect_unmet_peers`,
    // which key off `optional`).
    let mut peer_deps_meta = BTreeMap::new();
    peer_deps_meta.insert("vite".to_string(), crate::PeerDepMeta { optional: true });
    graph.packages.insert(
        "devtools-vite@0.6.0".to_string(),
        LockedPackage {
            name: "devtools-vite".to_string(),
            version: "0.6.0".to_string(),
            integrity: Some("sha512-a".to_string()),
            dep_path: "devtools-vite@0.6.0".to_string(),
            peer_dependencies: peer_deps,
            peer_dependencies_meta: peer_deps_meta,
            ..Default::default()
        },
    );
    graph.packages.insert(
        "vite@8.0.0".to_string(),
        LockedPackage {
            name: "vite".to_string(),
            version: "8.0.0".to_string(),
            integrity: Some("sha512-b".to_string()),
            dep_path: "vite@8.0.0".to_string(),
            ..Default::default()
        },
    );
    graph.importers.insert(
        ".".to_string(),
        vec![
            DirectDep {
                name: "devtools-vite".to_string(),
                dep_path: "devtools-vite@0.6.0".to_string(),
                dep_type: DepType::Production,
                specifier: None,
            },
            DirectDep {
                name: "vite".to_string(),
                dep_path: "vite@8.0.0".to_string(),
                dep_type: DepType::Production,
                specifier: None,
            },
        ],
    );

    let manifest = test_manifest();
    let out = tempfile::NamedTempFile::new().unwrap();
    write(out.path(), &graph, &manifest).unwrap();

    let body = std::fs::read_to_string(out.path()).unwrap();
    assert!(
        body.contains("\"peerDependencies\""),
        "expected peerDependencies block to round-trip; got:\n{body}"
    );
    assert!(
        body.contains("\"peerDependenciesMeta\""),
        "expected peerDependenciesMeta block to round-trip; got:\n{body}"
    );

    let reparsed = parse(out.path()).unwrap();
    let devtools = &reparsed.packages["devtools-vite@0.6.0"];
    assert_eq!(
        devtools.peer_dependencies.get("vite").map(String::as_str),
        Some("^6.0.0 || ^7.0.0 || ^8.0.0")
    );
    assert_eq!(
        devtools
            .peer_dependencies_meta
            .get("vite")
            .map(|m| m.optional),
        Some(true),
        "peerDependenciesMeta.optional must survive write → parse round-trip"
    );
}

#[test]
fn test_parse_npm_workspace_importers() {
    let tmp = tempfile::NamedTempFile::new().unwrap();
    let content = r#"{
            "name": "workspace-root",
            "version": "1.0.0",
            "lockfileVersion": 3,
            "packages": {
                "": {
                    "name": "workspace-root",
                    "version": "1.0.0",
                    "workspaces": ["web"]
                },
                "node_modules/mise-versions-web": {
                    "resolved": "web",
                    "link": true
                },
                "web": {
                    "name": "mise-versions-web",
                    "version": "0.0.1",
                    "dependencies": { "astro": "^6.0.0" },
                    "devDependencies": { "vite": "^7.3.2" }
                },
                "web/node_modules/astro": {
                    "version": "6.2.1",
                    "integrity": "sha512-astro"
                },
                "web/node_modules/vite": {
                    "version": "7.3.2",
                    "integrity": "sha512-vite"
                }
            }
        }"#;
    std::fs::write(tmp.path(), content).unwrap();

    let graph = parse(tmp.path()).unwrap();
    let root = graph.importers.get(".").expect("root importer");
    assert_eq!(root.len(), 1);
    assert_eq!(root[0].name, "mise-versions-web");
    assert!(matches!(
        graph.packages[&root[0].dep_path].local_source,
        Some(LocalSource::Link(_))
    ));

    let web = graph.importers.get("web").expect("web importer");
    assert_eq!(web.len(), 2);
    assert!(web.iter().any(|dep| {
        dep.name == "astro"
            && dep.dep_type == DepType::Production
            && dep.specifier.as_deref() == Some("^6.0.0")
    }));
    assert!(web.iter().any(|dep| {
        dep.name == "vite"
            && dep.dep_type == DepType::Dev
            && dep.specifier.as_deref() == Some("^7.3.2")
    }));
}

/// A local directory dependency's target is an importer, as npm installs
/// its dependencies, but no workspace member.
///
/// npm keys both a member (`packages/app`) and a `file:` target
/// (`vendor/local`) as a bare path carrying `name`/`version`, and gives
/// both a `link: true` record. The freshness check must not take
/// `vendor/local` for a member the workspace lost — `workspace importer
/// vendor/local is in the lockfile but not in the workspace` — which
/// rejected every `--frozen-lockfile`, INCLUDING against lockfiles npm
/// itself wrote.
///
/// The root entry's own `workspaces` patterns are what separate members
/// from the rest, so the fixture below is shaped exactly as npm writes it:
/// a braced pattern and a negation, to pin that the reader shares the
/// discovery walk's matching rather than doing something simpler.
#[test]
fn test_parse_npm_local_dep_target_is_not_a_workspace_member() {
    let tmp = tempfile::NamedTempFile::new().unwrap();
    let content = r#"{
            "name": "root",
            "version": "1.0.0",
            "lockfileVersion": 3,
            "packages": {
                "": {
                    "name": "root",
                    "version": "1.0.0",
                    "workspaces": ["packages/*", "tools/{a,b}", "!packages/skipped"]
                },
                "node_modules/@w/app": { "resolved": "packages/app", "link": true },
                "node_modules/@w/tool": { "resolved": "tools/b", "link": true },
                "node_modules/@w/skipped": { "resolved": "packages/skipped", "link": true },
                "packages/app": {
                    "name": "@w/app",
                    "version": "1.0.0",
                    "dependencies": { "shared": "file:../../vendor/local" }
                },
                "packages/skipped": { "name": "@w/skipped", "version": "1.0.0" },
                "tools/b": { "name": "@w/tool", "version": "1.0.0" },
                "vendor/local": { "name": "shared", "version": "1.0.0" },
                "packages/app/node_modules/shared": {
                    "resolved": "vendor/local",
                    "link": true
                }
            }
        }"#;
    std::fs::write(tmp.path(), content).unwrap();

    let graph = parse(tmp.path()).unwrap();

    assert!(
        graph.importers.contains_key("packages/app"),
        "a globbed member stays an importer, got {:?}",
        graph.importers.keys().collect::<Vec<_>>()
    );
    assert!(
        graph.importers.contains_key("tools/b"),
        "a BRACED member stays an importer -- excluding one breaks its \
         install, which is the expensive direction, got {:?}",
        graph.importers.keys().collect::<Vec<_>>()
    );
    assert_eq!(
        graph.file_link_importers().into_iter().collect::<Vec<_>>(),
        ["vendor/local"],
        "a local dep target is the importer of a `file:` link"
    );
    assert!(
        !graph.importers.contains_key("packages/skipped"),
        "a negated pattern excludes the member, matching the discovery \
         walk, got {:?}",
        graph.importers.keys().collect::<Vec<_>>()
    );

    let manifest = |json: &str| serde_json::from_str::<aube_manifest::PackageJson>(json).unwrap();
    let members = [
        (
            ".".to_string(),
            manifest(
                r#"{"name":"root","version":"1.0.0","workspaces":["packages/*","tools/{a,b}","!packages/skipped"]}"#,
            ),
        ),
        (
            "packages/app".to_string(),
            manifest(
                r#"{"name":"@w/app","version":"1.0.0","dependencies":{"shared":"file:../../vendor/local"}}"#,
            ),
        ),
        (
            "tools/b".to_string(),
            manifest(r#"{"name":"@w/tool","version":"1.0.0"}"#),
        ),
    ];
    assert_eq!(
        graph.check_drift_workspace(&members, &BTreeMap::new(), &[], &Default::default(), true),
        DriftStatus::Fresh
    );
}

#[test]
fn test_parse_npm_workspace_importer_keeps_nested_conflicting_direct_dep() {
    let tmp = tempfile::NamedTempFile::new().unwrap();
    let content = r#"{
            "name": "workspace-root",
            "version": "1.0.0",
            "lockfileVersion": 3,
            "packages": {
                "": {
                    "name": "workspace-root",
                    "version": "1.0.0",
                    "workspaces": ["packages/*"],
                    "dependencies": { "commander": "^5.0.0" }
                },
                "node_modules/commander": {
                    "version": "5.1.0",
                    "integrity": "sha512-commander5"
                },
                "node_modules/tempo": {
                    "resolved": "packages/cli",
                    "link": true
                },
                "packages/cli": {
                    "name": "tempo",
                    "version": "1.0.0",
                    "dependencies": { "commander": "^12.1.0" }
                },
                "packages/cli/node_modules/commander": {
                    "version": "12.1.0",
                    "integrity": "sha512-commander12"
                }
            }
        }"#;
    std::fs::write(tmp.path(), content).unwrap();

    let graph = parse(tmp.path()).unwrap();
    let root_commander = graph.importers["."]
        .iter()
        .find(|dep| dep.name == "commander")
        .expect("root commander direct dep");
    assert_eq!(root_commander.dep_path, "commander@5.1.0");
    assert_eq!(root_commander.specifier.as_deref(), Some("^5.0.0"));

    let cli_commander = graph.importers["packages/cli"]
        .iter()
        .find(|dep| dep.name == "commander")
        .expect("workspace commander direct dep");
    assert_eq!(cli_commander.dep_path, "commander@12.1.0");
    assert_eq!(cli_commander.specifier.as_deref(), Some("^12.1.0"));
}

#[test]
fn test_write_npm_workspace_importers() {
    let mut graph = LockfileGraph::default();
    let web_link = LocalSource::Link(PathBuf::from("web"));
    let web_dep_path = web_link.dep_path("mise-versions-web");
    graph.packages.insert(
        web_dep_path.clone(),
        LockedPackage {
            name: "mise-versions-web".to_string(),
            version: "0.0.1".to_string(),
            dep_path: web_dep_path.clone(),
            local_source: Some(web_link),
            ..Default::default()
        },
    );
    graph.packages.insert(
        "astro@6.2.1".to_string(),
        LockedPackage {
            name: "astro".to_string(),
            version: "6.2.1".to_string(),
            integrity: Some("sha512-astro".to_string()),
            dep_path: "astro@6.2.1".to_string(),
            ..Default::default()
        },
    );
    graph.packages.insert(
        "vite@7.3.2".to_string(),
        LockedPackage {
            name: "vite".to_string(),
            version: "7.3.2".to_string(),
            integrity: Some("sha512-vite".to_string()),
            dep_path: "vite@7.3.2".to_string(),
            ..Default::default()
        },
    );
    graph.importers.insert(
        ".".to_string(),
        vec![DirectDep {
            name: "mise-versions-web".to_string(),
            dep_path: web_dep_path.clone(),
            dep_type: DepType::Production,
            specifier: None,
        }],
    );
    graph.importers.insert(
        "web".to_string(),
        vec![
            DirectDep {
                name: "astro".to_string(),
                dep_path: "astro@6.2.1".to_string(),
                dep_type: DepType::Production,
                specifier: Some("^6.0.0".to_string()),
            },
            DirectDep {
                name: "vite".to_string(),
                dep_path: "vite@7.3.2".to_string(),
                dep_type: DepType::Dev,
                specifier: Some("^7.3.2".to_string()),
            },
        ],
    );

    let manifest = aube_manifest::PackageJson {
        name: Some("workspace-root".to_string()),
        version: Some("1.0.0".to_string()),
        ..Default::default()
    };
    let out = tempfile::NamedTempFile::new().unwrap();
    write(out.path(), &graph, &manifest).unwrap();

    let json: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(out.path()).unwrap()).unwrap();
    assert_eq!(
        json["packages"]["node_modules/mise-versions-web"]["link"],
        true
    );
    assert_eq!(
        json["packages"]["node_modules/mise-versions-web"]["resolved"],
        "web"
    );
    assert_eq!(json["packages"]["web"]["dependencies"]["astro"], "^6.0.0");
    assert_eq!(json["packages"]["web"]["devDependencies"]["vite"], "^7.3.2");
    // Nothing else wants either name, so both go to the root, as npm puts
    // them.
    assert_eq!(json["packages"]["node_modules/astro"]["version"], "6.2.1");
    assert_eq!(json["packages"]["node_modules/vite"]["version"], "7.3.2");
    assert!(json["packages"].get("web/node_modules/astro").is_none());

    let reparsed = parse(out.path()).unwrap();
    assert!(reparsed.importers.contains_key("web"));
}

/// When the root tree already hoists a package to
/// `node_modules/<name>`, the workspace tree must NOT emit a
/// redundant `<workspace>/node_modules/<name>` for the same
/// version — Node's upward `node_modules` walk resolves the root
/// copy. Real `npm install` omits the redundant entry, and
/// emitting it produces a diff on every round-trip.
#[test]
fn test_write_npm_workspace_skips_root_hoisted_dups() {
    let mut graph = LockfileGraph::default();
    let web_link = LocalSource::Link(PathBuf::from("web"));
    let web_dep_path = web_link.dep_path("workspace-web");
    graph.packages.insert(
        web_dep_path.clone(),
        LockedPackage {
            name: "workspace-web".to_string(),
            version: "0.0.1".to_string(),
            dep_path: web_dep_path.clone(),
            local_source: Some(web_link),
            ..Default::default()
        },
    );
    graph.packages.insert(
        "astro@6.2.1".to_string(),
        LockedPackage {
            name: "astro".to_string(),
            version: "6.2.1".to_string(),
            integrity: Some("sha512-astro".to_string()),
            dep_path: "astro@6.2.1".to_string(),
            ..Default::default()
        },
    );
    graph.importers.insert(
        ".".to_string(),
        vec![
            DirectDep {
                name: "astro".to_string(),
                dep_path: "astro@6.2.1".to_string(),
                dep_type: DepType::Production,
                specifier: Some("^6.0.0".to_string()),
            },
            DirectDep {
                name: "workspace-web".to_string(),
                dep_path: web_dep_path.clone(),
                dep_type: DepType::Production,
                specifier: None,
            },
        ],
    );
    graph.importers.insert(
        "web".to_string(),
        vec![DirectDep {
            name: "astro".to_string(),
            dep_path: "astro@6.2.1".to_string(),
            dep_type: DepType::Production,
            specifier: Some("^6.0.0".to_string()),
        }],
    );

    let manifest = aube_manifest::PackageJson {
        name: Some("workspace-root".to_string()),
        version: Some("1.0.0".to_string()),
        dependencies: [("astro".to_string(), "^6.0.0".to_string())]
            .into_iter()
            .collect(),
        ..Default::default()
    };
    let out = tempfile::NamedTempFile::new().unwrap();
    write(out.path(), &graph, &manifest).unwrap();

    let json: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(out.path()).unwrap()).unwrap();
    assert_eq!(json["packages"]["node_modules/astro"]["version"], "6.2.1");
    assert!(
        json["packages"].get("web/node_modules/astro").is_none(),
        "redundant workspace-nested astro should not be emitted"
    );
}

/// Byte-parity with a real `npm install`-generated lockfile. The
/// fixture at `tests/fixtures/npm-native.json` was produced by
/// `npm install` (v11) against a `{ chalk, picocolors, semver }`
/// manifest. A parse → write round-trip must reproduce the exact
/// bytes. Covers `resolved:` on every entry, `license:` /
/// `engines:` / `bin:` / `funding:` field preservation, and the
/// sibling declared-range preservation that rides on
/// `declared_dependencies`.
#[test]
fn test_write_byte_identical_to_native_npm() {
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/npm-native.json");
    // Same LF normalization as the pnpm / bun byte-parity tests —
    // Windows' `core.autocrlf=true` rewrites the checked-out
    // fixture to CRLF even with `.gitattributes eol=lf`.
    let original = std::fs::read_to_string(&fixture)
        .unwrap()
        .replace("\r\n", "\n");
    let graph = parse(&fixture).unwrap();
    let manifest = aube_manifest::PackageJson {
        name: Some("aube-lockfile-stability".to_string()),
        version: Some("1.0.0".to_string()),
        dependencies: [
            ("chalk".to_string(), "^4.1.2".to_string()),
            ("picocolors".to_string(), "^1.1.1".to_string()),
            ("semver".to_string(), "^7.6.3".to_string()),
        ]
        .into_iter()
        .collect(),
        ..Default::default()
    };

    let tmp = tempfile::NamedTempFile::new().unwrap();
    write(tmp.path(), &graph, &manifest).unwrap();
    let written = std::fs::read_to_string(tmp.path()).unwrap();

    if written != original {
        panic!(
            "npm writer drifted from native npm output.\n\n--- expected ---\n{original}\n--- got ---\n{written}"
        );
    }
}

#[test]
fn test_parse_workspace_links() {
    let tmp = tempfile::NamedTempFile::new().unwrap();
    let content = r#"{
            "name": "workspace-root",
            "version": "1.0.0",
            "lockfileVersion": 3,
            "packages": {
                "": {
                    "name": "workspace-root",
                    "version": "1.0.0",
                    "dependencies": { "@scope/app": "file:packages/app" }
                },
                "node_modules/@scope/app": {
                    "resolved": "packages/app",
                    "link": true
                },
                "node_modules/chalk": {
                    "version": "5.4.1",
                    "integrity": "sha512-chalk"
                },
                "packages/app": {
                    "name": "@scope/app",
                    "version": "0.68.1",
                    "dependencies": {
                        "chalk": "^5.4.1"
                    }
                }
            }
        }"#;
    std::fs::write(tmp.path(), content).unwrap();

    let graph = parse(tmp.path()).unwrap();
    let dep_path = LocalSource::Link(PathBuf::from("packages/app")).dep_path("@scope/app");

    let importer = &graph.importers["."];
    assert_eq!(importer.len(), 1);
    assert_eq!(importer[0].name, "@scope/app");
    assert_eq!(importer[0].dep_path, dep_path);
    assert!(matches!(importer[0].dep_type, DepType::Production));
    // The declared range from the root entry's `dependencies` value is
    // now carried through as the importer specifier (a `file:` workspace
    // link declares `file:packages/app`).
    assert_eq!(importer[0].specifier.as_deref(), Some("file:packages/app"));

    let app = &graph.packages[&importer[0].dep_path];
    assert_eq!(app.version, "0.68.1");
    assert_eq!(
        app.local_source,
        Some(LocalSource::Link(PathBuf::from("packages/app")))
    );
    assert_eq!(
        app.dependencies.get("chalk").map(String::as_str),
        Some("5.4.1")
    );
    assert!(!graph.packages.contains_key("@scope/app@0.68.1"));
}

/// npm workspaces that aren't listed in the root manifest's
/// `dependencies`/`devDependencies` still get a `node_modules/<name>`
/// link entry in the lockfile — npm symlinks every workspace member
/// at the workspace root regardless. The siemens/element repo
/// (https://github.com/siemens/element) hits this: its 11 workspace
/// projects under `projects/*` aren't declared as deps of the root
/// `package.json`, so the linker had nothing to link at the root and
/// `node_modules/@siemens/element-ng` (and friends) silently went
/// missing — breaking Angular CLI builds that resolve workspace
/// libraries from the repo root.
#[test]
fn test_parse_workspace_links_undeclared_in_root_deps() {
    let tmp = tempfile::NamedTempFile::new().unwrap();
    let content = r#"{
            "name": "workspace-root",
            "version": "1.0.0",
            "lockfileVersion": 3,
            "packages": {
                "": {
                    "name": "workspace-root",
                    "version": "1.0.0",
                    "workspaces": ["projects/element-ng", "projects/charts-ng"],
                    "dependencies": { "chalk": "^5.4.1" }
                },
                "node_modules/@siemens/element-ng": {
                    "resolved": "projects/element-ng",
                    "link": true
                },
                "node_modules/@siemens/charts-ng": {
                    "resolved": "projects/charts-ng",
                    "link": true
                },
                "node_modules/chalk": {
                    "version": "5.4.1",
                    "integrity": "sha512-chalk"
                },
                "projects/element-ng": {
                    "name": "@siemens/element-ng",
                    "version": "21.0.0"
                },
                "projects/charts-ng": {
                    "name": "@siemens/charts-ng",
                    "version": "21.0.0"
                }
            }
        }"#;
    std::fs::write(tmp.path(), content).unwrap();

    let graph = parse(tmp.path()).unwrap();
    let importer = &graph.importers["."];

    let names: Vec<&str> = importer.iter().map(|d| d.name.as_str()).collect();
    assert!(names.contains(&"chalk"));
    assert!(
        names.contains(&"@siemens/element-ng"),
        "workspace package `@siemens/element-ng` should be a direct dep of root \
             so the linker creates `node_modules/@siemens/element-ng`, even though \
             the root manifest doesn't list it; got importer deps {names:?}"
    );
    assert!(
        names.contains(&"@siemens/charts-ng"),
        "workspace package `@siemens/charts-ng` should be a direct dep of root; \
             got importer deps {names:?}"
    );

    // Each workspace dep_path round-trips through LocalSource::Link.
    let element_ng = importer
        .iter()
        .find(|d| d.name == "@siemens/element-ng")
        .unwrap();
    assert_eq!(
        graph.packages[&element_ng.dep_path].local_source,
        Some(LocalSource::Link(PathBuf::from("projects/element-ng")))
    );
}

/// npm copies `funding:` verbatim from each package's
/// `package.json`, so all three registry-permitted shapes (bare
/// string, `{url}` object, mixed array of either) appear in real
/// lockfiles. Every shape parses and is kept as npm records it.
#[test]
fn test_parse_funding_all_shapes() {
    let tmp = tempfile::NamedTempFile::new().unwrap();
    let content = r#"{
            "name": "test",
            "version": "1.0.0",
            "lockfileVersion": 3,
            "packages": {
                "": {
                    "name": "test",
                    "version": "1.0.0",
                    "dependencies": {
                        "string-funding": "1.0.0",
                        "object-funding": "1.0.0",
                        "array-funding": "1.0.0",
                        "mixed-array-funding": "1.0.0",
                        "no-funding": "1.0.0"
                    }
                },
                "node_modules/string-funding": {
                    "version": "1.0.0",
                    "integrity": "sha512-aaa",
                    "funding": "https://example.com/sponsor"
                },
                "node_modules/object-funding": {
                    "version": "1.0.0",
                    "integrity": "sha512-bbb",
                    "funding": { "type": "github", "url": "https://github.com/sponsors/foo" }
                },
                "node_modules/array-funding": {
                    "version": "1.0.0",
                    "integrity": "sha512-ccc",
                    "funding": [
                        { "type": "github", "url": "https://github.com/sponsors/csstools" },
                        { "type": "opencollective", "url": "https://opencollective.com/csstools" }
                    ]
                },
                "node_modules/mixed-array-funding": {
                    "version": "1.0.0",
                    "integrity": "sha512-ddd",
                    "funding": [
                        "https://github.com/fb55/htmlparser2?sponsor=1",
                        { "type": "github", "url": "https://github.com/sponsors/fb55" }
                    ]
                },
                "node_modules/no-funding": {
                    "version": "1.0.0",
                    "integrity": "sha512-eee"
                }
            }
        }"#;
    std::fs::write(tmp.path(), content).unwrap();

    let graph = parse(tmp.path()).unwrap();
    let funding = |name: &str| graph.packages[name].funding.declared().cloned();
    assert_eq!(
        funding("string-funding@1.0.0"),
        Some(serde_json::json!({ "url": "https://example.com/sponsor" })),
    );
    // Every other shape is kept as recorded, each sponsor of an array
    // included, so a rewrite writes back what npm wrote.
    assert_eq!(
        funding("object-funding@1.0.0"),
        Some(serde_json::json!({ "type": "github", "url": "https://github.com/sponsors/foo" })),
    );
    assert_eq!(
        funding("mixed-array-funding@1.0.0"),
        Some(serde_json::json!([
            "https://github.com/fb55/htmlparser2?sponsor=1",
            { "type": "github", "url": "https://github.com/sponsors/fb55" }
        ])),
    );
    assert_eq!(
        funding("array-funding@1.0.0").map(|f| f.as_array().map(Vec::len)),
        Some(Some(2))
    );
    assert_eq!(funding("no-funding@1.0.0"), None);
}

/// Real-world `package-lock.json` entries can carry the legacy
/// object / array-of-objects shapes for `license:` (npm copies
/// whatever's in the package's `package.json` verbatim, and older
/// packages like `tv4` still ship the deprecated forms). Regression
/// guard for https://github.com/aubepkg/aube/discussions/510.
#[test]
fn test_parse_license_all_shapes() {
    let tmp = tempfile::NamedTempFile::new().unwrap();
    let content = r#"{
            "name": "test",
            "version": "1.0.0",
            "lockfileVersion": 3,
            "packages": {
                "": {
                    "name": "test",
                    "version": "1.0.0",
                    "dependencies": {
                        "string-license": "1.0.0",
                        "object-license": "1.0.0",
                        "array-license": "1.0.0",
                        "mixed-array-license": "1.0.0",
                        "no-license": "1.0.0"
                    }
                },
                "node_modules/string-license": {
                    "version": "1.0.0",
                    "integrity": "sha512-aaa",
                    "license": "MIT"
                },
                "node_modules/object-license": {
                    "version": "1.0.0",
                    "integrity": "sha512-bbb",
                    "license": { "type": "ISC", "url": "https://example.com/ISC" }
                },
                "node_modules/array-license": {
                    "version": "1.0.0",
                    "integrity": "sha512-ccc",
                    "license": [
                        { "type": "Public Domain", "url": "http://geraintluff.github.io/tv4/LICENSE.txt" },
                        { "type": "MIT", "url": "http://jsonary.com/LICENSE.txt" }
                    ]
                },
                "node_modules/mixed-array-license": {
                    "version": "1.0.0",
                    "integrity": "sha512-ddd",
                    "license": [
                        "MIT",
                        { "type": "Apache-2.0", "url": "https://example.com/apache" }
                    ]
                },
                "node_modules/no-license": {
                    "version": "1.0.0",
                    "integrity": "sha512-eee"
                }
            }
        }"#;
    std::fs::write(tmp.path(), content).unwrap();

    let graph = parse(tmp.path()).unwrap();
    assert_eq!(
        graph.packages["string-license@1.0.0"].license.summary(),
        Some("MIT"),
    );
    assert_eq!(
        graph.packages["object-license@1.0.0"].license.summary(),
        Some("ISC"),
    );
    // A list names its first license and is kept whole, as npm copies it.
    let array = &graph.packages["array-license@1.0.0"].license;
    assert_eq!(array.summary(), Some("Public Domain"));
    assert_eq!(
        array
            .declared()
            .and_then(|list| list.as_array())
            .map(Vec::len),
        Some(2)
    );
    // Mixed array (bare string + object): first element is a
    // string, so its value is the license.
    assert_eq!(
        graph.packages["mixed-array-license@1.0.0"]
            .license
            .summary(),
        Some("MIT"),
    );
    assert!(graph.packages["no-license@1.0.0"].license.is_unset());
}

/// A multi-member `workspaces` monorepo resolved fresh from package.json
/// (no source lockfile, so the graph carries NO `LocalSource::Link`
/// member packages) must still round-trip through the npm writer with
/// every member importer, its `node_modules/<member>` link record, and
/// its child dependency entries present. The prior writer keyed member
/// identity solely off a reader-synthesized `LocalSource::Link` package,
/// so on a fresh resolve it dropped every member + child dep and
/// `npm ci` rejected the lockfile with `Missing: <member> from lock
/// file`. The writer now recovers member name/version from each member's
/// `package.json` on disk, the same way the pnpm/bun writers do.
#[test]
fn test_write_emits_workspace_members_on_fresh_resolve() {
    let proj = tempfile::tempdir().unwrap();
    // Member manifests on disk — the only place a fresh resolve carries
    // the members' name/version (no LocalSource::Link in the graph).
    for (dir, name, dep) in [
        ("packages/pkg-a", "@dedup/pkg-a", ("lodash", "^3.10.1")),
        ("packages/pkg-b", "@dedup/pkg-b", ("lodash", "^4.17.0")),
    ] {
        let d = proj.path().join(dir);
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(
            d.join("package.json"),
            format!(
                r#"{{"name":"{name}","version":"1.0.0","dependencies":{{"{}":"{}"}}}}"#,
                dep.0, dep.1
            ),
        )
        .unwrap();
    }

    let mut graph = LockfileGraph::default();
    // Two registry child versions (the dedup case): lodash 3 + 4.
    for (ver, integ) in [("3.10.1", "sha512-three"), ("4.18.1", "sha512-four")] {
        let dep_path = format!("lodash@{ver}");
        graph.packages.insert(
            dep_path.clone(),
            LockedPackage {
                name: "lodash".to_string(),
                version: ver.to_string(),
                dep_path,
                integrity: Some(integ.to_string()),
                tarball_url: Some(format!(
                    "https://registry.npmjs.org/lodash/-/lodash-{ver}.tgz"
                )),
                ..Default::default()
            },
        );
    }
    // Root importer: no deps. Member importers: their lodash dep, each
    // pointing at the matching registry version (dedup).
    graph.importers.insert(".".to_string(), Vec::new());
    graph.importers.insert(
        "packages/pkg-a".to_string(),
        vec![DirectDep {
            name: "lodash".to_string(),
            dep_path: "lodash@3.10.1".to_string(),
            dep_type: DepType::Production,
            specifier: Some("^3.10.1".to_string()),
        }],
    );
    graph.importers.insert(
        "packages/pkg-b".to_string(),
        vec![DirectDep {
            name: "lodash".to_string(),
            dep_path: "lodash@4.18.1".to_string(),
            dep_type: DepType::Production,
            specifier: Some("^4.17.0".to_string()),
        }],
    );

    let manifest = aube_manifest::PackageJson {
        name: Some("conform-workspace-dedup".to_string()),
        version: Some("1.0.0".to_string()),
        ..Default::default()
    };
    let out = proj.path().join("package-lock.json");
    write(&out, &graph, &manifest).unwrap();

    let body = std::fs::read_to_string(&out).unwrap();
    let doc: serde_json::Value = serde_json::from_str(&body).unwrap();
    let packages = &doc["packages"];

    // Member importer entries carry name/version + their own deps.
    assert_eq!(packages["packages/pkg-a"]["name"], "@dedup/pkg-a");
    assert_eq!(packages["packages/pkg-a"]["version"], "1.0.0");
    assert_eq!(
        packages["packages/pkg-a"]["dependencies"]["lodash"],
        "^3.10.1"
    );
    assert_eq!(packages["packages/pkg-b"]["name"], "@dedup/pkg-b");
    assert_eq!(
        packages["packages/pkg-b"]["dependencies"]["lodash"],
        "^4.17.0"
    );

    // Root node_modules symlink record for each member.
    assert_eq!(packages["node_modules/@dedup/pkg-a"]["link"], true);
    assert_eq!(
        packages["node_modules/@dedup/pkg-a"]["resolved"],
        "packages/pkg-a"
    );
    assert_eq!(packages["node_modules/@dedup/pkg-b"]["link"], true);
    assert_eq!(
        packages["node_modules/@dedup/pkg-b"]["resolved"],
        "packages/pkg-b"
    );

    // Both child versions are written — npm ci rejects the lockfile if
    // either is absent — the first member's at the root, as npm places it,
    // and the other's nested under its member.
    assert_eq!(packages["node_modules/lodash"]["version"], "3.10.1");
    assert_eq!(
        packages["packages/pkg-b/node_modules/lodash"]["version"],
        "4.18.1"
    );

    // Re-parsing the writer's output must recover all three importers,
    // proving the write→read round-trip is whole.
    let reparsed = parse(&out).unwrap();
    assert!(reparsed.importers.contains_key("packages/pkg-a"));
    assert!(reparsed.importers.contains_key("packages/pkg-b"));
}

/// `hasInstallScript`, `hasShrinkwrap`, `inBundle`, `deprecated`, and
/// `bundleDependencies` are npm's canonical per-package verbatim keys.
/// npm writes them on every matching entry; before this fix the reader
/// dropped them and the writer never re-emitted them, so each
/// `nub`-mediated rewrite of a real npm lockfile produced a spurious
/// diff on exactly the security-relevant packages (native addons carry
/// `hasInstallScript`). This guards the read → graph → write → re-read
/// round-trip for all five, plus npm's exact key *placement*
/// (`json-stringify-nice`'s type-then-alpha order).
#[test]
fn test_roundtrip_preserves_npm_verbatim_meta_fields() {
    let tmp = tempfile::NamedTempFile::new().unwrap();
    // `node_modules/native-addon` carries every field; `inner` is its
    // bundled child (`inBundle: true`). Field values pulled from a real
    // npm 11.x lockfile shape.
    let content = r#"{
        "name": "test",
        "version": "1.0.0",
        "lockfileVersion": 3,
        "requires": true,
        "packages": {
            "": {
                "name": "test",
                "version": "1.0.0",
                "dependencies": { "native-addon": "^1.0.0" }
            },
            "node_modules/native-addon": {
                "version": "1.0.0",
                "resolved": "https://registry.npmjs.org/native-addon/-/native-addon-1.0.0.tgz",
                "integrity": "sha512-aaa",
                "hasInstallScript": true,
                "hasShrinkwrap": true,
                "deprecated": "use native-addon@2 instead",
                "bundleDependencies": ["inner"],
                "dependencies": { "inner": "2.0.0" }
            },
            "node_modules/native-addon/node_modules/inner": {
                "version": "2.0.0",
                "integrity": "sha512-bbb",
                "inBundle": true
            }
        }
    }"#;
    std::fs::write(tmp.path(), content).unwrap();

    let graph = parse(tmp.path()).unwrap();
    let addon = &graph.packages["native-addon@1.0.0"];
    assert!(addon.has_install_script, "hasInstallScript should parse");
    assert!(addon.has_shrinkwrap, "hasShrinkwrap should parse");
    assert_eq!(
        addon.deprecated.as_deref(),
        Some("use native-addon@2 instead"),
    );
    assert_eq!(addon.bundled_dependencies, vec!["inner".to_string()]);
    let inner = &graph.packages["inner@2.0.0"];
    assert!(inner.in_bundle, "inBundle should parse");

    let manifest = aube_manifest::PackageJson {
        name: Some("test".to_string()),
        version: Some("1.0.0".to_string()),
        dependencies: [("native-addon".to_string(), "^1.0.0".to_string())]
            .into_iter()
            .collect(),
        ..Default::default()
    };
    let out = tempfile::NamedTempFile::new().unwrap();
    write(out.path(), &graph, &manifest).unwrap();
    let body = std::fs::read_to_string(out.path()).unwrap();

    // Fields re-emitted at all.
    assert!(body.contains("\"hasInstallScript\": true"), "got:\n{body}");
    assert!(body.contains("\"hasShrinkwrap\": true"), "got:\n{body}");
    assert!(body.contains("\"inBundle\": true"), "got:\n{body}");
    assert!(
        body.contains("\"deprecated\": \"use native-addon@2 instead\""),
        "got:\n{body}"
    );
    assert!(body.contains("\"bundleDependencies\""), "got:\n{body}");
    assert!(body.contains("\"inner\""), "got:\n{body}");

    // npm's `json-stringify-nice` ordering: `bundleDependencies` (an
    // array → non-object) sorts at `b` ahead of `integrity`'s scalar
    // group; `deprecated` follows `integrity`; the `hasInstallScript` /
    // `hasShrinkwrap` bools sort after `integrity` and before
    // `dependencies` (the only object key). Assert relative placement so
    // a future reorder can't silently produce churn vs npm.
    let pos = |needle: &str| {
        body.find(needle)
            .unwrap_or_else(|| panic!("missing {needle}\n{body}"))
    };
    assert!(pos("\"bundleDependencies\"") < pos("\"deprecated\""));
    assert!(pos("\"deprecated\"") < pos("\"hasInstallScript\""));
    assert!(pos("\"hasInstallScript\"") < pos("\"hasShrinkwrap\""));
    // Object key `dependencies` comes after all the scalars.
    assert!(pos("\"hasShrinkwrap\"") < body.rfind("\"dependencies\"").unwrap());

    // Re-parse: every field survives a full cycle.
    let reparsed = parse(out.path()).unwrap();
    let addon2 = &reparsed.packages["native-addon@1.0.0"];
    assert!(addon2.has_install_script);
    assert!(addon2.has_shrinkwrap);
    assert_eq!(
        addon2.deprecated.as_deref(),
        Some("use native-addon@2 instead")
    );
    assert_eq!(addon2.bundled_dependencies, vec!["inner".to_string()]);
    assert!(reparsed.packages["inner@2.0.0"].in_bundle);
}

/// npm writes each package a dependency's tarball bundles as an entry of
/// its own, at the path the tarball ships it below wherever the bundler
/// sits, flagged `inBundle` and holding what npm reads from that package's
/// own `package.json`; the bundler lists the bundled dependencies as it
/// declares them. Expected entries from npm 11's lockfile for
/// `request@2.12.0`, which bundles `form-data` and `mime`.
#[test]
fn npm_writes_a_bundle_below_its_bundler_as_the_tarball_ships_it() {
    let manifest = |json: &str| aube_manifest::PackageJson::from_slice(json.as_bytes()).unwrap();
    let dirs: BTreeMap<String, aube_manifest::PackageJson> = [
        (
            "form-data",
            r#"{"name":"form-data","version":"0.0.3","description":"multipart","_id":"form-data@0.0.3",
                "dependencies":{"async":"~0.1.9","combined-stream":"0.0.3","mime":"~1.2.2"},
                "devDependencies":{"far":"0.0.1"},"engines":{"node":"*"}}"#,
        ),
        (
            "form-data/node_modules/async",
            r#"{"name":"async","version":"0.1.9","engines":{"node":"*"}}"#,
        ),
        (
            "form-data/node_modules/combined-stream",
            r#"{"name":"combined-stream","version":"0.0.3","dependencies":{"delayed-stream":"0.0.5"},"engines":{"node":"*"}}"#,
        ),
        (
            "form-data/node_modules/combined-stream/node_modules/delayed-stream",
            r#"{"name":"delayed-stream","version":"0.0.5","engines":{"node":">=0.4.0"}}"#,
        ),
        (
            "mime",
            r#"{"name":"mime","version":"1.2.7","engines":{"node":"*"}}"#,
        ),
    ]
    .into_iter()
    .map(|(path, json)| (path.to_string(), manifest(json)))
    .collect();

    let mut request = LockedPackage {
        name: "request".to_string(),
        version: "2.12.0".to_string(),
        integrity: Some("sha512-request".to_string()),
        dep_path: "request@2.12.0".to_string(),
        bundled_dependencies: vec!["form-data".to_string(), "mime".to_string()],
        declared_dependencies: [
            ("form-data".to_string(), "~0.0.3".to_string()),
            ("mime".to_string(), "~1.2.7".to_string()),
        ]
        .into_iter()
        .collect(),
        ..Default::default()
    };
    request.bundled_packages = read_bundle(&request, &dirs);
    let mut graph = LockfileGraph::default();
    graph.packages.insert("request@2.12.0".to_string(), request);
    graph.packages.insert(
        "version@0.1.2".to_string(),
        LockedPackage {
            name: "version".to_string(),
            version: "0.1.2".to_string(),
            integrity: Some("sha512-version".to_string()),
            dep_path: "version@0.1.2".to_string(),
            dependencies: [("request".to_string(), "2.12.0".to_string())]
                .into_iter()
                .collect(),
            declared_dependencies: [("request".to_string(), "2.12.0".to_string())]
                .into_iter()
                .collect(),
            ..Default::default()
        },
    );
    graph.importers.insert(
        ".".to_string(),
        vec![DirectDep {
            name: "version".to_string(),
            dep_path: "version@0.1.2".to_string(),
            dep_type: DepType::Production,
            specifier: Some("0.1.2".to_string()),
        }],
    );
    let root = aube_manifest::PackageJson {
        name: Some("app".to_string()),
        version: Some("1.0.0".to_string()),
        dependencies: [("version".to_string(), "0.1.2".to_string())]
            .into_iter()
            .collect(),
        ..Default::default()
    };
    let out = tempfile::NamedTempFile::new().unwrap();
    write(out.path(), &graph, &root).unwrap();
    let body = std::fs::read_to_string(out.path()).unwrap();
    let json: serde_json::Value = serde_json::from_str(&body).unwrap();

    let request = &json["packages"]["node_modules/request"];
    assert_eq!(
        request["bundleDependencies"],
        serde_json::json!(["form-data", "mime"]),
        "{request}"
    );
    assert_eq!(
        request["dependencies"],
        serde_json::json!({ "form-data": "~0.0.3", "mime": "~1.2.7" }),
        "the bundler lists its bundled dependencies: {request}"
    );
    let bundle: serde_json::Map<String, serde_json::Value> = json["packages"]
        .as_object()
        .unwrap()
        .iter()
        .filter(|(path, _)| path.starts_with("node_modules/request/"))
        .map(|(path, entry)| (path.clone(), entry.clone()))
        .collect();
    let expected = serde_json::json!({
        "node_modules/request/node_modules/form-data": {
            "version": "0.0.3",
            "inBundle": true,
            "dependencies": { "async": "~0.1.9", "combined-stream": "0.0.3", "mime": "~1.2.2" },
            "engines": { "node": "*" }
        },
        "node_modules/request/node_modules/form-data/node_modules/async": {
            "version": "0.1.9",
            "inBundle": true,
            "engines": { "node": "*" }
        },
        "node_modules/request/node_modules/form-data/node_modules/combined-stream": {
            "version": "0.0.3",
            "inBundle": true,
            "dependencies": { "delayed-stream": "0.0.5" },
            "engines": { "node": "*" }
        },
        "node_modules/request/node_modules/form-data/node_modules/combined-stream/node_modules/delayed-stream": {
            "version": "0.0.5",
            "inBundle": true,
            "engines": { "node": ">=0.4.0" }
        },
        "node_modules/request/node_modules/mime": {
            "version": "1.2.7",
            "inBundle": true,
            "engines": { "node": "*" }
        }
    });
    assert_eq!(
        serde_json::Value::Object(bundle),
        expected,
        "bundle entries in:\n{body}"
    );
    assert!(
        body.contains(
            "\"node_modules/request/node_modules/mime\": {\n      \"version\": \"1.2.7\",\n      \"inBundle\": true,\n      \"engines\": {"
        ),
        "npm's key order for a bundled entry:\n{body}"
    );
    assert!(
        !json["packages"]
            .as_object()
            .unwrap()
            .contains_key("node_modules/mime"),
        "a bundled package is not placed in the tree as well:\n{body}"
    );
}

/// When the tree holds a package as itself and a dependency's tarball also
/// ships it, the package is the tree's copy, with its own `resolved` and
/// `integrity`, whichever path sorts first (`big/node_modules/ms` sorts
/// ahead of `ms`).
#[test]
fn the_trees_own_copy_is_the_package_not_the_one_a_tarball_ships() {
    let tmp = tempfile::NamedTempFile::new().unwrap();
    let content = r#"{
        "name": "app",
        "version": "1.0.0",
        "lockfileVersion": 3,
        "requires": true,
        "packages": {
            "": { "name": "app", "version": "1.0.0", "dependencies": { "big": "1.0.0", "ms": "2.1.3" } },
            "node_modules/big": {
                "version": "1.0.0",
                "resolved": "https://registry.npmjs.org/big/-/big-1.0.0.tgz",
                "integrity": "sha512-big",
                "bundleDependencies": ["ms"],
                "dependencies": { "ms": "2.1.3" }
            },
            "node_modules/big/node_modules/ms": { "version": "2.1.3", "inBundle": true },
            "node_modules/ms": {
                "version": "2.1.3",
                "resolved": "https://registry.npmjs.org/ms/-/ms-2.1.3.tgz",
                "integrity": "sha512-ms"
            }
        }
    }"#;
    std::fs::write(tmp.path(), content).unwrap();
    let graph = parse(tmp.path()).unwrap();
    let ms = &graph.packages["ms@2.1.3"];
    assert_eq!(ms.integrity.as_deref(), Some("sha512-ms"), "{ms:?}");
    assert!(!ms.in_bundle, "{ms:?}");
}

/// A re-resolve that adds a package some dependency's tarball also ships
/// places that package in the tree as itself; npm flags only the shipped
/// copy `inBundle`.
#[test]
fn a_package_added_beside_a_shipped_copy_is_not_in_the_bundle() {
    let tmp = tempfile::NamedTempFile::new().unwrap();
    let content = r#"{
        "name": "app",
        "version": "1.0.0",
        "lockfileVersion": 3,
        "requires": true,
        "packages": {
            "": { "name": "app", "version": "1.0.0", "dependencies": { "big": "1.0.0" } },
            "node_modules/big": {
                "version": "1.0.0",
                "resolved": "https://registry.npmjs.org/big/-/big-1.0.0.tgz",
                "integrity": "sha512-big",
                "bundleDependencies": ["ms"],
                "dependencies": { "ms": "2.1.3" }
            },
            "node_modules/big/node_modules/ms": { "version": "2.1.3", "inBundle": true }
        }
    }"#;
    std::fs::write(tmp.path(), content).unwrap();
    let prior = parse(tmp.path()).unwrap();

    let mut graph = prior.clone();
    graph.packages.insert(
        "ms@2.1.3".to_string(),
        LockedPackage {
            name: "ms".to_string(),
            version: "2.1.3".to_string(),
            integrity: Some("sha512-ms".to_string()),
            dep_path: "ms@2.1.3".to_string(),
            ..Default::default()
        },
    );
    graph.importers.get_mut(".").unwrap().push(DirectDep {
        name: "ms".to_string(),
        dep_path: "ms@2.1.3".to_string(),
        dep_type: DepType::Production,
        specifier: Some("2.1.3".to_string()),
    });
    graph.overlay_metadata_from(&prior);
    assert!(!graph.packages["ms@2.1.3"].in_bundle);

    let manifest = aube_manifest::PackageJson {
        name: Some("app".to_string()),
        version: Some("1.0.0".to_string()),
        dependencies: [
            ("big".to_string(), "1.0.0".to_string()),
            ("ms".to_string(), "2.1.3".to_string()),
        ]
        .into_iter()
        .collect(),
        ..Default::default()
    };
    let out = tempfile::NamedTempFile::new().unwrap();
    write(out.path(), &graph, &manifest).unwrap();
    let body = std::fs::read_to_string(out.path()).unwrap();
    let packages = &serde_json::from_str::<serde_json::Value>(&body).unwrap()["packages"];
    assert!(
        packages["node_modules/ms"].get("inBundle").is_none(),
        "{body}"
    );
    assert_eq!(
        packages["node_modules/big/node_modules/ms"],
        serde_json::json!({ "version": "2.1.3", "inBundle": true }),
        "{body}"
    );
}

// ---------------------------------------------------------------------
// Legacy (pre-npm-7) lockfile reader: `package-lock.json`
// `lockfileVersion 1` (npm 5/6) and pre-2017 `npm-shrinkwrap.json` (no
// `lockfileVersion`). Both use a nested `dependencies` tree the reader
// lifts into the v2/v3 flat representation before the shared pipeline
// runs. Differential oracle: the v1 and v2 fixtures below are the SAME
// dependency set (authentic npm 6 vs npm 8 output for `is-odd@^3.0.0`),
// so the lifted v1 graph must equal the v2 graph modulo fields v1
// doesn't carry.
// ---------------------------------------------------------------------

/// Build a root manifest with the given production deps (legacy
/// lockfiles carry no `""` root entry, so direct deps come from here).
fn manifest_with_deps(deps: &[(&str, &str)]) -> aube_manifest::PackageJson {
    aube_manifest::PackageJson {
        dependencies: deps
            .iter()
            .map(|(n, r)| ((*n).to_string(), (*r).to_string()))
            .collect(),
        ..Default::default()
    }
}

fn write_lockfile(content: &str) -> tempfile::NamedTempFile {
    let tmp = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(tmp.path(), content).unwrap();
    tmp
}

/// Authentic npm 6 (`node:14`) v1 `package-lock.json` for `is-odd@^3.0.0`
/// (pulls transitive `is-number`). Carries sha512 integrity.
const V1_PACKAGE_LOCK: &str = r#"{
  "name": "legacy-test",
  "version": "1.0.0",
  "lockfileVersion": 1,
  "requires": true,
  "dependencies": {
    "is-number": {
      "version": "6.0.0",
      "resolved": "https://registry.npmjs.org/is-number/-/is-number-6.0.0.tgz",
      "integrity": "sha512-Wu1VHeILBK8KAWJUAiSZQX94GmOE45Rg6/538fKwiloUu21KncEkYGPqob2oSZ5mUT73vLGrHQjKw3KMPwfDzg=="
    },
    "is-odd": {
      "version": "3.0.1",
      "resolved": "https://registry.npmjs.org/is-odd/-/is-odd-3.0.1.tgz",
      "integrity": "sha512-CQpnWPrDwmP1+SMHXZhtLtJv90yiyVfluGsX5iNCVkrhQtU3TQHsUWPG9wkdk9Lgd5yNpAg9jQEo90CBaXgWMA==",
      "requires": {
        "is-number": "^6.0.0"
      }
    }
  }
}"#;

/// Authentic npm 3 (`node:6`) pre-2017 `npm-shrinkwrap.json` for the
/// same dep set: NO `lockfileVersion`, NO `integrity`, uses `from`.
const OLD_SHRINKWRAP: &str = r#"{
  "name": "legacy-test",
  "version": "1.0.0",
  "dependencies": {
    "is-number": {
      "version": "6.0.0",
      "from": "is-number@>=6.0.0 <7.0.0",
      "resolved": "https://registry.npmjs.org/is-number/-/is-number-6.0.0.tgz"
    },
    "is-odd": {
      "version": "3.0.1",
      "from": "is-odd@>=3.0.0 <4.0.0",
      "resolved": "https://registry.npmjs.org/is-odd/-/is-odd-3.0.1.tgz"
    }
  }
}"#;

/// v1 `package-lock.json` lifts into the same graph the v2/v3 reader
/// builds: package set, versions, integrity, tarball URL, the
/// `is-odd → is-number` edge, and the manifest-driven root importer.
#[test]
fn legacy_v1_package_lock_lifts_to_graph() {
    let tmp = write_lockfile(V1_PACKAGE_LOCK);
    let manifest = manifest_with_deps(&[("is-odd", "^3.0.0")]);
    let graph = read::parse(tmp.path(), &manifest).unwrap();

    assert_eq!(graph.packages.len(), 2);
    let is_odd = &graph.packages["is-odd@3.0.1"];
    assert_eq!(is_odd.version, "3.0.1");
    assert_eq!(
        is_odd.integrity.as_deref(),
        Some(
            "sha512-CQpnWPrDwmP1+SMHXZhtLtJv90yiyVfluGsX5iNCVkrhQtU3TQHsUWPG9wkdk9Lgd5yNpAg9jQEo90CBaXgWMA=="
        )
    );
    assert_eq!(
        is_odd.tarball_url.as_deref(),
        Some("https://registry.npmjs.org/is-odd/-/is-odd-3.0.1.tgz")
    );
    // `requires` resolves through the nested-tree walk to the hoisted
    // is-number; the edge value is the dep_path tail (just the version).
    assert_eq!(
        is_odd.dependencies.get("is-number").map(String::as_str),
        Some("6.0.0")
    );

    let is_number = &graph.packages["is-number@6.0.0"];
    assert_eq!(
        is_number.integrity.as_deref(),
        Some(
            "sha512-Wu1VHeILBK8KAWJUAiSZQX94GmOE45Rg6/538fKwiloUu21KncEkYGPqob2oSZ5mUT73vLGrHQjKw3KMPwfDzg=="
        )
    );

    // Direct deps come from the manifest, NOT the lockfile (v1 has no
    // root entry): is-odd is direct, is-number is hoisted-transitive.
    let root = graph.importers.get(".").unwrap();
    assert_eq!(root.len(), 1);
    assert_eq!(root[0].name, "is-odd");
    assert_eq!(root[0].dep_type, DepType::Production);
    assert_eq!(root[0].specifier.as_deref(), Some("^3.0.0"));
}

/// v1 records bundled deps only as a per-entry `bundled: true` flag —
/// there is no parent-level `bundleDependencies` array the way v3 has.
/// The install/fetch path keys off the parent's `bundled_dependencies`
/// to avoid re-fetching the bundled closure (it ships inside the
/// parent's tarball), so the lifter must reconstruct that array from the
/// `bundled` children. Without it a v1 restore promotes the bundled
/// subtree to standalone fetch nodes and breaks `--offline`.
#[test]
fn legacy_v1_reconstructs_parent_bundle_dependencies_from_bundled_children() {
    // npm 6 hoists a package's whole bundled closure flat under the
    // parent's nested `dependencies`, every member flagged `bundled`.
    const V1_BUNDLED: &str = r#"{
      "name": "legacy-bundled",
      "version": "1.0.0",
      "lockfileVersion": 1,
      "requires": true,
      "dependencies": {
        "host": {
          "version": "1.0.0",
          "resolved": "https://registry.npmjs.org/host/-/host-1.0.0.tgz",
          "integrity": "sha512-host",
          "requires": { "gyp": "^1.0.0", "plain": "^1.0.0" },
          "dependencies": {
            "gyp": { "version": "1.0.0", "bundled": true, "requires": { "gyp-dep": "^1.0.0" } },
            "gyp-dep": { "version": "1.0.0", "bundled": true }
          }
        },
        "plain": {
          "version": "1.0.0",
          "resolved": "https://registry.npmjs.org/plain/-/plain-1.0.0.tgz",
          "integrity": "sha512-plain"
        }
      }
    }"#;
    let tmp = write_lockfile(V1_BUNDLED);
    let manifest = manifest_with_deps(&[("host", "^1.0.0")]);
    let graph = read::parse(tmp.path(), &manifest).unwrap();

    let host = &graph.packages["host@1.0.0"];
    // The bundled children are reconstructed onto the parent…
    assert!(host.bundled_dependencies.contains(&"gyp".to_string()));
    assert!(host.bundled_dependencies.contains(&"gyp-dep".to_string()));
    // …while the non-bundled `plain` dep is NOT folded in.
    assert!(!host.bundled_dependencies.contains(&"plain".to_string()));
    // The nested bundled children still carry their own `in_bundle` flag.
    assert!(graph.packages["gyp@1.0.0"].in_bundle);
    assert!(graph.packages["gyp-dep@1.0.0"].in_bundle);
}

/// The differential oracle: the lifted v1 graph equals the v2 graph for
/// the same dependency set, comparing every field v1 carries.
#[test]
fn legacy_v1_matches_v2_reader_differentially() {
    // The v2 fixture for the same `is-odd@^3.0.0` dep set (authentic
    // npm 8 output). Root entry present, flat `packages` map.
    const V2_PACKAGE_LOCK: &str = r#"{
      "name": "legacy-test",
      "version": "1.0.0",
      "lockfileVersion": 2,
      "requires": true,
      "packages": {
        "": {
          "name": "legacy-test",
          "version": "1.0.0",
          "dependencies": { "is-odd": "^3.0.0" }
        },
        "node_modules/is-number": {
          "version": "6.0.0",
          "resolved": "https://registry.npmjs.org/is-number/-/is-number-6.0.0.tgz",
          "integrity": "sha512-Wu1VHeILBK8KAWJUAiSZQX94GmOE45Rg6/538fKwiloUu21KncEkYGPqob2oSZ5mUT73vLGrHQjKw3KMPwfDzg==",
          "engines": { "node": ">=0.10.0" }
        },
        "node_modules/is-odd": {
          "version": "3.0.1",
          "resolved": "https://registry.npmjs.org/is-odd/-/is-odd-3.0.1.tgz",
          "integrity": "sha512-CQpnWPrDwmP1+SMHXZhtLtJv90yiyVfluGsX5iNCVkrhQtU3TQHsUWPG9wkdk9Lgd5yNpAg9jQEo90CBaXgWMA==",
          "dependencies": { "is-number": "^6.0.0" },
          "engines": { "node": ">=4" }
        }
      }
    }"#;

    let v1 = read::parse(
        write_lockfile(V1_PACKAGE_LOCK).path(),
        &manifest_with_deps(&[("is-odd", "^3.0.0")]),
    )
    .unwrap();
    // v2 has a root entry, so the manifest is ignored — default is fine.
    let v2 = parse(write_lockfile(V2_PACKAGE_LOCK).path()).unwrap();

    // Same package set, versions, integrity, tarball URL, dep edges.
    assert_eq!(
        v1.packages.keys().collect::<Vec<_>>(),
        v2.packages.keys().collect::<Vec<_>>()
    );
    for (dep_path, v1_pkg) in &v1.packages {
        let v2_pkg = &v2.packages[dep_path];
        assert_eq!(v1_pkg.version, v2_pkg.version, "version {dep_path}");
        assert_eq!(v1_pkg.integrity, v2_pkg.integrity, "integrity {dep_path}");
        assert_eq!(
            v1_pkg.tarball_url, v2_pkg.tarball_url,
            "tarball_url {dep_path}"
        );
        assert_eq!(
            v1_pkg.dependencies, v2_pkg.dependencies,
            "dep edges {dep_path}"
        );
    }
    // Same root importer (name, dep_path, type, specifier). DirectDep
    // has no PartialEq, so compare the load-bearing fields explicitly.
    let project = |d: &DirectDep| {
        (
            d.name.clone(),
            d.dep_path.clone(),
            d.dep_type,
            d.specifier.clone(),
        )
    };
    let v1_root: Vec<_> = v1.importers["."].iter().map(project).collect();
    let v2_root: Vec<_> = v2.importers["."].iter().map(project).collect();
    assert_eq!(v1_root, v2_root);
}

/// pre-2017 `npm-shrinkwrap.json`: no `lockfileVersion` (→ legacy path
/// via the `unwrap_or(1)` default), no `integrity`. The reader must
/// produce a graph with `integrity: None` and the `resolved` URL
/// preserved — the install path recovers sha512 from the fetch (proven
/// by the e2e test in the PR). Before this change it hard-failed at
/// serde with `missing field lockfileVersion`.
#[test]
fn legacy_old_shrinkwrap_no_version_no_integrity() {
    let tmp = write_lockfile(OLD_SHRINKWRAP);
    let manifest = manifest_with_deps(&[("is-odd", "^3.0.0")]);
    let graph = read::parse(tmp.path(), &manifest).unwrap();

    assert_eq!(graph.packages.len(), 2);
    let is_odd = &graph.packages["is-odd@3.0.1"];
    assert_eq!(is_odd.integrity, None);
    assert_eq!(
        is_odd.tarball_url.as_deref(),
        Some("https://registry.npmjs.org/is-odd/-/is-odd-3.0.1.tgz")
    );
    assert_eq!(graph.packages["is-number@6.0.0"].integrity, None);

    let root = graph.importers.get(".").unwrap();
    assert_eq!(root.len(), 1);
    assert_eq!(root[0].name, "is-odd");
    assert_eq!(root[0].specifier.as_deref(), Some("^3.0.0"));
}

/// Nested/deduped hoisting: npm hoists the shared version to the top and
/// nests only the conflicting one. The tree walk must synthesize the
/// nested install path so `resolve_nested` routes each parent to the
/// right version — `a → shared@1` (hoisted), `b → shared@2` (nested
/// under b).
#[test]
fn legacy_v1_nested_dedupe_hoisting() {
    const NESTED: &str = r#"{
      "name": "nest-test",
      "version": "1.0.0",
      "lockfileVersion": 1,
      "requires": true,
      "dependencies": {
        "a": {
          "version": "1.0.0",
          "resolved": "https://registry.npmjs.org/a/-/a-1.0.0.tgz",
          "integrity": "sha512-aaa",
          "requires": { "shared": "^1.0.0" }
        },
        "shared": {
          "version": "1.0.0",
          "resolved": "https://registry.npmjs.org/shared/-/shared-1.0.0.tgz",
          "integrity": "sha512-s1"
        },
        "b": {
          "version": "1.0.0",
          "resolved": "https://registry.npmjs.org/b/-/b-1.0.0.tgz",
          "integrity": "sha512-bbb",
          "requires": { "shared": "^2.0.0" },
          "dependencies": {
            "shared": {
              "version": "2.0.0",
              "resolved": "https://registry.npmjs.org/shared/-/shared-2.0.0.tgz",
              "integrity": "sha512-s2"
            }
          }
        }
      }
    }"#;
    let tmp = write_lockfile(NESTED);
    let manifest = manifest_with_deps(&[("a", "^1.0.0"), ("b", "^1.0.0")]);
    let graph = read::parse(tmp.path(), &manifest).unwrap();

    // Both versions of the conflicting dep are present.
    assert!(graph.packages.contains_key("shared@1.0.0"));
    assert!(graph.packages.contains_key("shared@2.0.0"));
    // a resolves to the hoisted shared@1; b to its nested shared@2.
    assert_eq!(
        graph.packages["a@1.0.0"]
            .dependencies
            .get("shared")
            .map(String::as_str),
        Some("1.0.0")
    );
    assert_eq!(
        graph.packages["b@1.0.0"]
            .dependencies
            .get("shared")
            .map(String::as_str),
        Some("2.0.0")
    );

    let mut root: Vec<&str> = graph.importers["."]
        .iter()
        .map(|d| d.name.as_str())
        .collect();
    root.sort_unstable();
    assert_eq!(root, vec!["a", "b"]);
}

/// Scoped package install path (`node_modules/@scope/pkg`) plus
/// manifest-driven dev/optional classification — v1 carries no per-entry
/// section split, so dep_type comes entirely from the manifest sections.
#[test]
fn legacy_v1_scoped_and_dev_optional() {
    const SCOPED: &str = r#"{
      "name": "s",
      "version": "1.0.0",
      "lockfileVersion": 1,
      "requires": true,
      "dependencies": {
        "@scope/pkg": {
          "version": "1.0.0",
          "resolved": "https://registry.npmjs.org/@scope/pkg/-/pkg-1.0.0.tgz",
          "integrity": "sha512-sc"
        },
        "devdep": {
          "version": "2.0.0",
          "resolved": "https://registry.npmjs.org/devdep/-/devdep-2.0.0.tgz",
          "integrity": "sha512-dd",
          "dev": true
        },
        "optdep": {
          "version": "3.0.0",
          "resolved": "https://registry.npmjs.org/optdep/-/optdep-3.0.0.tgz",
          "integrity": "sha512-od",
          "optional": true
        }
      }
    }"#;
    let tmp = write_lockfile(SCOPED);
    let manifest = aube_manifest::PackageJson {
        dependencies: [("@scope/pkg".to_string(), "^1.0.0".to_string())]
            .into_iter()
            .collect(),
        dev_dependencies: [("devdep".to_string(), "^2.0.0".to_string())]
            .into_iter()
            .collect(),
        optional_dependencies: [("optdep".to_string(), "^3.0.0".to_string())]
            .into_iter()
            .collect(),
        ..Default::default()
    };
    let graph = read::parse(tmp.path(), &manifest).unwrap();

    // Scoped name is recovered from the `node_modules/@scope/pkg` path.
    assert_eq!(graph.packages["@scope/pkg@1.0.0"].name, "@scope/pkg");

    let root = graph.importers.get(".").unwrap();
    let by_name = |n: &str| root.iter().find(|d| d.name == n).unwrap();
    assert_eq!(by_name("@scope/pkg").dep_type, DepType::Production);
    assert_eq!(by_name("devdep").dep_type, DepType::Dev);
    assert_eq!(by_name("optdep").dep_type, DepType::Optional);
}

/// Pre-npm-5 shrinkwraps (npm 3/4) omit `requires` and express the
/// dependency edge ONLY through nesting: a child under a parent's
/// `dependencies` IS a dep of that parent. The lift must recover that
/// edge from the nesting so the transitive resolves and installs —
/// otherwise a no-`requires` nested shrinkwrap would parse but drop the
/// child. (The hoisted-to-root variant, where the transitive is a flat
/// top-level sibling with no edge anywhere in the file, is the one
/// documented limitation — that edge is unrecoverable from the lockfile.)
#[test]
fn legacy_nested_no_requires_recovers_edge_from_nesting() {
    const NESTED_NO_REQUIRES: &str = r#"{
      "name": "nest-noreq",
      "version": "1.0.0",
      "dependencies": {
        "parent": {
          "version": "1.0.0",
          "resolved": "https://registry.npmjs.org/parent/-/parent-1.0.0.tgz",
          "dependencies": {
            "child": {
              "version": "2.0.0",
              "resolved": "https://registry.npmjs.org/child/-/child-2.0.0.tgz"
            }
          }
        }
      }
    }"#;
    let tmp = write_lockfile(NESTED_NO_REQUIRES);
    let manifest = manifest_with_deps(&[("parent", "^1.0.0")]);
    let graph = read::parse(tmp.path(), &manifest).unwrap();

    assert!(graph.packages.contains_key("parent@1.0.0"));
    assert!(graph.packages.contains_key("child@2.0.0"));
    // The edge is recovered from nesting (no `requires` present) and
    // resolves to the nested child@2.0.0.
    assert_eq!(
        graph.packages["parent@1.0.0"]
            .dependencies
            .get("child")
            .map(String::as_str),
        Some("2.0.0")
    );
}

/// The pre-npm-5 flat-shrinkwrap limitation, surfaced: when a transitive is
/// hoisted to the top level with its incoming edge recorded NOWHERE (no
/// `requires`, no nesting — the shape npm 3/4 produced), it is unreachable
/// and would silently drop. The lift must flag it
/// (drives WARN_AUBE_LOCKFILE_LEGACY_INCOMPLETE_GRAPH). The counter-case —
/// the same graph carrying `requires` — must flag nothing.
#[test]
fn legacy_flat_hoisted_transitive_flagged_as_unreferenced() {
    let manifest = manifest_with_deps(&[("is-odd", "^3.0.0")]);

    let flat: super::raw::RawNpmLegacyLockfile = serde_json::from_str(
        r#"{ "dependencies": {
            "is-odd": { "version": "3.0.1", "resolved": "https://registry.npmjs.org/is-odd/-/is-odd-3.0.1.tgz" },
            "is-number": { "version": "6.0.0", "resolved": "https://registry.npmjs.org/is-number/-/is-number-6.0.0.tgz" }
        } }"#,
    )
    .unwrap();
    let lifted = read::lift_legacy_to_packages(&flat, &manifest);
    assert_eq!(
        read::legacy_unreferenced_top_level(&flat, &lifted.packages, &manifest),
        vec!["is-number".to_string()],
        "the edgeless hoisted transitive must be flagged"
    );

    let with_requires: super::raw::RawNpmLegacyLockfile = serde_json::from_str(
        r#"{ "dependencies": {
            "is-odd": { "version": "3.0.1", "requires": { "is-number": "^6.0.0" } },
            "is-number": { "version": "6.0.0" }
        } }"#,
    )
    .unwrap();
    let lifted = read::lift_legacy_to_packages(&with_requires, &manifest);
    assert!(
        read::legacy_unreferenced_top_level(&with_requires, &lifted.packages, &manifest).is_empty(),
        "a recorded `requires` edge means nothing is orphaned"
    );
}

/// npm copies the root project's own `license`, `bin` and `engines` into the
/// `""` importer entry, normalizing an object `license` to its `type` and a
/// string `bin` to `{ <name-without-scope>: <path> }`. Expectations captured
/// from npm 11.17 on the same manifest.
#[test]
fn test_write_npm_root_entry_mirrors_manifest_metadata() {
    let manifest: aube_manifest::PackageJson = serde_json::from_str(
        r#"{
            "name": "@scope/fx",
            "version": "1.2.3",
            "license": { "type": "MIT" },
            "bin": "cli.js",
            "engines": { "node": ">=22.15.0" }
        }"#,
    )
    .unwrap();

    let tmp = tempfile::NamedTempFile::new().unwrap();
    write(tmp.path(), &LockfileGraph::default(), &manifest).unwrap();
    let written = std::fs::read_to_string(tmp.path()).unwrap();

    let root: serde_json::Value = serde_json::from_str(&written).unwrap();
    let root = &root["packages"][""];
    assert_eq!(
        root["license"], "MIT",
        "object license collapses to its type"
    );
    assert_eq!(
        root["bin"],
        serde_json::json!({ "fx": "cli.js" }),
        "string bin expands under the scope-stripped package name"
    );
    assert_eq!(root["engines"], serde_json::json!({ "node": ">=22.15.0" }));

    // npm orders package-entry keys non-objects-then-objects, so `license`
    // lands before `bin` and `engines`. Byte-parity with npm depends on it.
    let key_at = |key: &str| written.find(key).unwrap_or_else(|| panic!("missing {key}"));
    assert!(
        key_at("\"license\"") < key_at("\"bin\"") && key_at("\"bin\"") < key_at("\"engines\""),
        "root entry key order drifted from npm's:\n{written}"
    );
}

/// npm mirrors the root manifest's `workspaces` into `packages[""]` too, and
/// copies it VERBATIM — so the key's BUCKET follows the value's runtime type,
/// which is the only field in the entry that moves. `json-stringify-nice`
/// sorts non-objects first, and a JSON array counts as a non-object, so the
/// ordinary array form lands last among the scalars while bun's object form
/// lands last among the objects. Both measured, npm 11.19.0, on these exact
/// manifests:
///
///     array  → name, version, license, workspaces, dependencies
///     object → name, version, license, dependencies, engines, workspaces
///
/// Omitting the field entirely was the only divergence left between nub's
/// root entry and npm's, so a workspace project churned its lockfile on every
/// alternating install.
#[test]
fn test_write_npm_root_entry_mirrors_workspaces_in_npms_key_order() {
    let write_root = |manifest_json: &str| {
        let manifest: aube_manifest::PackageJson = serde_json::from_str(manifest_json).unwrap();
        let tmp = tempfile::NamedTempFile::new().unwrap();
        write(tmp.path(), &LockfileGraph::default(), &manifest).unwrap();
        std::fs::read_to_string(tmp.path()).unwrap()
    };

    let array = write_root(
        r#"{
            "name": "root", "version": "1.0.0", "license": "MIT",
            "workspaces": ["packages/*"],
            "dependencies": { "is-number": "7.0.0" }
        }"#,
    );
    let doc: serde_json::Value = serde_json::from_str(&array).unwrap();
    assert_eq!(
        doc["packages"][""]["workspaces"],
        serde_json::json!(["packages/*"]),
        "the array form is copied through unchanged, got {array}"
    );
    let at = |hay: &str, key: &str| hay.find(key).unwrap_or_else(|| panic!("missing {key}"));
    assert!(
        at(&array, "\"license\"") < at(&array, "\"workspaces\"")
            && at(&array, "\"workspaces\"") < at(&array, "\"dependencies\""),
        "an array `workspaces` sorts with the scalars, before every object key:\n{array}"
    );

    // Bun's object form: same field, other bucket. npm accepts this manifest
    // and writes the object back as authored — including NOT inventing a
    // `nohoist` key, which is why the manifest type skips an empty one.
    let object = write_root(
        r#"{
            "name": "root", "version": "1.0.0", "license": "MIT",
            "workspaces": { "packages": ["packages/*"] },
            "dependencies": { "is-number": "7.0.0" },
            "engines": { "node": ">=18" }
        }"#,
    );
    assert!(
        !object.contains("nohoist"),
        "an object form authored without `nohoist` must not grow one:\n{object}"
    );
    assert!(
        at(&object, "\"engines\"") < at(&object, "\"workspaces\""),
        "an object `workspaces` sorts with the objects, last:\n{object}"
    );

    // The other half of verbatim: npm distinguishes a field that was never
    // authored from one authored EMPTY, and keeps the empty one. Measured,
    // npm 11.19.0 — `{"packages":[…],"nohoist":[]}` round-trips with the
    // empty list intact, as do `catalog: {}` and `catalogs: {}`. Skipping
    // them on emptiness reproduces the absent case and silently drops this
    // one, which churns the key out of the lockfile on every alternating
    // install; hence the presence-aware `Option`s on the manifest type.
    let explicit_empties = write_root(
        r#"{
            "name": "root", "version": "1.0.0",
            "workspaces": {
                "packages": ["packages/*"],
                "nohoist": [], "catalog": {}, "catalogs": {}
            }
        }"#,
    );
    let doc: serde_json::Value = serde_json::from_str(&explicit_empties).unwrap();
    assert_eq!(
        doc["packages"][""]["workspaces"],
        serde_json::json!({
            "packages": ["packages/*"],
            "nohoist": [], "catalog": {}, "catalogs": {}
        }),
        "an authored-empty field is kept, not collapsed into absence, got {explicit_empties}"
    );
}

/// npm strips the leading `./` off every bin path — and strips it repeatedly,
/// so `././d.js` lands as `d.js`. Leaving the prefix on churns the lockfile
/// against npm's own output on every alternating install. Expectations
/// captured from npm 11.17 on this exact `bin` map.
#[test]
fn test_write_npm_root_bin_paths_shed_leading_dot_slash() {
    let manifest: aube_manifest::PackageJson = serde_json::from_str(
        r#"{
            "name": "binforms",
            "version": "1.0.0",
            "bin": { "a": "./a.js", "b": "b.js", "c": "./nested/c.js", "d": "././d.js" }
        }"#,
    )
    .unwrap();

    let tmp = tempfile::NamedTempFile::new().unwrap();
    write(tmp.path(), &LockfileGraph::default(), &manifest).unwrap();
    let root: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(tmp.path()).unwrap()).unwrap();

    assert_eq!(
        root["packages"][""]["bin"],
        serde_json::json!({ "a": "a.js", "b": "b.js", "c": "nested/c.js", "d": "d.js" }),
        "only the leading ./ segments are shed; the rest of the path is kept"
    );
}

/// A workspace member's required peer is recorded on its importer with
/// the peer range as the specifier — the same shape the resolver seeds
/// under `auto_install_peers`, and the one the freshness check compares
/// the manifest's peers against. Two providers, both real: a hoisted
/// registry copy at the root (apollo-server's `graphql`) and a root
/// link to a sibling member (socket.io's `socket.io-adapter`). An
/// optional peer stays out, and a peer the member also declares as a
/// dependency is not recorded twice.
#[test]
fn test_parse_npm_workspace_importer_records_required_peers() {
    let tmp = tempfile::NamedTempFile::new().unwrap();
    let content = r#"{
            "name": "root",
            "version": "1.0.0",
            "lockfileVersion": 3,
            "packages": {
                "": {
                    "name": "root",
                    "version": "1.0.0",
                    "workspaces": ["packages/*"]
                },
                "node_modules/@scope/adapter": { "resolved": "packages/adapter", "link": true },
                "node_modules/@scope/plugin": { "resolved": "packages/plugin", "link": true },
                "node_modules/graphql": { "version": "16.11.0" },
                "node_modules/react": { "version": "19.2.0" },
                "packages/adapter": { "version": "2.5.8" },
                "packages/plugin": {
                    "name": "@scope/plugin",
                    "version": "0.3.0",
                    "dependencies": { "react": "^19" },
                    "peerDependencies": {
                        "@scope/adapter": "~2.5.5",
                        "graphql": "14.x || 15.x || 16.x",
                        "react": ">=18",
                        "vue": "^3"
                    },
                    "peerDependenciesMeta": { "vue": { "optional": true } }
                }
            }
        }"#;
    std::fs::write(tmp.path(), content).unwrap();

    let graph = parse(tmp.path()).unwrap();
    let plugin = graph
        .importers
        .get("packages/plugin")
        .expect("plugin importer");
    let mut recorded: Vec<(&str, &str, DepType)> = plugin
        .iter()
        .map(|d| (d.name.as_str(), d.specifier.as_deref().unwrap(), d.dep_type))
        .collect();
    recorded.sort_by(|a, b| a.0.cmp(b.0));
    assert_eq!(
        recorded,
        vec![
            ("@scope/adapter", "~2.5.5", DepType::Production),
            ("graphql", "14.x || 15.x || 16.x", DepType::Production),
            ("react", "^19", DepType::Production),
        ],
        "required peers ride the importer as Production deps with the peer range; \
         the optional `vue` and a second `react` row do not"
    );
    let adapter = plugin.iter().find(|d| d.name == "@scope/adapter").unwrap();
    assert!(
        matches!(
            graph.packages[&adapter.dep_path].local_source,
            Some(LocalSource::Link(ref p)) if p == Path::new("packages/adapter")
        ),
        "a peer satisfied by a root link resolves to the linked member"
    );
}

/// The root importer gets the same treatment: a required peer the root
/// manifest does not also list as a dependency is recorded from
/// `node_modules/<peer>`.
#[test]
fn test_parse_npm_root_importer_records_required_peer() {
    let tmp = tempfile::NamedTempFile::new().unwrap();
    let content = r#"{
            "name": "lib",
            "version": "1.0.0",
            "lockfileVersion": 3,
            "packages": {
                "": {
                    "name": "lib",
                    "version": "1.0.0",
                    "peerDependencies": { "react": ">=18" }
                },
                "node_modules/react": { "version": "19.2.0", "peer": true }
            }
        }"#;
    std::fs::write(tmp.path(), content).unwrap();

    let graph = parse(tmp.path()).unwrap();
    let root = graph.importers.get(".").expect("root importer");
    assert_eq!(root.len(), 1);
    assert_eq!(root[0].name, "react");
    assert_eq!(root[0].specifier.as_deref(), Some(">=18"));
    assert_eq!(root[0].dep_type, DepType::Production);
}

/// A member nested inside another member resolves through the parent
/// member's own `node_modules` before the root, the way Node's upward
/// walk does from `test/installation/`. puppeteer's lockfile keeps
/// `diff@9` at `test/node_modules/diff` for both `test` and
/// `test/installation`; jumping from the member straight to the root
/// found the wrong copy (or none) and the frozen check refused the file.
#[test]
fn test_parse_npm_nested_member_resolves_through_parent_members_node_modules() {
    let tmp = tempfile::NamedTempFile::new().unwrap();
    let content = r#"{
            "name": "root",
            "version": "1.0.0",
            "lockfileVersion": 3,
            "packages": {
                "": {
                    "name": "root",
                    "version": "1.0.0",
                    "workspaces": ["test", "test/installation"]
                },
                "node_modules/@t/test": { "resolved": "test", "link": true },
                "node_modules/@t/installation": { "resolved": "test/installation", "link": true },
                "node_modules/diff": { "version": "7.0.0" },
                "node_modules/glob": { "version": "13.0.6" },
                "test": {
                    "name": "@t/test",
                    "version": "1.0.0",
                    "dependencies": { "diff": "9.0.0" }
                },
                "test/node_modules/diff": { "version": "9.0.0" },
                "test/installation": {
                    "name": "@t/installation",
                    "version": "1.0.0",
                    "dependencies": { "diff": "^9.0.0" },
                    "devDependencies": { "glob": "13.0.6" }
                }
            }
        }"#;
    std::fs::write(tmp.path(), content).unwrap();

    let graph = parse(tmp.path()).unwrap();
    let installation = graph
        .importers
        .get("test/installation")
        .expect("nested member importer");
    let diff = installation.iter().find(|d| d.name == "diff").unwrap();
    assert_eq!(
        graph.packages[&diff.dep_path].version, "9.0.0",
        "the parent member's copy wins over the root's"
    );
    let glob = installation.iter().find(|d| d.name == "glob").unwrap();
    assert_eq!(
        graph.packages[&glob.dep_path].version, "13.0.6",
        "a dep absent from every ancestor still falls back to the root"
    );
}

/// npm writes no `version` on a local package whose manifest has none.
/// mocha links a test fixture that way (`file:test/compiler-fixtures/...`
/// with a name-only package.json). The reader takes the resolver's own
/// `0.0.0` default rather than refusing the lockfile.
#[test]
fn test_parse_npm_link_target_without_version() {
    let tmp = tempfile::NamedTempFile::new().unwrap();
    let content = r#"{
            "name": "mocha",
            "version": "11.0.0",
            "lockfileVersion": 3,
            "packages": {
                "": {
                    "name": "mocha",
                    "version": "11.0.0",
                    "devDependencies": { "@test/esm-only-loader": "./test/fixtures/esm-only-loader" }
                },
                "node_modules/@test/esm-only-loader": {
                    "resolved": "test/fixtures/esm-only-loader",
                    "link": true
                },
                "test/fixtures/esm-only-loader": { "name": "@test/esm-only-loader", "dev": true }
            }
        }"#;
    std::fs::write(tmp.path(), content).unwrap();

    let graph = parse(tmp.path()).unwrap();
    let root = graph.importers.get(".").expect("root importer");
    assert_eq!(root.len(), 1);
    assert_eq!(root[0].name, "@test/esm-only-loader");
    assert_eq!(root[0].dep_type, DepType::Dev);
    let pkg = &graph.packages[&root[0].dep_path];
    assert_eq!(pkg.version, "0.0.0");
    assert!(matches!(
        pkg.local_source,
        Some(LocalSource::Link(ref p)) if p == Path::new("test/fixtures/esm-only-loader")
    ));
}

/// A package listed under two manifest sections is one importer row,
/// classified by the resolver's section priority. promptfoo declares
/// `@anthropic-ai/claude-agent-sdk` as both a dev and an optional dep;
/// npm mirrors both onto the root entry, and a second `Optional` row
/// tripped the section-drift check on every frozen install.
#[test]
fn test_parse_npm_dep_in_two_sections_is_one_importer_row() {
    let tmp = tempfile::NamedTempFile::new().unwrap();
    let content = r#"{
            "name": "root",
            "version": "1.0.0",
            "lockfileVersion": 3,
            "packages": {
                "": {
                    "name": "root",
                    "version": "1.0.0",
                    "workspaces": ["packages/*"],
                    "devDependencies": { "sdk": "0.3.250" },
                    "optionalDependencies": { "sdk": "0.3.250" }
                },
                "node_modules/@scope/app": { "resolved": "packages/app", "link": true },
                "node_modules/sdk": { "version": "0.3.250", "devOptional": true },
                "packages/app": {
                    "name": "@scope/app",
                    "version": "1.0.0",
                    "dependencies": { "sdk": "0.3.250" },
                    "optionalDependencies": { "sdk": "0.3.250" }
                }
            }
        }"#;
    std::fs::write(tmp.path(), content).unwrap();

    let graph = parse(tmp.path()).unwrap();
    let root: Vec<_> = graph.importers[&".".to_string()]
        .iter()
        .filter(|d| d.name == "sdk")
        .collect();
    assert_eq!(root.len(), 1, "one row for the root, not one per section");
    assert_eq!(root[0].dep_type, DepType::Dev);
    let app: Vec<_> = graph.importers["packages/app"]
        .iter()
        .filter(|d| d.name == "sdk")
        .collect();
    assert_eq!(app.len(), 1, "one row for the member, not one per section");
    // npm installs an optional dependency in place of a regular one.
    assert_eq!(app[0].dep_type, DepType::Optional);
}

/// Lay out an npm project beside its siblings, with `fixture` as its
/// lockfile. Each of `manifests` is a directory relative to the project
/// and its `package.json`.
fn file_link_project(
    fixture: &str,
    manifests: &[(&str, &str)],
) -> (tempfile::TempDir, PathBuf, aube_manifest::PackageJson) {
    let tmp = tempfile::tempdir().unwrap();
    let app = tmp.path().join("app");
    // Created first: `create_dir_all` drops the trailing `.` of `app/.`.
    std::fs::create_dir_all(&app).unwrap();
    for (dir, manifest) in manifests {
        std::fs::create_dir_all(app.join(dir)).unwrap();
        std::fs::write(app.join(dir).join("package.json"), manifest).unwrap();
    }
    let lockfile = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(fixture);
    let lockfile = std::fs::read_to_string(lockfile)
        .unwrap()
        .replace("\r\n", "\n");
    let path = app.join("package-lock.json");
    std::fs::write(&path, lockfile).unwrap();
    let manifest = aube_manifest::PackageJson::from_path(&app.join("package.json")).unwrap();
    (tmp, path, manifest)
}

/// The graph a resolve builds for the project a lockfile was read from: the
/// root's rows are its own declarations. The reader adds one without a
/// specifier for each member npm links at the root, which a write from
/// nothing has to place without.
fn as_resolved(graph: &LockfileGraph) -> LockfileGraph {
    let mut graph = graph.clone();
    if let Some(root) = graph.importers.get_mut(".") {
        root.retain(|dep| dep.specifier.is_some());
    }
    graph
}

/// The project `npm-native-file-links.json` was written for, by npm 11.20.0:
/// `dep` links a `file:` child of its own as a devDependency, `util` is a
/// sibling it depends on, and `../outside` lies beyond the project root.
const FILE_LINKS: &[(&str, &str)] = &[
    (
        ".",
        r#"{"name":"app","version":"1.0.0","dependencies":{"dep":"file:./dep","outside":"file:../outside"}}"#,
    ),
    (
        "dep",
        r#"{"name":"dep","version":"1.0.0","dependencies":{"util":"file:../util"},"devDependencies":{"leaf":"file:./leaf"}}"#,
    ),
    ("dep/leaf", r#"{"name":"leaf","version":"1.0.0"}"#),
    ("util", r#"{"name":"util","version":"1.0.0"}"#),
    (
        "../outside",
        r#"{"name":"outside","version":"1.0.0","dependencies":{"util":"file:../app/util"}}"#,
    ),
];

/// npm installs a `file:` directory inside the project as it does a
/// workspace member, dev dependencies included, so each one reads back as
/// an importer. A directory outside the project gets nothing installed,
/// and the links npm hoists to the root are not the root's dependencies.
#[test]
fn test_parse_npm_file_directories_inside_the_project_are_importers() {
    let (_tmp, path, manifest) = file_link_project("npm-native-file-links.json", FILE_LINKS);
    let graph = super::read::parse(&path, &manifest).unwrap();

    assert_eq!(
        graph.importers.keys().collect::<Vec<_>>(),
        [".", "dep", "dep/leaf", "util"]
    );
    let deps = |importer: &str| {
        let mut deps: Vec<_> = graph.importers[importer]
            .iter()
            .map(|dep| (dep.name.as_str(), dep.dep_type))
            .collect();
        deps.sort();
        deps
    };
    assert_eq!(
        deps("."),
        [
            ("dep", DepType::Production),
            ("outside", DepType::Production)
        ]
    );
    assert_eq!(
        deps("dep"),
        [("leaf", DepType::Dev), ("util", DepType::Production)]
    );
    assert_eq!(
        graph.file_link_importers().into_iter().collect::<Vec<_>>(),
        ["dep", "dep/leaf", "util"]
    );

    let root = path.parent().unwrap();
    let no_overrides = BTreeMap::new();
    assert_eq!(
        graph.check_drift(&manifest, &no_overrides, &[], &Default::default()),
        DriftStatus::Fresh
    );
    assert_eq!(
        graph.check_file_link_drift(
            root,
            &manifest,
            &no_overrides,
            &Default::default(),
            &from_disk
        ),
        DriftStatus::Fresh
    );
    std::fs::write(
        root.join("dep/package.json"),
        r#"{"name":"dep","version":"1.0.0","dependencies":{"util":"file:../util"}}"#,
    )
    .unwrap();
    assert!(
        matches!(
            graph.check_file_link_drift(
                root,
                &manifest,
                &no_overrides,
                &Default::default(),
                &from_disk
            ),
            DriftStatus::Stale { .. }
        ),
        "a devDependency dropped from `dep` is drift"
    );
}

#[test]
fn test_write_byte_identical_to_native_npm_with_file_directories() {
    let (_tmp, path, manifest) = file_link_project("npm-native-file-links.json", FILE_LINKS);
    let original = std::fs::read_to_string(&path).unwrap();
    let graph = super::read::parse(&path, &manifest).unwrap();
    write(&path, &graph, &manifest).unwrap();
    let written = std::fs::read_to_string(&path).unwrap();
    if written != original {
        panic!(
            "npm writer drifted from native npm output.\n\n--- expected ---\n{original}\n--- got ---\n{written}"
        );
    }
}

/// npm copies a linked directory's own `package.json` into its entry
/// (`license`, `bin`, `engines`, peers, and its `name` where that differs
/// from the directory), and flags it by the edges that reach it: `d` is a
/// devDependency and an optional dependency of `o`, so `devOptional`, and
/// so is the peer npm installs for it. Lockfile from npm 11.20.0.
#[test]
fn test_write_byte_identical_to_native_npm_with_file_directory_flags() {
    let (_tmp, path, manifest) = file_link_project(
        "npm-native-file-link-flags.json",
        &[
            (
                ".",
                r#"{"name":"app","version":"1.0.0","devDependencies":{"d":"file:./d","out":"file:../out"},"optionalDependencies":{"o":"file:./o"}}"#,
            ),
            (
                "d",
                r#"{"name":"d","version":"1.0.0","license":"ISC","bin":{"dd":"x.js"},"engines":{"node":">=18"},"peerDependencies":{"p2":"*"},"peerDependenciesMeta":{"q2":{"optional":true}}}"#,
            ),
            (
                "o",
                r#"{"name":"other-o","version":"2.0.0","optionalDependencies":{"d":"file:../d"}}"#,
            ),
            (
                "../out",
                r#"{"name":"out","version":"1.0.0","license":"MIT","bin":{"o":"x.js"},"engines":{"node":">=18"},"dependencies":{"x":"^1.0.0"},"devDependencies":{"z":"^1.0.0"},"peerDependencies":{"p":"*"},"peerDependenciesMeta":{"q":{"optional":true}},"optionalDependencies":{"y":"^1.0.0"}}"#,
            ),
        ],
    );
    let original = std::fs::read_to_string(&path).unwrap();
    let graph = super::read::parse(&path, &manifest).unwrap();
    assert_eq!(
        graph.check_file_link_drift(
            path.parent().unwrap(),
            &manifest,
            &BTreeMap::new(),
            &Default::default(),
            &from_disk,
        ),
        DriftStatus::Fresh,
        "an optional peer npm records only under peerDependenciesMeta is no drift"
    );
    write(&path, &graph, &manifest).unwrap();
    let written = std::fs::read_to_string(&path).unwrap();
    if written != original {
        panic!(
            "npm writer drifted from native npm output.\n\n--- expected ---\n{original}\n--- got ---\n{written}"
        );
    }
}

/// npm writes a `file:` tarball as an ordinary package with a `resolved`
/// of its own, its dependencies hoisted beside it. Written as a link pair,
/// it lost those dependencies and `npm ci` refused the lockfile.
#[test]
fn test_write_emits_file_tarball_as_a_hoisted_package() {
    let local = LocalSource::Tarball(PathBuf::from("./tar-1.0.0.tgz"));
    let dep_path = local.dep_path("tar");
    let mut graph = LockfileGraph::default();
    graph.packages.insert(
        dep_path.clone(),
        LockedPackage {
            name: "tar".to_string(),
            version: "1.0.0".to_string(),
            dep_path: dep_path.clone(),
            local_source: Some(local),
            dependencies: [("is-number".to_string(), "6.0.0".to_string())]
                .into_iter()
                .collect(),
            ..Default::default()
        },
    );
    graph.packages.insert(
        "is-number@6.0.0".to_string(),
        LockedPackage {
            name: "is-number".to_string(),
            version: "6.0.0".to_string(),
            dep_path: "is-number@6.0.0".to_string(),
            ..Default::default()
        },
    );
    graph.importers.insert(
        ".".to_string(),
        vec![DirectDep {
            name: "tar".to_string(),
            dep_path,
            dep_type: DepType::Production,
            specifier: Some("file:./tar-1.0.0.tgz".to_string()),
        }],
    );
    let manifest = aube_manifest::PackageJson {
        name: Some("app".to_string()),
        version: Some("1.0.0".to_string()),
        dependencies: [("tar".to_string(), "file:./tar-1.0.0.tgz".to_string())]
            .into_iter()
            .collect(),
        ..Default::default()
    };
    let out = tempfile::NamedTempFile::new().unwrap();
    write(out.path(), &graph, &manifest).unwrap();

    let doc: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(out.path()).unwrap()).unwrap();
    let packages = doc["packages"].as_object().unwrap();
    assert_eq!(
        packages.keys().collect::<Vec<_>>(),
        ["", "node_modules/is-number", "node_modules/tar"]
    );
    assert_eq!(
        packages["node_modules/tar"]["resolved"],
        "file:tar-1.0.0.tgz"
    );
    assert_eq!(packages["node_modules/is-number"]["version"], "6.0.0");

    let tmp = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(tmp.path(), serde_json::to_string(&doc).unwrap()).unwrap();
    let read = parse(tmp.path()).unwrap();
    assert!(
        matches!(
            read.packages
                .values()
                .find(|pkg| pkg.name == "tar")
                .and_then(|pkg| pkg.local_source.as_ref()),
            Some(LocalSource::Tarball(_))
        ),
        "the tarball reads back as one"
    );
}

/// npm hoists each workspace member to a root `node_modules/<name>` link,
/// which the reader keeps as a root row with no specifier. A root that
/// declares nothing else must still be compared with its manifest: the first
/// dependency added to it went unnoticed, and the lockfile nub then wrote
/// lacked it, which `npm ci` refuses. So did a first declaration of a member's
/// name, and anything declared beside it.
#[test]
fn test_npm_workspace_root_gaining_its_first_dependency_is_drift() {
    let tmp = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(
        tmp.path(),
        r#"{
            "name": "root",
            "lockfileVersion": 3,
            "requires": true,
            "packages": {
                "": { "name": "root", "workspaces": ["packages/*"] },
                "node_modules/a": { "resolved": "packages/a", "link": true },
                "node_modules/b": { "resolved": "packages/b", "link": true },
                "node_modules/is-number": { "version": "6.0.0" },
                "packages/a": { "version": "1.0.0" },
                "packages/b": {
                    "version": "1.0.0",
                    "dependencies": { "is-number": "^6.0.0" }
                }
            }
        }"#,
    )
    .unwrap();
    let graph = parse(tmp.path()).unwrap();
    let manifest = |json: &str| serde_json::from_str::<aube_manifest::PackageJson>(json).unwrap();
    let members = |root: &str| {
        [
            (".".to_string(), manifest(root)),
            (
                "packages/a".to_string(),
                manifest(r#"{"name":"a","version":"1.0.0"}"#),
            ),
            (
                "packages/b".to_string(),
                manifest(r#"{"name":"b","version":"1.0.0","dependencies":{"is-number":"^6.0.0"}}"#),
            ),
        ]
    };
    let drift = |root: &str| {
        graph.check_drift_workspace_for_kind(
            &members(root),
            &BTreeMap::new(),
            &[],
            &Default::default(),
            true,
            LockfileKind::Npm,
        )
    };

    assert_eq!(
        drift(r#"{"name":"root","workspaces":["packages/*"]}"#),
        DriftStatus::Fresh
    );
    for added in [
        r#"{"ms":"2.1.3"}"#,
        r#"{"b":"file:./packages/b"}"#,
        r#"{"b":"file:./packages/b","local":"file:./local"}"#,
    ] {
        let root =
            format!(r#"{{"name":"root","workspaces":["packages/*"],"dependencies":{added}}}"#);
        assert!(
            matches!(drift(&root), DriftStatus::Stale { .. }),
            "the root adding {added} reads fresh"
        );
    }
}

/// A root link holds its name at the root: npm nests every other package of
/// that name under what depends on it, here a linked directory's `^6` and a
/// registry package's `^3`. Two names for one directory each get a link, and
/// the directory one entry. Lockfile from npm 11.20.0, built from nothing,
/// which names that entry for its links' other names; npm's next write drops
/// the name, and so does a rewrite.
#[test]
fn test_write_byte_identical_to_native_npm_with_file_link_names() {
    let (_tmp, path, manifest) = file_link_project(
        "npm-native-file-link-names.json",
        &[
            (
                ".",
                r#"{"name":"app","version":"1.0.0","dependencies":{"alias-one":"file:./local","alias-two":"file:./local","is-number":"file:./isn","other":"file:./other","is-odd":"0.1.2"}}"#,
            ),
            ("local", r#"{"name":"local","version":"1.0.0"}"#),
            ("isn", r#"{"name":"is-number","version":"1.0.0"}"#),
            (
                "other",
                r#"{"name":"other","version":"1.0.0","dependencies":{"is-number":"^6.0.0"}}"#,
            ),
        ],
    );
    let original = std::fs::read_to_string(&path).unwrap();
    let rewritten = original.replace("      \"name\": \"local\",\n", "");
    assert_ne!(rewritten, original);
    let graph = super::read::parse(&path, &manifest).unwrap();
    for (fresh, expected) in [(false, &rewritten), (true, &original)] {
        if fresh {
            std::fs::remove_file(&path).unwrap();
        }
        write(&path, &graph, &manifest).unwrap();
        let written = std::fs::read_to_string(&path).unwrap();
        if written != *expected {
            panic!(
                "npm writer drifted from native npm output (fresh write: {fresh}).\n\n--- expected ---\n{expected}\n--- got ---\n{written}"
            );
        }
    }
}

/// A workspace member keeps its name at the root, so a member's `file:` link
/// under that name nests in the member's own `node_modules`. Lockfile from
/// npm 11.20.0, built from nothing; its next write drops the linked entry's
/// name, and so does a rewrite.
#[test]
fn test_write_byte_identical_to_native_npm_with_a_member_named_like_a_file_link() {
    let (_tmp, path, manifest) = file_link_project(
        "npm-native-file-link-member-name.json",
        &[
            (
                ".",
                r#"{"name":"root","version":"1.0.0","private":true,"workspaces":["packages/*"]}"#,
            ),
            (
                "packages/a",
                r#"{"name":"a","version":"1.0.0","dependencies":{"shared":"file:../../local"}}"#,
            ),
            ("packages/shared", r#"{"name":"shared","version":"1.0.0"}"#),
            ("local", r#"{"name":"local","version":"1.0.0"}"#),
        ],
    );
    let original = std::fs::read_to_string(&path).unwrap();
    let rewritten = original.replace("      \"name\": \"local\",\n", "");
    assert_ne!(rewritten, original);
    let graph = super::read::parse(&path, &manifest).unwrap();
    for (fresh, expected) in [(false, &rewritten), (true, &original)] {
        let graph = if fresh {
            std::fs::remove_file(&path).unwrap();
            as_resolved(&graph)
        } else {
            graph.clone()
        };
        write(&path, &graph, &manifest).unwrap();
        let written = std::fs::read_to_string(&path).unwrap();
        if written != *expected {
            panic!(
                "npm writer drifted from native npm output (fresh write: {fresh}).\n\n--- expected ---\n{expected}\n--- got ---\n{written}"
            );
        }
    }
}

/// A member's `file:` link back to the workspace root: npm records it with an
/// empty `resolved`, the root's entry being its target. It is the member's dev
/// edge alone, and the root stays a project, so a rewrite and a fresh write
/// both match npm 11.20.0's lockfile.
#[test]
fn test_write_byte_identical_to_native_npm_with_a_member_linking_the_root() {
    let (_tmp, path, manifest) = file_link_project(
        "npm-native-file-link-to-root.json",
        &[
            (
                ".",
                r#"{"name":"app","version":"1.0.0","private":true,"workspaces":["packages/*"],"dependencies":{"is-number":"^6.0.0"}}"#,
            ),
            (
                "packages/a",
                r#"{"name":"a","version":"1.0.0","devDependencies":{"app":"file:../.."}}"#,
            ),
        ],
    );
    let original = std::fs::read_to_string(&path).unwrap();
    let graph = super::read::parse(&path, &manifest).unwrap();
    let names = |importer: &str| -> Vec<(&str, DepType)> {
        let mut names: Vec<_> = graph.importers[importer]
            .iter()
            .map(|dep| (dep.name.as_str(), dep.dep_type))
            .collect();
        names.sort();
        names
    };
    assert_eq!(
        names("."),
        [
            ("a", DepType::Production),
            ("is-number", DepType::Production)
        ]
    );
    assert_eq!(names("packages/a"), [("app", DepType::Dev)]);
    assert!(graph.file_link_importers().is_empty());
    for fresh in [false, true] {
        if fresh {
            std::fs::remove_file(&path).unwrap();
        }
        write(&path, &graph, &manifest).unwrap();
        let written = std::fs::read_to_string(&path).unwrap();
        if written != original {
            panic!(
                "npm writer drifted from native npm output (fresh write: {fresh}).\n\n--- expected ---\n{original}\n--- got ---\n{written}"
            );
        }
    }
}

/// A project that links itself (`"app": "file:."`): npm records the link with
/// an empty `resolved`, the root's entry being its target, so a rewrite and a
/// fresh write both match npm 11.20.0's lockfile.
#[test]
fn test_write_byte_identical_to_native_npm_with_a_root_linking_itself() {
    let (_tmp, path, manifest) = file_link_project(
        "npm-native-file-link-self.json",
        &[(
            ".",
            r#"{"name":"app","version":"1.0.0","dependencies":{"app":"file:.","is-number":"^6.0.0"}}"#,
        )],
    );
    let original = std::fs::read_to_string(&path).unwrap();
    let graph = super::read::parse(&path, &manifest).unwrap();
    let app = graph.importers["."]
        .iter()
        .find(|dep| dep.name == "app")
        .expect("the root's link to itself is a root dependency");
    assert_eq!(graph.link_importer(app), Some("."));
    for fresh in [false, true] {
        if fresh {
            std::fs::remove_file(&path).unwrap();
        }
        write(&path, &graph, &manifest).unwrap();
        let written = std::fs::read_to_string(&path).unwrap();
        if written != original {
            panic!(
                "npm writer drifted from native npm output (fresh write: {fresh}).\n\n--- expected ---\n{original}\n--- got ---\n{written}"
            );
        }
    }
}

/// A member's `file:` dependency on another member under another name: npm
/// links the member at the root under its own name and again under the alias,
/// so a rewrite and a fresh write keep both. Lockfile from npm 11.20.0.
#[test]
fn test_write_byte_identical_to_native_npm_with_a_member_linked_under_an_alias() {
    let (_tmp, path, manifest) = file_link_project(
        "npm-native-file-link-member-alias.json",
        &[
            (
                ".",
                r#"{"name":"root","version":"1.0.0","workspaces":["packages/*"]}"#,
            ),
            (
                "packages/a",
                r#"{"name":"a","version":"1.0.0","dependencies":{"alias":"file:../b"}}"#,
            ),
            ("packages/b", r#"{"name":"b","version":"2.0.0"}"#),
        ],
    );
    let original = std::fs::read_to_string(&path).unwrap();
    let graph = super::read::parse(&path, &manifest).unwrap();
    for fresh in [false, true] {
        let graph = if fresh {
            std::fs::remove_file(&path).unwrap();
            as_resolved(&graph)
        } else {
            graph.clone()
        };
        write(&path, &graph, &manifest).unwrap();
        let written = std::fs::read_to_string(&path).unwrap();
        if written != original {
            panic!(
                "npm writer drifted from native npm output (fresh write: {fresh}).\n\n--- expected ---\n{original}\n--- got ---\n{written}"
            );
        }
    }
}

/// A `file:` directory linked from inside another one, whose dependency the
/// root holds at another version: `npm ci` installs nothing under the inner
/// directory, so npm 11.20.0 placed `leaf`'s `is-odd@3` under the outer
/// `vendor/shared`, with `is-even`'s `is-odd@0.1.2` at the root. A rewrite
/// keeps that, and a write from nothing leaves `leaf` its `is-odd@3` where
/// `npm ci` installs it.
#[test]
fn test_write_keeps_a_nested_file_directory_dependency_where_npm_ci_installs_it() {
    let (_tmp, path, manifest) = file_link_project(
        "npm-native-file-link-nested-conflict.json",
        &[
            (
                ".",
                r#"{"name":"root","version":"1.0.0","workspaces":["packages/*"]}"#,
            ),
            (
                "packages/a",
                r#"{"name":"a","version":"1.0.0","dependencies":{"shared":"file:../../vendor/shared"}}"#,
            ),
            (
                "vendor/shared",
                r#"{"name":"shared","version":"1.0.0","dependencies":{"leaf":"file:./leaf"},"devDependencies":{"is-even":"1.0.0"}}"#,
            ),
            (
                "vendor/shared/leaf",
                r#"{"name":"leaf","version":"1.0.0","dependencies":{"is-odd":"^3.0.0"}}"#,
            ),
        ],
    );
    let original = std::fs::read_to_string(&path).unwrap();
    let graph = super::read::parse(&path, &manifest).unwrap();
    for fresh in [false, true] {
        if fresh {
            std::fs::remove_file(&path).unwrap();
        }
        write(&path, &graph, &manifest).unwrap();
        let written = std::fs::read_to_string(&path).unwrap();
        if !fresh && written != original {
            panic!(
                "npm writer drifted from native npm output.\n\n--- expected ---\n{original}\n--- got ---\n{written}"
            );
        }
        assert!(
            !written.contains("\"vendor/shared/leaf/node_modules/"),
            "written under the inner directory (fresh write: {fresh}):\n{written}"
        );
        let back = super::read::parse(&path, &manifest).unwrap();
        let is_odd = back.importers["vendor/shared/leaf"]
            .iter()
            .find(|dep| dep.name == "is-odd")
            .map(|dep| dep.dep_path.as_str());
        assert_eq!(
            is_odd,
            Some("is-odd@3.0.1"),
            "fresh write: {fresh}\n{written}"
        );
    }
}

/// `npm-native-file-link-nested-shadow.json`, written by npm 11.20.0: the root
/// and `shared` take `is-number@4.0.0`, which `shared` resolves from the root,
/// and `shared/leaf` takes `6.0.0`. npm keeps `6.0.0` in `shared/leaf`'s own
/// `node_modules`, since in `shared`'s it would shadow the root's copy for
/// `shared` itself.
#[test]
fn test_write_keeps_a_nested_directory_dependency_from_shadowing_its_host() {
    let (_tmp, path, manifest) = file_link_project(
        "npm-native-file-link-nested-shadow.json",
        &[
            (
                ".",
                r#"{"name":"app","version":"1.0.0","dependencies":{"is-number":"4.0.0","shared":"file:./shared"}}"#,
            ),
            (
                "shared",
                r#"{"name":"shared","version":"1.0.0","dependencies":{"is-number":"4.0.0","leaf":"file:./leaf"}}"#,
            ),
            (
                "shared/leaf",
                r#"{"name":"leaf","version":"1.0.0","dependencies":{"is-number":"6.0.0"}}"#,
            ),
        ],
    );
    let original = std::fs::read_to_string(&path).unwrap();
    let graph = super::read::parse(&path, &manifest).unwrap();
    for fresh in [false, true] {
        if fresh {
            std::fs::remove_file(&path).unwrap();
        }
        write(&path, &graph, &manifest).unwrap();
        let written = std::fs::read_to_string(&path).unwrap();
        if written != original {
            panic!(
                "npm writer drifted from native npm output (fresh write: {fresh}).\n\n--- expected ---\n{original}\n--- got ---\n{written}"
            );
        }
        let back = super::read::parse(&path, &manifest).unwrap();
        for (importer, version) in [("shared", "4.0.0"), ("shared/leaf", "6.0.0")] {
            let is_number = back.importers[importer]
                .iter()
                .find(|dep| dep.name == "is-number")
                .map(|dep| dep.dep_path.clone());
            assert_eq!(
                is_number,
                Some(format!("is-number@{version}")),
                "{importer} (fresh write: {fresh})"
            );
        }
    }
}

/// `npm-native-file-link-root-alias.json`, written by npm 11.20.0 from
/// nothing: the root links member `z` as `shared`, and member `a` links the
/// directory `local` under the same name. The root's link holds the root slot
/// and `a`'s nests. npm names `local`'s entry on that first write only.
#[test]
fn test_write_keeps_the_root_alias_of_a_member_at_the_root() {
    let (_tmp, path, manifest) = file_link_project(
        "npm-native-file-link-root-alias.json",
        &[
            (
                ".",
                r#"{"name":"root","version":"1.0.0","workspaces":["packages/*"],"dependencies":{"shared":"file:./packages/z"}}"#,
            ),
            (
                "packages/a",
                r#"{"name":"a","version":"1.0.0","dependencies":{"shared":"file:../../local"}}"#,
            ),
            ("packages/z", r#"{"name":"z","version":"2.0.0"}"#),
            ("local", r#"{"name":"local","version":"1.0.0"}"#),
        ],
    );
    let original = std::fs::read_to_string(&path).unwrap();
    let rewritten = original.replace("      \"name\": \"local\",\n", "");
    assert_ne!(rewritten, original, "the fixture names `local`'s entry");
    let graph = super::read::parse(&path, &manifest).unwrap();
    for fresh in [false, true] {
        let graph = if fresh {
            std::fs::remove_file(&path).unwrap();
            as_resolved(&graph)
        } else {
            graph.clone()
        };
        write(&path, &graph, &manifest).unwrap();
        let written = std::fs::read_to_string(&path).unwrap();
        let expected = if fresh { &original } else { &rewritten };
        if written != *expected {
            panic!(
                "npm writer drifted from native npm output (fresh write: {fresh}).\n\n--- expected ---\n{expected}\n--- got ---\n{written}"
            );
        }
    }
}

/// `npm-native-file-link-member-slot.json`, written by npm 11.20.0: member
/// `packages/is-number` links at the root under its name, which the root
/// never declares, so the registry `is-number@6.0.0` its `file:` directory
/// `shared` takes stays in `shared`'s own `node_modules`.
#[test]
fn test_write_keeps_an_undeclared_member_link_at_the_root() {
    let (_tmp, path, manifest) = file_link_project(
        "npm-native-file-link-member-slot.json",
        &[
            (
                ".",
                r#"{"name":"root","version":"1.0.0","workspaces":["packages/*"],"dependencies":{"shared":"file:./shared"}}"#,
            ),
            (
                "packages/is-number",
                r#"{"name":"is-number","version":"1.0.0"}"#,
            ),
            (
                "shared",
                r#"{"name":"shared","version":"1.0.0","dependencies":{"is-number":"6.0.0"}}"#,
            ),
        ],
    );
    assert_writes_native_npm(&path, &manifest);
}

/// `npm-native-file-link-host-link.json`, written by npm 11.20.0: `shared`
/// links its own directory `local` as `is-number`, in its `node_modules`
/// since the root holds `is-number@4.0.0`, so the registry `6.0.0` its inner
/// directory `leaf` takes stays in `leaf`'s.
#[test]
fn test_write_keeps_a_nested_directory_dependency_from_replacing_its_host_link() {
    let (_tmp, path, manifest) = file_link_project(
        "npm-native-file-link-host-link.json",
        &[
            (
                ".",
                r#"{"name":"app","version":"1.0.0","dependencies":{"is-number":"4.0.0","shared":"file:./shared"}}"#,
            ),
            (
                "shared",
                r#"{"name":"shared","version":"1.0.0","dependencies":{"is-number":"file:./local","leaf":"file:./leaf"}}"#,
            ),
            ("shared/local", r#"{"name":"is-number","version":"2.0.0"}"#),
            (
                "shared/leaf",
                r#"{"name":"leaf","version":"1.0.0","dependencies":{"is-number":"6.0.0"}}"#,
            ),
        ],
    );
    assert_writes_native_npm(&path, &manifest);
}

/// `npm-native-file-link-sibling-link.json`, written by npm 11.20.0: inside
/// `shared`, `other` links its own directory as `is-number` in its own
/// `node_modules`, which nothing in `shared`'s shadows, so `leaf`'s registry
/// `6.0.0` still moves up into `shared`'s, where `npm ci` installs it.
#[test]
fn test_write_moves_a_nested_directory_dependency_past_a_sibling_link() {
    let (_tmp, path, manifest) = file_link_project(
        "npm-native-file-link-sibling-link.json",
        &[
            (
                ".",
                r#"{"name":"app","version":"1.0.0","dependencies":{"is-number":"4.0.0","shared":"file:./shared"}}"#,
            ),
            (
                "shared",
                r#"{"name":"shared","version":"1.0.0","dependencies":{"leaf":"file:./leaf","other":"file:./other"}}"#,
            ),
            (
                "shared/leaf",
                r#"{"name":"leaf","version":"1.0.0","dependencies":{"is-number":"6.0.0"}}"#,
            ),
            (
                "shared/other",
                r#"{"name":"other","version":"1.0.0","dependencies":{"is-number":"file:./local"}}"#,
            ),
            (
                "shared/other/local",
                r#"{"name":"is-number","version":"2.0.0"}"#,
            ),
        ],
    );
    assert_writes_native_npm(&path, &manifest);
}

/// `npm-native-file-link-root-link.json`, written by npm 11.20.0: `shared`
/// links its own directory as `is-number` from the root, so `leaf`'s registry
/// `6.0.0` stays in `leaf`'s `node_modules` rather than shadow that link for
/// `shared`.
#[test]
fn test_write_keeps_a_nested_directory_dependency_from_shadowing_a_host_link() {
    let (_tmp, path, manifest) = file_link_project(
        "npm-native-file-link-root-link.json",
        &[
            (
                ".",
                r#"{"name":"app","version":"1.0.0","dependencies":{"shared":"file:./shared"}}"#,
            ),
            (
                "shared",
                r#"{"name":"shared","version":"1.0.0","dependencies":{"is-number":"file:./local","leaf":"file:./leaf"}}"#,
            ),
            ("shared/local", r#"{"name":"is-number","version":"2.0.0"}"#),
            (
                "shared/leaf",
                r#"{"name":"leaf","version":"1.0.0","dependencies":{"is-number":"6.0.0"}}"#,
            ),
        ],
    );
    assert_writes_native_npm(&path, &manifest);
}

/// `npm-native-file-link-transitive-name.json`, written by npm 11.20.0: the
/// root's `is-odd` brings `is-number@3.0.0`, which npm places at the root
/// before `shared`'s link of that name, so the link nests in `shared`'s
/// `node_modules`.
#[test]
fn test_write_places_the_root_tree_before_a_directory_link() {
    let (_tmp, path, manifest) = file_link_project(
        "npm-native-file-link-transitive-name.json",
        &[
            (
                ".",
                r#"{"name":"app","version":"1.0.0","dependencies":{"is-odd":"0.1.2","shared":"file:./shared"}}"#,
            ),
            (
                "shared",
                r#"{"name":"shared","version":"1.0.0","dependencies":{"is-number":"file:./local"}}"#,
            ),
            ("shared/local", r#"{"name":"is-number","version":"2.0.0"}"#),
        ],
    );
    assert_writes_native_npm(&path, &manifest);
}

/// `npm-native-file-link-discovery.json`, written by npm 11.20.0: `shared`
/// links `proxy` and `z`, and `proxy` links `a`. npm reaches `z` before `a`,
/// so `z`'s registry `is-number@6.0.0` takes the root and `a`'s link of that
/// name nests, though `shared/a` sorts first by path.
#[test]
fn test_write_takes_file_directories_in_the_order_npm_reaches_them() {
    let (_tmp, path, manifest) = file_link_project(
        "npm-native-file-link-discovery.json",
        &[
            (
                ".",
                r#"{"name":"app","version":"1.0.0","dependencies":{"shared":"file:./shared"}}"#,
            ),
            (
                "shared",
                r#"{"name":"shared","version":"1.0.0","dependencies":{"proxy":"file:./proxy","z":"file:./z"}}"#,
            ),
            (
                "shared/proxy",
                r#"{"name":"proxy","version":"1.0.0","dependencies":{"a":"file:../a"}}"#,
            ),
            (
                "shared/a",
                r#"{"name":"a","version":"1.0.0","dependencies":{"is-number":"file:./local"}}"#,
            ),
            (
                "shared/a/local",
                r#"{"name":"is-number","version":"2.0.0"}"#,
            ),
            (
                "shared/z",
                r#"{"name":"z","version":"1.0.0","dependencies":{"is-number":"6.0.0"}}"#,
            ),
        ],
    );
    assert_writes_native_npm(&path, &manifest);
}

#[test]
fn test_write_takes_a_level_of_file_directories_in_npm_s_collation() {
    // npm sorts `a_current` before `a-legacy`, so the registry `is-number` of
    // the first takes the root and the second's link to its own copy nests.
    let (_tmp, path, manifest) = file_link_project(
        "npm-native-file-link-collation.json",
        &[
            (
                ".",
                r#"{"name":"app","version":"1.0.0","dependencies":{"shared":"file:./shared"}}"#,
            ),
            (
                "shared",
                r#"{"name":"shared","version":"1.0.0","dependencies":{"a_current":"file:./a_current","a-legacy":"file:./a-legacy"}}"#,
            ),
            (
                "shared/a_current",
                r#"{"name":"a_current","version":"1.0.0","dependencies":{"is-number":"6.0.0"}}"#,
            ),
            (
                "shared/a-legacy",
                r#"{"name":"a-legacy","version":"1.0.0","dependencies":{"is-number":"file:./local"}}"#,
            ),
            (
                "shared/a-legacy/local",
                r#"{"name":"is-number","version":"2.0.0"}"#,
            ),
        ],
    );
    assert_writes_native_npm(&path, &manifest);
}

#[test]
fn test_a_name_declared_twice_installs_from_the_section_npm_picks() {
    // npm links `a` to the dev declaration's directory, flagged dev, so
    // `npm ci --omit=dev` leaves it out.
    let manifests = [
        (
            ".",
            r#"{"name":"app","version":"1.0.0","dependencies":{"a":"file:./primary"},"devDependencies":{"a":"file:./dev"}}"#,
        ),
        ("primary", r#"{"name":"a","version":"1.0.0"}"#),
        ("dev", r#"{"name":"a","version":"2.0.0"}"#),
    ];
    let (_tmp, path, manifest) =
        file_link_project("npm-native-file-link-dev-section.json", &manifests);
    let graph = super::read::parse(&path, &manifest).unwrap();
    let rows: Vec<(&str, DepType, Option<&str>)> = graph.importers["."]
        .iter()
        .map(|dep| (dep.name.as_str(), dep.dep_type, graph.link_importer(dep)))
        .collect();
    assert_eq!(rows, [("a", DepType::Dev, Some("dev"))]);
    assert_writes_native_npm(&path, &manifest);
}

#[test]
fn test_the_root_s_link_to_a_member_is_installed_whatever_declares_it() {
    // npm links a member at the root under its own name in every mode,
    // `--omit=dev` included, however the root declares that name. Another name
    // linked to the member is an ordinary dependency.
    let with_dependency = r#"{"name":"a","version":"1.0.0","dependencies":{"is-number":"6.0.0"}}"#;
    let bare = r#"{"name":"a","version":"1.0.0"}"#;
    for (fixture, root, member, row) in [
        (
            "npm-native-member-dev-only.json",
            r#"{"name":"root","version":"1.0.0","workspaces":["packages/*"],"devDependencies":{"a":"*"}}"#,
            with_dependency,
            vec![("a", DepType::Production)],
        ),
        (
            "npm-native-member-declared-twice.json",
            r#"{"name":"root","version":"1.0.0","workspaces":["packages/*"],"dependencies":{"a":"file:./packages/a"},"devDependencies":{"a":"file:./packages/a"}}"#,
            bare,
            vec![("a", DepType::Production)],
        ),
        (
            "npm-native-member-declared-swapped.json",
            r#"{"name":"root","version":"1.0.0","workspaces":["packages/*"],"dependencies":{"a":"file:./other"},"devDependencies":{"a":"file:./packages/a"}}"#,
            bare,
            vec![("a", DepType::Production)],
        ),
        (
            "npm-native-member-dev-alias.json",
            r#"{"name":"root","version":"1.0.0","workspaces":["packages/*"],"devDependencies":{"alias":"file:./packages/a"}}"#,
            with_dependency,
            vec![("alias", DepType::Dev), ("a", DepType::Production)],
        ),
        // npm never reads a `dependencies` entry `optionalDependencies` also
        // names, so the root's entry records the other two.
        (
            "npm-native-member-optional-dedupe.json",
            r#"{"name":"root","version":"1.0.0","workspaces":["packages/*"],"dependencies":{"a":"file:./other"},"optionalDependencies":{"a":"file:./packages/a"},"devDependencies":{"a":"*"}}"#,
            bare,
            vec![("a", DepType::Production)],
        ),
    ] {
        let (_tmp, path, manifest) =
            file_link_project(fixture, &[(".", root), ("packages/a", member)]);
        let graph = super::read::parse(&path, &manifest).unwrap();
        let rows: Vec<(&str, DepType, Option<&str>)> = graph.importers["."]
            .iter()
            .map(|dep| (dep.name.as_str(), dep.dep_type, graph.link_importer(dep)))
            .collect();
        let expected: Vec<_> = row
            .into_iter()
            .map(|(name, dep_type)| (name, dep_type, Some("packages/a")))
            .collect();
        assert_eq!(rows, expected, "{fixture}");
        if member == bare {
            assert_writes_native_npm(&path, &manifest);
        }
    }
}

#[test]
fn test_a_member_s_link_to_another_member_is_its_own_edge() {
    // npm hoists member `a`'s link to member `b` under another name to the
    // root, and leaves it out with `a`'s dev dependencies under
    // `--omit=dev`. The root links each member under its own name only. The
    // member's entry records every section that declares the name.
    use DepType::{Dev, Production};
    let root = r#"{"name":"root","version":"1.0.0","workspaces":["packages/*"]}"#;
    let bare = |name| format!(r#"{{"name":"{name}","version":"1.0.0"}}"#);
    // The second member entry declares one name twice, which only a write
    // from the member's manifest reproduces.
    for (fixture, a, members, link, recorded, rewrite) in [
        (
            "npm-native-member-alias-of-member.json",
            r#"{"name":"a","version":"1.0.0","devDependencies":{"alias":"file:../b"}}"#,
            &["a", "b"][..],
            "alias",
            &[(Dev, "alias", "file:../b")][..],
            true,
        ),
        (
            "npm-native-member-two-sections.json",
            r#"{"name":"a","version":"1.0.0","dependencies":{"tool":"file:../c"},"devDependencies":{"tool":"file:../b"}}"#,
            &["a", "b", "c"][..],
            "tool",
            &[
                (Production, "tool", "file:../c"),
                (Dev, "tool", "file:../b"),
            ][..],
            false,
        ),
    ] {
        let others: Vec<(String, String)> = members[1..]
            .iter()
            .map(|name| (format!("packages/{name}"), bare(name)))
            .collect();
        let mut manifests = vec![(".", root), ("packages/a", a)];
        manifests.extend(
            others
                .iter()
                .map(|(dir, json)| (dir.as_str(), json.as_str())),
        );
        let (_tmp, path, manifest) = file_link_project(fixture, &manifests);
        let graph = super::read::parse(&path, &manifest).unwrap();
        let rows = |importer: &str| -> Vec<(String, DepType, Option<String>)> {
            graph.importers[importer]
                .iter()
                .map(|dep| {
                    let target = graph.link_importer(dep).map(str::to_string);
                    (dep.name.clone(), dep.dep_type, target)
                })
                .collect()
        };
        let members_at_root: Vec<_> = members
            .iter()
            .map(|name| {
                (
                    name.to_string(),
                    Production,
                    Some(format!("packages/{name}")),
                )
            })
            .collect();
        assert_eq!(rows("."), members_at_root, "{fixture}");
        assert_eq!(
            rows("packages/a"),
            [(link.to_string(), Dev, Some("packages/b".to_string()))],
            "{fixture}"
        );
        let recorded: BTreeMap<(DepType, String), String> = recorded
            .iter()
            .map(|(section, name, spec)| ((*section, name.to_string()), spec.to_string()))
            .collect();
        assert_eq!(
            graph.recorded_declarations["packages/a"], recorded,
            "{fixture}"
        );
        if rewrite {
            assert_writes_native_npm(&path, &manifest);
        }
    }
}

#[test]
fn test_write_leaves_out_a_file_directory_another_section_replaces() {
    // npm installs the optional `a` in place of the regular one, so `old`,
    // whose own `file:` child does not exist, is never read.
    let (_tmp, path, manifest) = file_link_project(
        "npm-native-file-link-superseded.json",
        &[
            (
                ".",
                r#"{"name":"app","version":"1.0.0","dependencies":{"a":"file:./old"},"optionalDependencies":{"a":"file:./selected"}}"#,
            ),
            (
                "old",
                r#"{"name":"a","version":"1.0.0","dependencies":{"child":"file:./child"}}"#,
            ),
            (
                "selected",
                r#"{"name":"a","version":"2.0.0","dependencies":{"is-number":"6.0.0"}}"#,
            ),
        ],
    );
    assert_writes_native_npm(&path, &manifest);
}

#[test]
fn test_bin_entries_are_written_as_npm_normalizes_them() {
    // `npm-normalize-package-bin` on the same entries, run under Node 26.
    let entries = [
        ("x", "./bin.js"),
        ("y", "././d.js"),
        ("z", "lib/../bin/x.js"),
        ("up", "../x.js"),
        ("@scope/s", "cli.js"),
        ("a\\b", "w.js"),
        ("c:d", "e.js"),
        ("win", "bin\\win.js"),
        ("empty", ""),
        ("dot", "."),
        ("..", "x.js"),
        ("trail", "bin/"),
        ("dbl", "bin//x.js"),
    ];
    let written = super::write::npm_bin(entries);
    let written: Vec<(&str, &str)> = written
        .iter()
        .map(|(name, target)| (name.as_ref(), target.as_ref()))
        .collect();
    assert_eq!(
        written,
        [
            ("b", "w.js"),
            ("d", "e.js"),
            ("dbl", "bin/x.js"),
            ("s", "cli.js"),
            ("trail", "bin/"),
            ("up", "x.js"),
            ("win", "bin/win.js"),
            ("x", "bin.js"),
            ("y", "d.js"),
            ("z", "bin/x.js"),
        ]
    );
}

/// Rewriting the npm lockfile at `path`, and writing it from nothing out of the
/// graph a resolve builds, both reproduce it.
/// `npm-native-funding-engines.json`, written by npm 11.20.0: registry
/// packages whose `funding` is a string, an object with a `type`, or an
/// array of sponsors, and `ansi-html-community`'s legacy array `engines`.
/// npm copies both fields as declared, and each sorts by its JSON type.
#[test]
fn test_write_keeps_funding_and_engines_as_declared() {
    let (_tmp, path, manifest) = file_link_project(
        "npm-native-funding-engines.json",
        &[(
            ".",
            r#"{"name":"app","version":"1.0.0","dependencies":{"safe-buffer":"5.2.1","ajv":"8.17.1","escape-string-regexp":"5.0.0","function-bind":"1.1.2","postcss":"8.4.49","ansi-html-community":"0.0.8"}}"#,
        )],
    );
    assert_writes_native_npm(&path, &manifest);
}

/// `npm-native-bundle-collide.json` and `npm-native-bundle-dev.json`, written
/// by npm 11.19.0: `request@2.12.0` ships `form-data` (with its own nested
/// bundle) and `mime` in its tarball, and npm records each where it ships,
/// below `request`. In the first the project also depends on `mime@1.2.7`,
/// which the tree holds as itself beside the shipped copy; in the second
/// `request` is a dev dependency, so its bundle is too, and `awf` declares
/// `"os": "darwin"`, which npm keeps a string.
#[test]
fn test_write_keeps_bundles_below_their_bundlers_as_npm_does() {
    for (fixture, manifest) in [
        (
            "npm-native-bundle-collide.json",
            r#"{"name":"app","version":"1.0.0","dependencies":{"version":"0.1.2","mime":"1.2.7"}}"#,
        ),
        (
            "npm-native-bundle-dev.json",
            r#"{"name":"app","version":"1.0.0","devDependencies":{"version":"0.1.2"},"optionalDependencies":{"awf":"0.2.4"}}"#,
        ),
    ] {
        let (_tmp, path, manifest) = file_link_project(fixture, &[(".", manifest)]);
        assert_writes_native_npm(&path, &manifest);
    }
}

/// `npm-native-manifest-metadata.json`, written by npm 11.20.0: the root, a
/// workspace member and a `file:` directory each get the same fields copied
/// from their `package.json`, `funding` and `engines` in every shape.
#[test]
fn test_write_copies_a_directory_package_s_metadata_as_npm_does() {
    let (_tmp, path, manifest) = file_link_project(
        "npm-native-manifest-metadata.json",
        &[
            (
                ".",
                r#"{"name":"app","version":"1.0.0","license":"MIT","funding":"https://example.com/app","engines":["node >= 0.8.0"],"os":"darwin","bin":{"app":"./cli.js"},"workspaces":["packages/*"],"dependencies":{"local":"file:./local"}}"#,
            ),
            (
                "packages/a",
                r#"{"name":"a","version":"1.0.0","license":"ISC","funding":["https://example.com/a",{"url":"https://example.com/b","type":"github","extra":1}],"engines":"node >= 4","os":["darwin","linux"],"cpu":"arm64","deprecated":"use b","scripts":{"postinstall":"node setup.js"},"peerDependencies":{"ms":"*"},"peerDependenciesMeta":{"ms":{"optional":true}}}"#,
            ),
            (
                "local",
                r#"{"name":"local","version":"1.0.0","license":{"type":"BSD-3-Clause"},"funding":{"url":"https://example.com/l","type":"opencollective"},"engines":{"npm":3,"node":">=4"},"hasInstallScript":true}"#,
            ),
        ],
    );
    assert_writes_native_npm(&path, &manifest);
}

/// A re-resolve whose packuments lacked them keeps the license list and the
/// `NpmOnly` fields the prior lockfile recorded for the same package.
#[test]
fn overlay_keeps_what_only_npm_records() {
    let license: aube_manifest::License =
        serde_json::from_value(serde_json::json!(["MIT", "BSD"])).unwrap();
    let npm_only: aube_manifest::NpmOnly =
        serde_json::from_value(serde_json::json!({"workspaces": ["packages/*"]})).unwrap();
    let mut prior = LockfileGraph::default();
    prior.packages.insert(
        "full@1.0.0".to_string(),
        LockedPackage {
            name: "full".to_string(),
            version: "1.0.0".to_string(),
            dep_path: "full@1.0.0".to_string(),
            license: license.clone(),
            npm_only: npm_only.clone(),
            ..Default::default()
        },
    );
    let mut graph = prior.clone();
    let fresh = graph.packages.get_mut("full@1.0.0").unwrap();
    fresh.license = Default::default();
    fresh.npm_only = Default::default();
    graph.overlay_metadata_from(&prior);
    assert_eq!(graph.packages["full@1.0.0"].license, license);
    assert_eq!(graph.packages["full@1.0.0"].npm_only, npm_only);
}

/// Arborist's `pkgMetaKeys` (`shrinkwrap.js`), `_integrity` written as
/// `integrity`: what npm copies from a package's manifest into its entry.
const NPM_PKG_META_KEYS: [&str; 18] = [
    "version",
    "dependencies",
    "peerDependencies",
    "peerDependenciesMeta",
    "optionalDependencies",
    "bundleDependencies",
    "acceptDependencies",
    "funding",
    "engines",
    "os",
    "cpu",
    "libc",
    "integrity",
    "license",
    "hasInstallScript",
    "bin",
    "deprecated",
    "workspaces",
];

/// A registry package declaring every field npm copies keeps each one, as
/// declared, through a rewrite of npm's lockfile and a write from nothing,
/// and the root gets every one its `package.json` declares (bar
/// `integrity`, which a directory has none of, and `bundleDependencies`,
/// not written for the root yet).
#[test]
fn test_write_copies_every_field_npm_copies_from_a_manifest() {
    let mut declared = serde_json::json!({
        "funding": [{"url": "https://example.com/a"}, "https://example.com/b"],
        "engines": {"node": ">=18"},
        "os": "linux",
        "cpu": ["x64"],
        "libc": ["glibc"],
        "license": [{"type": "BSD", "url": "https://example.com/BSD"}, "MIT"],
        "deprecated": "use other",
        "peerDependencies": {"peer": "*"},
        "peerDependenciesMeta": {"peer": {"optional": false}, "meta-only": {"optional": true}}
    });
    for key in aube_manifest::NpmOnly::KEYS {
        declared[key] = serde_json::json!([format!("{key}/*")]);
    }
    let mut full = declared.as_object().unwrap().clone();
    for (key, value) in [
        ("version", serde_json::json!("1.0.0")),
        (
            "resolved",
            serde_json::json!("https://registry.npmjs.org/full/-/full-1.0.0.tgz"),
        ),
        ("integrity", serde_json::json!("sha512-full")),
        (
            "dependencies",
            serde_json::json!({"bundled": "^1.0.0", "dep": "^1.0.0"}),
        ),
        ("optionalDependencies", serde_json::json!({"opt": "^1.0.0"})),
        ("bundleDependencies", serde_json::json!(["bundled"])),
        ("hasInstallScript", serde_json::json!(true)),
        ("bin", serde_json::json!({"full": "cli.js"})),
    ] {
        full.insert(key.to_string(), value);
    }
    let registry = |name: &str| {
        serde_json::json!({
            "version": "1.0.0",
            "resolved": format!("https://registry.npmjs.org/{name}/-/{name}-1.0.0.tgz"),
            "integrity": format!("sha512-{name}")
        })
    };
    let mut opt = registry("opt");
    opt["optional"] = serde_json::json!(true);
    let mut peer = registry("peer");
    peer["peer"] = serde_json::json!(true);
    let lockfile = serde_json::json!({
        "name": "app",
        "version": "1.0.0",
        "lockfileVersion": 3,
        "requires": true,
        "packages": {
            "": {"name": "app", "version": "1.0.0", "dependencies": {"full": "1.0.0"}},
            "node_modules/full": full,
            "node_modules/full/node_modules/bundled": {"version": "1.0.0", "inBundle": true},
            "node_modules/dep": registry("dep"),
            "node_modules/opt": opt,
            "node_modules/peer": peer
        }
    });
    let mut root = declared.as_object().unwrap().clone();
    root.insert("name".into(), "app".into());
    root.insert("version".into(), "1.0.0".into());
    root.insert("dependencies".into(), serde_json::json!({"full": "1.0.0"}));
    root.insert(
        "optionalDependencies".into(),
        serde_json::json!({"opt": "1.0.0"}),
    );
    root.insert("bin".into(), serde_json::json!({"app": "cli.js"}));
    root.insert(
        "scripts".into(),
        serde_json::json!({"postinstall": "node setup.js"}),
    );

    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("package-lock.json");
    std::fs::write(
        tmp.path().join("package.json"),
        serde_json::to_string(&root).unwrap(),
    )
    .unwrap();
    let manifest = aube_manifest::PackageJson::from_path(&tmp.path().join("package.json")).unwrap();
    std::fs::write(&path, serde_json::to_string(&lockfile).unwrap()).unwrap();
    let graph = super::read::parse(&path, &manifest).unwrap();

    for fresh in [false, true] {
        let graph = if fresh {
            // A resolve lists a peer named only in `peerDependenciesMeta`
            // with a `*` range, as pnpm records it.
            let mut graph = as_resolved(&graph);
            let full = graph.packages.get_mut("full@1.0.0").unwrap();
            full.peer_dependencies
                .insert("meta-only".to_string(), "*".to_string());
            full.meta_only_peers.insert("meta-only".to_string());
            graph
        } else {
            graph.clone()
        };
        write(&path, &graph, &manifest).unwrap();
        let written: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        let entry = &written["packages"]["node_modules/full"];
        for key in NPM_PKG_META_KEYS {
            assert!(
                entry.get(key).is_some(),
                "registry entry lost `{key}` (fresh write: {fresh}): {entry}"
            );
        }
        assert_eq!(
            entry, &lockfile["packages"]["node_modules/full"],
            "fresh write: {fresh}"
        );
        let root_entry = &written["packages"][""];
        for key in NPM_PKG_META_KEYS {
            if key != "integrity" && key != "bundleDependencies" {
                assert!(
                    root_entry.get(key).is_some(),
                    "root entry lost `{key}` (fresh write: {fresh}): {root_entry}"
                );
            }
        }
        for (key, value) in declared.as_object().unwrap() {
            assert_eq!(
                &root_entry[key], value,
                "root `{key}` (fresh write: {fresh})"
            );
        }
    }
}

/// What a resolve gives a package beyond its manifest reaches no part of npm's
/// lockfile: not its sections, a flag or a placement. `repaired` declares
/// nothing; the compatibility database gives it an optional peer and optional
/// edges to `dev-only`, which only a devDependency reaches for npm, and to the
/// `x@2` that `other` nests.
#[test]
fn test_write_records_a_package_as_its_manifest_declares_it() {
    let node = |name: &str, version: &str| LockedPackage {
        name: name.to_string(),
        version: version.to_string(),
        integrity: Some(format!("sha512-{name}-{version}")),
        dep_path: format!("{name}@{version}"),
        declared_dependencies_known: true,
        ..Default::default()
    };
    let mut repaired = node("repaired", "1.0.0");
    for (name, version) in [("dev-only", "1.0.0"), ("x", "2.0.0")] {
        repaired.dependencies.insert(name.into(), version.into());
        repaired
            .optional_dependencies
            .insert(name.into(), version.into());
    }
    repaired
        .peer_dependencies
        .insert("supports-color".into(), "*".into());
    repaired.peer_dependencies_meta.insert(
        "supports-color".into(),
        crate::PeerDepMeta { optional: true },
    );
    repaired.meta_only_peers.insert("supports-color".into());
    repaired.manifest_peers = Some(Default::default());
    let mut other = node("other", "1.0.0");
    other.dependencies.insert("x".into(), "2.0.0".into());
    other
        .declared_dependencies
        .insert("x".into(), "^2.0.0".into());

    let mut graph = LockfileGraph::default();
    for pkg in [
        repaired,
        other,
        node("x", "1.0.0"),
        node("x", "2.0.0"),
        node("dev-only", "1.0.0"),
    ] {
        graph.packages.insert(pkg.dep_path.clone(), pkg);
    }
    let direct = |name: &str, dep_type| DirectDep {
        name: name.to_string(),
        dep_path: format!("{name}@1.0.0"),
        dep_type,
        specifier: Some("^1.0.0".to_string()),
    };
    graph.importers.insert(
        ".".to_string(),
        vec![
            direct("repaired", DepType::Production),
            direct("other", DepType::Production),
            direct("x", DepType::Production),
            direct("dev-only", DepType::Dev),
        ],
    );
    let manifest = aube_manifest::PackageJson {
        name: Some("app".to_string()),
        version: Some("1.0.0".to_string()),
        dependencies: ["repaired", "other", "x"]
            .map(|n| (n.to_string(), "^1.0.0".to_string()))
            .into_iter()
            .collect(),
        dev_dependencies: [("dev-only".to_string(), "^1.0.0".to_string())]
            .into_iter()
            .collect(),
        ..Default::default()
    };

    let out = tempfile::NamedTempFile::new().unwrap();
    write(out.path(), &graph, &manifest).unwrap();
    let written = std::fs::read_to_string(out.path()).unwrap();
    let packages = &serde_json::from_str::<serde_json::Value>(&written).unwrap()["packages"];

    let entry = packages["node_modules/repaired"].as_object().unwrap();
    for section in [
        "dependencies",
        "optionalDependencies",
        "peerDependencies",
        "peerDependenciesMeta",
    ] {
        assert!(
            !entry.contains_key(section),
            "`{section}` is the resolver's:\n{written}"
        );
    }
    assert_eq!(packages["node_modules/dev-only"]["dev"], true, "{written}");
    assert!(
        packages
            .get("node_modules/repaired/node_modules/x")
            .is_none()
            && packages["node_modules/other/node_modules/x"]["version"] == "2.0.0",
        "only `other` needs x@2:\n{written}"
    );
}

/// Lockfiles npm 11.19.0 built from nothing, which a fresh write matches
/// placement for placement. In `npm-native-member-placement.json` the root's
/// `semver@7` leaves `ui`'s `semver@6` resolving to it, so npm takes `ui`
/// first, and its `chalk@5` and `supports-color@9` take the root ahead of
/// `web`'s `chalk@4`, which nests with its own `supports-color@7`; `web`'s
/// `debug@2` takes the root ahead of `util`'s `debug@4`. In
/// `npm-native-member-peer-placement.json` the root holds `react@17`, so
/// `react-dom@18` nests in its member beside the `react@18` it peers with,
/// though nothing holds its own name at the root.
#[test]
fn test_write_places_what_members_install_as_npm_does() {
    let placement = [
        (
            ".",
            r#"{"name":"root","version":"1.0.0","workspaces":["apps/*","packages/*"],"devDependencies":{"semver":"7.6.3"}}"#,
        ),
        (
            "apps/web",
            r#"{"name":"web","version":"1.0.0","dependencies":{"chalk":"4.1.2","debug":"2.6.9","ui":"1.0.0"}}"#,
        ),
        (
            "packages/ui",
            r#"{"name":"ui","version":"1.0.0","dependencies":{"chalk":"5.3.0","semver":"6.3.1","supports-color":"9.4.0"}}"#,
        ),
        (
            "packages/util",
            r#"{"name":"util","version":"1.0.0","dependencies":{"debug":"4.3.7","has-flag":"4.0.0"},"devDependencies":{"semver":"7.6.3"}}"#,
        ),
    ];
    let peer = [
        (
            ".",
            r#"{"name":"root","version":"1.0.0","workspaces":["packages/*"],"dependencies":{"react":"17.0.2"}}"#,
        ),
        (
            "packages/m",
            r#"{"name":"m","version":"1.0.0","dependencies":{"react":"18.2.0","react-dom":"18.2.0"}}"#,
        ),
    ];
    for (fixture, manifests) in [
        ("npm-native-member-placement.json", &placement[..]),
        ("npm-native-member-peer-placement.json", &peer[..]),
    ] {
        let (_tmp, path, manifest) = file_link_project(fixture, manifests);
        assert_writes_native_npm(&path, &manifest);
    }
}

/// A registry graph for [`fresh_npm_write`]: `(name, version, dependencies)`
/// rows, each dependency `(name, version)`.
type Rows<'a> = &'a [(&'a str, &'a str, &'a [(&'a str, &'a str)])];

/// The packages and root rows of `rows` and `root`, with each package's
/// declarations recorded as exactly what it resolves.
fn registry_graph(rows: Rows<'_>, root: &[(&str, &str)]) -> LockfileGraph {
    let mut graph = LockfileGraph::default();
    for (name, version, deps) in rows {
        let dependencies: BTreeMap<String, String> = deps
            .iter()
            .map(|(dep, v)| (dep.to_string(), v.to_string()))
            .collect();
        let dep_path = format!("{name}@{version}");
        graph.packages.insert(
            dep_path.clone(),
            LockedPackage {
                name: name.to_string(),
                version: version.to_string(),
                dep_path,
                declared_dependencies: dependencies.clone(),
                declared_dependencies_known: true,
                dependencies,
                ..Default::default()
            },
        );
    }
    let rows = root
        .iter()
        .map(|(name, version)| DirectDep {
            name: name.to_string(),
            dep_path: format!("{name}@{version}"),
            dep_type: DepType::Production,
            specifier: Some(version.to_string()),
        })
        .collect();
    graph.importers.insert(".".to_string(), rows);
    graph
}

/// `graph` written with no file to keep, and each `packages` entry as
/// `path version` or `path -> target`.
fn fresh_npm_write(graph: &LockfileGraph, root: &[(&str, &str)]) -> (String, Vec<String>) {
    let tmp = tempfile::tempdir().unwrap();
    let manifest: aube_manifest::PackageJson = serde_json::from_value(serde_json::json!({
        "name": "root",
        "version": "1.0.0",
        "dependencies": root.iter().map(|(n, v)| (n.to_string(), v.to_string())).collect::<BTreeMap<_, _>>(),
    }))
    .unwrap();
    let path = tmp.path().join("package-lock.json");
    write(&path, graph, &manifest).unwrap();
    let written = std::fs::read_to_string(&path).unwrap();
    let doc: serde_json::Value = serde_json::from_str(&written).unwrap();
    let entries = doc["packages"]
        .as_object()
        .unwrap()
        .iter()
        .filter(|(path, _)| !path.is_empty())
        .map(|(path, entry)| match entry["link"] == true {
            true => format!("{path} -> {}", entry["resolved"].as_str().unwrap()),
            false => format!("{path} {}", entry["version"].as_str().unwrap()),
        })
        .collect();
    (written, entries)
}

/// A peer edge takes any copy of its name the peer range admits, so the
/// root's `host@1.1.0` serves `peer-only` and `optional-peer`, whose context
/// resolved `host@1.0.0`; a peer the package also depends on is an ordinary
/// edge, as Arborist loads it over the peer one, so `peer-and-dep` keeps its
/// own `host@1.0.0` beside it.
#[test]
fn test_write_takes_a_peer_from_any_copy_its_range_admits() {
    let root = [
        ("host", "1.1.0"),
        ("optional-peer", "1.0.0"),
        ("peer-and-dep", "1.0.0"),
        ("peer-only", "1.0.0"),
    ];
    let mut graph = registry_graph(
        &[
            ("host", "1.0.0", &[]),
            ("host", "1.1.0", &[]),
            ("optional-peer", "1.0.0", &[]),
            ("peer-and-dep", "1.0.0", &[("host", "1.0.0")]),
            ("peer-only", "1.0.0", &[]),
        ],
        &root,
    );
    for name in ["optional-peer", "peer-and-dep", "peer-only"] {
        let pkg = graph.packages.get_mut(&format!("{name}@1.0.0")).unwrap();
        pkg.dependencies
            .insert("host".to_string(), "1.0.0".to_string());
        pkg.peer_dependencies
            .insert("host".to_string(), "^1.0.0".to_string());
    }
    // The graph carries a resolved optional peer as an optional edge too.
    let optional = graph.packages.get_mut("optional-peer@1.0.0").unwrap();
    optional
        .optional_dependencies
        .insert("host".to_string(), "1.0.0".to_string());
    optional
        .peer_dependencies_meta
        .insert("host".to_string(), crate::PeerDepMeta { optional: true });
    let (_, entries) = fresh_npm_write(&graph, &root);
    assert_eq!(
        entries,
        [
            "node_modules/host 1.1.0",
            "node_modules/optional-peer 1.0.0",
            "node_modules/peer-and-dep 1.0.0",
            "node_modules/peer-and-dep/node_modules/host 1.0.0",
            "node_modules/peer-only 1.0.0",
        ]
    );
}

/// A package goes no higher than where it would change what a package below
/// resolves: `c@1` wants `x@2`, but `a`'s `node_modules` would shadow the
/// root's `x@1` from `b@1`, which wants it, so `x@2` nests in `c`, as
/// Arborist's descendant check has it.
#[test]
fn test_write_keeps_what_a_package_below_resolves() {
    let root = [
        ("a", "1.0.0"),
        ("b", "2.0.0"),
        ("c", "2.0.0"),
        ("x", "1.0.0"),
    ];
    let graph = registry_graph(
        &[
            ("a", "1.0.0", &[("b", "1.0.0"), ("c", "1.0.0")]),
            ("b", "1.0.0", &[("x", "1.0.0")]),
            ("b", "2.0.0", &[]),
            ("c", "1.0.0", &[("x", "2.0.0")]),
            ("c", "2.0.0", &[]),
            ("x", "1.0.0", &[]),
            ("x", "2.0.0", &[]),
        ],
        &root,
    );
    let (written, entries) = fresh_npm_write(&graph, &root);
    assert_eq!(
        entries,
        [
            "node_modules/a 1.0.0",
            "node_modules/a/node_modules/b 1.0.0",
            "node_modules/a/node_modules/c 1.0.0",
            "node_modules/a/node_modules/c/node_modules/x 2.0.0",
            "node_modules/b 2.0.0",
            "node_modules/c 2.0.0",
            "node_modules/x 1.0.0",
        ]
    );
    assert_eq!(misresolved(&graph, &written), Vec::<String>::new());
}

/// Conflicting versions that depend on each other in a loop (`s@2 -> q@1 ->
/// r@3 -> s@3 -> q@2 -> s@2`) would nest forever; as Arborist does, the
/// package that would go below a copy of itself links to that copy, and
/// every edge still resolves to the version it wants.
#[test]
fn test_write_links_a_package_below_a_copy_of_itself() {
    let root = [("p", "3.0.0")];
    let graph = registry_graph(
        &[
            ("p", "3.0.0", &[("q", "2.0.0"), ("s", "2.0.0")]),
            ("q", "1.0.0", &[("r", "3.0.0")]),
            ("q", "2.0.0", &[("s", "2.0.0")]),
            ("r", "1.0.0", &[]),
            ("r", "3.0.0", &[("s", "3.0.0")]),
            ("s", "2.0.0", &[("q", "1.0.0"), ("r", "1.0.0")]),
            ("s", "3.0.0", &[("q", "2.0.0")]),
        ],
        &root,
    );
    let (written, entries) = fresh_npm_write(&graph, &root);
    assert_eq!(
        entries,
        [
            "node_modules/p 3.0.0",
            "node_modules/q 2.0.0",
            "node_modules/r 1.0.0",
            "node_modules/s 2.0.0",
            "node_modules/s/node_modules/q 1.0.0",
            "node_modules/s/node_modules/q/node_modules/r 3.0.0",
            "node_modules/s/node_modules/s 3.0.0",
            "node_modules/s/node_modules/s/node_modules/q 2.0.0",
            "node_modules/s/node_modules/s/node_modules/s -> node_modules/s",
        ]
    );
    assert_eq!(misresolved(&graph, &written), Vec::<String>::new());
}

/// The copy a bundler's tarball ships holds its slot below the bundler, as
/// the bundled node does in Arborist's tree: `c@1`, nested below `b`, needs
/// `x@2`, which goes below `c` rather than into the slot `b`'s bundled
/// `x@1` sits in.
#[test]
fn test_write_keeps_a_bundled_copy_s_slot_from_placement() {
    let root = [("b", "1.0.0"), ("c", "2.0.0"), ("x", "3.0.0")];
    let mut graph = registry_graph(
        &[
            ("b", "1.0.0", &[("c", "1.0.0"), ("x", "1.0.0")]),
            ("c", "1.0.0", &[("x", "2.0.0")]),
            ("c", "2.0.0", &[]),
            ("x", "1.0.0", &[]),
            ("x", "2.0.0", &[]),
            ("x", "3.0.0", &[]),
        ],
        &root,
    );
    let bundler = graph.packages.get_mut("b@1.0.0").unwrap();
    bundler.bundled_dependencies = vec!["x".to_string()];
    bundler.bundled_packages = vec![crate::BundledPackage {
        path: "x".to_string(),
        entry: serde_json::json!({"version": "1.0.0"})
            .as_object()
            .unwrap()
            .clone(),
    }];
    graph.packages.get_mut("x@1.0.0").unwrap().in_bundle = true;
    let (written, entries) = fresh_npm_write(&graph, &root);
    assert_eq!(
        entries,
        [
            "node_modules/b 1.0.0",
            "node_modules/b/node_modules/c 1.0.0",
            "node_modules/b/node_modules/c/node_modules/x 2.0.0",
            "node_modules/b/node_modules/x 1.0.0",
            "node_modules/c 2.0.0",
            "node_modules/x 3.0.0",
        ]
    );
    assert_eq!(misresolved(&graph, &written), Vec::<String>::new());
}

/// A bundled dependency its bundler declares optional stays in
/// `optionalDependencies`, and it and what only it reaches in the bundle are
/// `optional`, as npm 11 writes them. One a required bundled dependency also
/// reaches is not.
#[test]
fn test_write_keeps_a_bundled_optional_dependency_optional() {
    let root = [("b", "1.0.0")];
    let mut graph = registry_graph(&[("b", "1.0.0", &[])], &root);
    let bundler = graph.packages.get_mut("b@1.0.0").unwrap();
    for (name, optional) in [("opt", true), ("req", false)] {
        bundler.bundled_dependencies.push(name.to_string());
        bundler
            .declared_dependencies
            .insert(name.to_string(), "1.0.0".to_string());
        if optional {
            bundler.declared_optional.insert(name.to_string());
        }
    }
    let entry = |json: serde_json::Value| json.as_object().unwrap().clone();
    bundler.bundled_packages = vec![
        crate::BundledPackage {
            path: "opt".to_string(),
            entry: entry(
                serde_json::json!({"version": "1.0.0", "dependencies": {"deep": "1.0.0", "shared": "1.0.0"}}),
            ),
        },
        crate::BundledPackage {
            path: "opt/node_modules/deep".to_string(),
            entry: entry(serde_json::json!({"version": "1.0.0"})),
        },
        crate::BundledPackage {
            path: "req".to_string(),
            entry: entry(
                serde_json::json!({"version": "1.0.0", "dependencies": {"shared": "1.0.0"}}),
            ),
        },
        crate::BundledPackage {
            path: "shared".to_string(),
            entry: entry(serde_json::json!({"version": "1.0.0"})),
        },
    ];
    let (written, _) = fresh_npm_write(&graph, &root);
    let packages = &serde_json::from_str::<serde_json::Value>(&written).unwrap()["packages"];
    let b = &packages["node_modules/b"];
    assert_eq!(
        b["optionalDependencies"],
        serde_json::json!({"opt": "1.0.0"}),
        "{written}"
    );
    assert_eq!(
        b["dependencies"],
        serde_json::json!({"req": "1.0.0"}),
        "{written}"
    );
    for (path, optional) in [
        ("opt", true),
        ("opt/node_modules/deep", true),
        ("req", false),
        ("shared", false),
    ] {
        let entry = &packages[format!("node_modules/b/node_modules/{path}")];
        assert_eq!(entry["optional"] == true, optional, "{path}:\n{written}");
    }
}

/// npm records each directory's dependency sections as its `package.json`
/// declares them, one name in all three included, but for the
/// `dependencies` entry an `optionalDependencies` one replaces: a member's
/// in `npm-native-member-sections.json`, a `file:` directory's in
/// `npm-native-file-link-sections.json`, both from npm 11.19.0.
#[test]
fn test_write_records_a_directory_s_sections_as_declared() {
    let all = r#""dependencies":{"is-number":"4.0.0"},"devDependencies":{"is-number":"6.0.0"},"optionalDependencies":{"is-number":"7.0.0"}"#;
    let member = format!(r#"{{"name":"m","version":"1.0.0",{all}}}"#);
    let shared = r#"{"name":"shared","version":"1.0.0","dependencies":{"is-number":"4.0.0","is-odd":"3.0.1"},"devDependencies":{"is-number":"6.0.0"},"optionalDependencies":{"is-number":"7.0.0","is-odd":"3.0.1"}}"#;
    for (fixture, manifests) in [
        (
            "npm-native-member-sections.json",
            [
                (
                    ".",
                    r#"{"name":"root","version":"1.0.0","workspaces":["packages/*"]}"#,
                ),
                ("packages/m", member.as_str()),
            ],
        ),
        (
            "npm-native-file-link-sections.json",
            [
                (
                    ".",
                    r#"{"name":"root","version":"1.0.0","dependencies":{"shared":"file:./shared"}}"#,
                ),
                ("shared", shared),
            ],
        ),
    ] {
        let (_tmp, path, manifest) = file_link_project(fixture, &manifests);
        assert_writes_native_npm(&path, &manifest);
    }
}

/// npm orders directory names outside ASCII by `localeCompare('en')`: the
/// `packages` keys of the members in `npm-native-member-collation.json`, and
/// the `file:` directories it takes in turn in
/// `npm-native-file-link-non-ascii.json`, where `vendor/über` sorts before
/// `vendor/zz`, so its `is-number@6` takes the root. Both from npm 11.19.0.
#[test]
fn test_write_orders_directories_outside_ascii_as_npm_does() {
    const MEMBERS: [&str; 28] = [
        "café",
        "cafe",
        "Zoë",
        "zoe",
        "über",
        "Uber",
        "ñandú",
        "straße",
        "a b",
        "a-b",
        "a_b",
        "a.b",
        "a1",
        "A2",
        "æble",
        "øl",
        "αλφα",
        "Ωμέγα",
        "привет",
        "Ёлка",
        "яблоко",
        "日本",
        "中文",
        "한국어",
        "ひらがな",
        "カタカナ",
        "Ärger",
        "zz",
    ];
    let members: Vec<(String, String)> = MEMBERS
        .iter()
        .enumerate()
        .map(|(i, dir)| {
            (
                format!("packages/{dir}"),
                format!(r#"{{"name":"m{}","version":"1.0.0"}}"#, i + 1),
            )
        })
        .collect();
    let mut collation = vec![(
        ".",
        r#"{"name":"root","version":"1.0.0","workspaces":["packages/*"]}"#,
    )];
    collation.extend(
        members
            .iter()
            .map(|(dir, json)| (dir.as_str(), json.as_str())),
    );
    let file_links = [
        (
            ".",
            r#"{"name":"root","version":"1.0.0","dependencies":{"l1":"file:./vendor/zz","l2":"file:./vendor/über"}}"#,
        ),
        (
            "vendor/zz",
            r#"{"name":"l1","version":"1.0.0","dependencies":{"is-number":"7.0.0"}}"#,
        ),
        (
            "vendor/über",
            r#"{"name":"l2","version":"1.0.0","dependencies":{"is-number":"6.0.0"}}"#,
        ),
    ];
    for (fixture, manifests) in [
        ("npm-native-member-collation.json", &collation[..]),
        ("npm-native-file-link-non-ascii.json", &file_links[..]),
    ] {
        let (_tmp, path, manifest) = file_link_project(fixture, manifests);
        assert_writes_native_npm(&path, &manifest);
    }
}

fn assert_writes_native_npm(path: &Path, manifest: &aube_manifest::PackageJson) {
    let original = std::fs::read_to_string(path).unwrap();
    let graph = super::read::parse(path, manifest).unwrap();
    for fresh in [false, true] {
        let graph = if fresh {
            std::fs::remove_file(path).unwrap();
            as_resolved(&graph)
        } else {
            graph.clone()
        };
        write(path, &graph, manifest).unwrap();
        let written = std::fs::read_to_string(path).unwrap();
        if written != original {
            panic!(
                "npm writer drifted from native npm output (fresh write: {fresh}).\n\n--- expected ---\n{original}\n--- got ---\n{written}"
            );
        }
    }
}

proptest::proptest! {
    /// However a `file:` specifier spells a directory inside the project,
    /// relative to its declarer, through a detour, or absolute, the reader
    /// classifies that directory by the link npm records for it: an importer
    /// of its own, which the declaring row links to. npm writes the specifier
    /// as declared and the link relative to the project, so comparing the two
    /// strings missed every spelling but the plain relative one.
    #[test]
    fn prop_npm_file_directory_is_classified_by_its_link(
        target in proptest::collection::vec("[a-z]{1,6}", 1..4),
        from_member in proptest::bool::ANY,
        spelling in 0..3u8,
    ) {
        let tmp = tempfile::tempdir().unwrap();
        let target = target.join("/");
        let declarer = if from_member { "packages/a" } else { "" };
        let up = "../".repeat(declarer.split('/').filter(|s| !s.is_empty()).count());
        let first = target.split('/').next().unwrap();
        let spec = match spelling {
            0 => format!("file:{up}{target}"),
            1 => format!("file:./{up}{first}/../{target}"),
            _ => format!("file:{}", tmp.path().join(&target).display()),
        };
        let mut packages = serde_json::json!({
            "": { "name": "app", "workspaces": ["packages/*"] },
            "node_modules/shared": { "resolved": target, "link": true },
            "node_modules/is-number": { "version": "6.0.0" },
        });
        packages[&target] =
            serde_json::json!({ "version": "1.0.0", "dependencies": { "is-number": "^6.0.0" } });
        packages[declarer]["dependencies"] = serde_json::json!({ "shared": spec });
        if from_member {
            packages["node_modules/a"] =
                serde_json::json!({ "resolved": "packages/a", "link": true });
            packages["packages/a"]["version"] = serde_json::json!("1.0.0");
        }
        let lockfile = serde_json::json!({
            "name": "app",
            "lockfileVersion": 3,
            "requires": true,
            "packages": packages,
        });
        let path = tmp.path().join("package-lock.json");
        std::fs::write(&path, lockfile.to_string()).unwrap();
        let manifest: aube_manifest::PackageJson =
            serde_json::from_value(packages[""].clone()).unwrap();
        let graph = super::read::parse(&path, &manifest).unwrap();

        let importer = if from_member { "packages/a" } else { "." };
        let shared = graph.importers[importer]
            .iter()
            .find(|dep| dep.name == "shared")
            .expect("the declaration is a row of its declarer");
        proptest::prop_assert_eq!(graph.link_importer(shared), Some(target.as_str()), "{}", spec);
        let rows: Vec<&str> = graph.importers[&target]
            .iter()
            .map(|dep| dep.name.as_str())
            .collect();
        proptest::prop_assert_eq!(rows, ["is-number"], "{}", spec);
    }
}

/// A member nested in another, and one named like a registry package, beside
/// a third: the workspace [`prop_fresh_npm_write_keeps_every_resolution`]
/// generates dependencies for.
const GENERATED_MEMBERS: [(&str, &str); 3] = [
    ("packages/a", "a"),
    ("packages/t", "t"),
    ("packages/t/inner", "inner"),
];

/// An importer's rows for [`prop_fresh_npm_write_keeps_every_resolution`],
/// with the `dependencies` its manifest declares: `(n, v)` is name `n` of
/// `p q r s t` at `v.0.0`, and `(5, _)` a link to the member `link`.
fn generated_rows(
    graph: &mut LockfileGraph,
    deps: &[(usize, u8)],
    link: (&str, &str),
) -> (Vec<DirectDep>, BTreeMap<String, String>) {
    const NAMES: [&str; 5] = ["p", "q", "r", "s", "t"];
    let mut rows: BTreeMap<String, DirectDep> = BTreeMap::new();
    for &(dep, v) in deps {
        let (name, dep_path, specifier) = if dep == 5 {
            let local = LocalSource::Link(PathBuf::from(link.0));
            let dep_path = local.dep_path(link.1);
            graph
                .packages
                .entry(dep_path.clone())
                .or_insert_with(|| LockedPackage {
                    name: link.1.to_string(),
                    version: "1.0.0".to_string(),
                    dep_path: dep_path.clone(),
                    local_source: Some(local),
                    ..Default::default()
                });
            (link.1, dep_path, "1.0.0".to_string())
        } else {
            let name = NAMES[dep];
            (name, format!("{name}@{v}.0.0"), format!("{v}.0.0"))
        };
        rows.entry(name.to_string()).or_insert(DirectDep {
            name: name.to_string(),
            dep_path,
            dep_type: DepType::Production,
            specifier: Some(specifier),
        });
    }
    let declared = rows
        .values()
        .map(|dep| (dep.name.clone(), dep.specifier.clone().unwrap_or_default()))
        .collect();
    (rows.into_values().collect(), declared)
}

type Resolutions = BTreeMap<String, BTreeMap<String, String>>;

/// What each importer's declared rows resolve to (a package key, or `link:`
/// and the directory), and the dependencies of every registry package an
/// importer reaches, by key.
fn resolutions(graph: &LockfileGraph) -> (Resolutions, Resolutions) {
    let importers = graph
        .importers
        .iter()
        .map(|(path, deps)| {
            let rows = deps
                .iter()
                .filter(|dep| dep.specifier.is_some())
                .map(|dep| {
                    let local = graph
                        .packages
                        .get(&dep.dep_path)
                        .and_then(|pkg| pkg.local_source.as_ref());
                    let to = match local {
                        Some(local) => format!("link:{}", local.path_posix()),
                        None => dep.dep_path.clone(),
                    };
                    (dep.name.clone(), to)
                })
                .collect();
            (path.clone(), rows)
        })
        .collect();
    let mut reached = BTreeMap::new();
    let mut queue: Vec<String> = graph
        .importers
        .values()
        .flatten()
        .map(|dep| dep.dep_path.clone())
        .collect();
    while let Some(key) = queue.pop() {
        let Some(pkg) = graph.packages.get(&key) else {
            continue;
        };
        if pkg.local_source.is_none() && reached.insert(key, pkg.dependencies.clone()).is_none() {
            queue.extend(
                pkg.dependencies
                    .iter()
                    .map(|(name, version)| format!("{name}@{version}")),
            );
        }
    }
    (importers, reached)
}

/// Every edge of the lockfile `written` that resolves, by Node's upward walk
/// from where it is written, to something other than what `graph` says: of
/// each copy of a package, and of each importer.
fn misresolved(graph: &LockfileGraph, written: &str) -> Vec<String> {
    let doc: serde_json::Value = serde_json::from_str(written).unwrap();
    let packages: BTreeMap<String, serde_json::Value> = doc["packages"]
        .as_object()
        .unwrap()
        .clone()
        .into_iter()
        .collect();
    // A link into `node_modules` points at a package placed above it, and
    // resolves to that package; any other link, to its directory.
    let resolve = |from: &str, name: &str| {
        let Some(mut slot) = super::layout::resolve_nested(from, name, &packages) else {
            return "nothing".to_string();
        };
        if packages[&slot]["link"] == true {
            let target = packages[&slot]["resolved"].as_str().unwrap().to_string();
            if !target.contains("node_modules/") {
                return format!("link:{target}");
            }
            slot = target;
        }
        format!("{name}@{}", packages[&slot]["version"].as_str().unwrap())
    };
    let (importers, _) = resolutions(graph);
    let mut wrong = Vec::new();
    for (path, entry) in packages.iter().filter(|(_, entry)| entry["link"] != true) {
        let wants: BTreeMap<String, String> = if path.contains("node_modules/") {
            let name = package_name_from_install_path(path).unwrap();
            let key = format!("{name}@{}", entry["version"].as_str().unwrap());
            graph.packages[&key]
                .dependencies
                .iter()
                .map(|(dep, version)| (dep.clone(), format!("{dep}@{version}")))
                .collect()
        } else {
            importers[if path.is_empty() { "." } else { path }].clone()
        };
        for (dep, want) in wants {
            let got = resolve(path, &dep);
            if got != want {
                wrong.push(format!("{path:?} -> {dep}: wants {want}, resolves {got}"));
            }
        }
    }
    wrong
}

proptest::proptest! {
    /// Placing what the members install never changes what an edge resolves
    /// to: however the root, the members and the packages want versions of
    /// the same few names, and of each other, every importer and package of
    /// a fresh write reads back depending on exactly what it did.
    #[test]
    fn prop_fresh_npm_write_keeps_every_resolution(
        package_deps in proptest::collection::vec(
            proptest::collection::vec((0..5usize, 1..4u8), 0..3),
            15,
        ),
        root_deps in proptest::collection::vec((0..6usize, 1..4u8), 0..3),
        member_deps in proptest::collection::vec(
            proptest::collection::vec((0..6usize, 1..4u8), 0..4),
            3,
        ),
    ) {
        const NAMES: [&str; 5] = ["p", "q", "r", "s", "t"];
        let mut graph = LockfileGraph::default();
        for (i, deps) in package_deps.iter().enumerate() {
            let (name, version) = (NAMES[i / 3], format!("{}.0.0", i % 3 + 1));
            let dependencies: BTreeMap<String, String> = deps
                .iter()
                .filter(|(dep, _)| NAMES[*dep] != name)
                .map(|(dep, v)| (NAMES[*dep].to_string(), format!("{v}.0.0")))
                .collect();
            let dep_path = format!("{name}@{version}");
            graph.packages.insert(
                dep_path.clone(),
                LockedPackage {
                    name: name.to_string(),
                    version,
                    dep_path,
                    dependencies,
                    ..Default::default()
                },
            );
        }
        let tmp = tempfile::tempdir().unwrap();
        // The root depends on no registry `t`: a member is named so.
        let root_deps: Vec<(usize, u8)> = root_deps
            .iter()
            .map(|&(dep, v)| (if dep == 4 { 5 } else { dep }, v))
            .collect();
        let (rows, declared) = generated_rows(&mut graph, &root_deps, GENERATED_MEMBERS[0]);
        graph.importers.insert(".".to_string(), rows);
        let manifest: aube_manifest::PackageJson = serde_json::from_value(serde_json::json!({
            "name": "root",
            "version": "1.0.0",
            "workspaces": GENERATED_MEMBERS.map(|(path, _)| path),
            "dependencies": declared,
        }))
        .unwrap();
        for (i, (path, name)) in GENERATED_MEMBERS.iter().enumerate() {
            let (rows, declared) =
                generated_rows(&mut graph, &member_deps[i], GENERATED_MEMBERS[(i + 1) % 3]);
            graph.importers.insert(path.to_string(), rows);
            std::fs::create_dir_all(tmp.path().join(path)).unwrap();
            std::fs::write(
                tmp.path().join(path).join("package.json"),
                serde_json::json!({ "name": name, "version": "1.0.0", "dependencies": declared })
                    .to_string(),
            )
            .unwrap();
        }
        let path = tmp.path().join("package-lock.json");
        write(&path, &graph, &manifest).unwrap();
        let written = std::fs::read_to_string(&path).unwrap();
        let read = super::read::parse(&path, &manifest).unwrap();

        let wrong = misresolved(&graph, &written);
        proptest::prop_assert!(wrong.is_empty(), "{:#?}\nin\n{}", wrong, written);
        let (want_importers, want_packages) = resolutions(&graph);
        let (got_importers, got_packages) = resolutions(&read);
        proptest::prop_assert_eq!(
            &got_importers,
            &want_importers,
            "importers resolve elsewhere in\n{}",
            written
        );
        proptest::prop_assert_eq!(
            &got_packages,
            &want_packages,
            "packages resolve elsewhere in\n{}",
            written
        );
    }
}
