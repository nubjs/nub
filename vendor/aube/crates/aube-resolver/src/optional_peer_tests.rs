//! How many copies of a package an install produces when its optional peers
//! are provided on some paths and not others. pnpm's lockfile is the reference
//! for every expectation here.

use super::*;
use crate::tests::make_packument;
use crate::version_choice_tests::{resolve, resolver_of};
use aube_lockfile::{LockedPackage, LockfileGraph};
use aube_manifest::PackageJson;
use aube_registry::client::RegistryClient;
use aube_registry::config::{FetchPolicy, NpmConfig};
use aube_registry::{Packument, RegistryPackage};
use aube_workspace::Members;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{LazyLock, Mutex};

/// A package with the given optional peers and dependencies.
pub(super) fn pkg(
    name: &str,
    version: &str,
    optional_peers: &[(&str, &str)],
    deps: &[(&str, &str)],
) -> (String, Packument) {
    let mut packument = make_packument(name, &[version], version);
    let meta = packument.versions.get_mut(version).unwrap();
    for (peer, range) in optional_peers {
        meta.peer_dependencies
            .insert((*peer).to_string(), (*range).to_string());
        meta.peer_dependencies_meta.insert(
            (*peer).to_string(),
            aube_registry::PeerDepMeta { optional: true },
        );
    }
    for (dep, range) in deps {
        meta.dependencies
            .insert((*dep).to_string(), (*range).to_string());
    }
    (name.to_string(), packument)
}

pub(super) fn manifest(deps: &[(&str, &str)]) -> PackageJson {
    let mut manifest = PackageJson::default();
    for (dep, range) in deps {
        manifest
            .dependencies
            .insert((*dep).to_string(), (*range).to_string());
    }
    manifest
}

pub(super) fn resolver(packuments: impl IntoIterator<Item = (String, Packument)>) -> Resolver {
    // One for all, since each new one reads the system's certificates. Nothing answers there,
    // so a second try would only be a wait.
    static CLIENT: LazyLock<Arc<RegistryClient>> = LazyLock::new(|| {
        let config = NpmConfig {
            registry: "http://127.0.0.1:0/".to_string(),
            ..Default::default()
        };
        let policy = FetchPolicy {
            retries: 0,
            ..Default::default()
        };
        Arc::new(RegistryClient::from_config_with_policy(config, policy))
    });
    let mut resolver = Resolver::new(CLIENT.clone());
    cache(&mut resolver, packuments);
    resolver
}

fn cache(resolver: &mut Resolver, packuments: impl IntoIterator<Item = (String, Packument)>) {
    let packuments = packuments.into_iter();
    let packuments = packuments.map(|(name, it)| (RegistryPackage::configured(name), it));
    resolver.cache.extend(packuments);
}

async fn members(resolver: &mut Resolver, members: &[(&str, &[(&str, &str)])]) -> LockfileGraph {
    relock(resolver, members, None).await
}

/// Resolve the members again from what an earlier resolve locked.
async fn relock(
    resolver: &mut Resolver,
    members: &[(&str, &[(&str, &str)])],
    locked: Option<LockfileGraph>,
) -> LockfileGraph {
    let mut manifests = Vec::new();
    if members.iter().all(|(path, _)| *path != ".") {
        manifests.push((".".to_string(), PackageJson::default()));
    }
    manifests.extend(
        members
            .iter()
            .map(|(path, deps)| ((*path).to_string(), manifest(deps))),
    );
    let locked = locked.map(as_pnpm_locks);
    resolver
        .resolve_workspace(&manifests, locked.as_ref(), &Members::default())
        .await
        .expect("resolve failed")
}

/// pnpm's lockfile keeps no declarations beside a package's edges.
pub(super) fn as_pnpm_locks(mut graph: LockfileGraph) -> LockfileGraph {
    for pkg in graph.packages.values_mut() {
        pkg.declared_dependencies.clear();
        pkg.declared_dependencies_known = false;
    }
    graph
}

pub(super) fn copies<'g>(graph: &'g LockfileGraph, name: &str) -> Vec<&'g str> {
    graph
        .packages
        .values()
        .filter(|pkg| pkg.name == name)
        .map(|pkg| pkg.dep_path.as_str())
        .collect()
}

fn direct<'g>(graph: &'g LockfileGraph, importer: &str, name: &str) -> Option<&'g str> {
    graph.importers[importer]
        .iter()
        .find(|dep| dep.name == name)
        .map(|dep| dep.dep_path.as_str())
}

#[tokio::test]
async fn a_member_without_the_optional_peer_shares_the_copy_of_a_member_with_it() {
    let mut resolver = resolver([
        pkg("plugin", "1.0.0", &[("vite", "*")], &[]),
        pkg("vite", "7.0.0", &[], &[]),
    ]);
    let graph = members(
        &mut resolver,
        &[
            ("packages/a", &[("plugin", "1.0.0")]),
            ("packages/b", &[("plugin", "1.0.0"), ("vite", "7.0.0")]),
        ],
    )
    .await;

    assert_eq!(copies(&graph, "plugin"), ["plugin@1.0.0(vite@7.0.0)"]);
    assert_eq!(
        direct(&graph, "packages/a", "plugin"),
        Some("plugin@1.0.0(vite@7.0.0)")
    );
    assert_eq!(
        direct(&graph, "packages/a", "vite"),
        None,
        "a hoisted peer binds packages but is never the importer's own dependency"
    );
}

#[tokio::test]
async fn an_optional_peer_binds_a_version_only_a_cousin_brought_in() {
    let mut resolver = resolver([
        pkg("plugin", "1.0.0", &[("vite", "*")], &[]),
        pkg("runner", "1.0.0", &[], &[("vite", "7.0.0")]),
        pkg("vite", "7.0.0", &[], &[]),
    ]);
    let graph = members(
        &mut resolver,
        &[("packages/a", &[("plugin", "1.0.0"), ("runner", "1.0.0")])],
    )
    .await;

    assert_eq!(copies(&graph, "plugin"), ["plugin@1.0.0(vite@7.0.0)"]);
    assert_eq!(
        graph.packages["plugin@1.0.0(vite@7.0.0)"].optional_dependencies["vite"],
        "7.0.0",
    );
}

#[tokio::test]
async fn an_optional_peer_stays_missing_when_no_version_in_the_graph_satisfies_it() {
    let mut resolver = resolver([
        pkg("plugin", "1.0.0", &[("vite", "^6")], &[]),
        pkg("runner", "1.0.0", &[], &[("vite", "7.0.0")]),
        pkg("vite", "7.0.0", &[], &[]),
    ]);
    let graph = members(
        &mut resolver,
        &[("packages/a", &[("plugin", "1.0.0"), ("runner", "1.0.0")])],
    )
    .await;

    assert_eq!(copies(&graph, "plugin"), ["plugin@1.0.0"]);
}

#[tokio::test]
async fn a_hoist_is_passed_over_when_the_importer_rejects_the_providers_own_peer() {
    let mut resolver = resolver([
        pkg("plugin", "1.0.0", &[("vite", "*")], &[]),
        pkg("runner", "1.0.0", &[], &[("vite", "7.0.0")]),
        pkg("rollup", "3.0.0", &[], &[]),
        pkg("vite", "7.0.0", &[("rollup", "^4")], &[]),
    ]);
    let graph = members(
        &mut resolver,
        &[(
            "packages/a",
            &[
                ("plugin", "1.0.0"),
                ("rollup", "3.0.0"),
                ("runner", "1.0.0"),
            ],
        )],
    )
    .await;

    assert_eq!(copies(&graph, "plugin"), ["plugin@1.0.0"]);
}

/// The project holds `x@2`, and the one package that brings `provider` brings `x@1`
/// too. The provider's peer binds that one, so no copy on the project's `x` is left.
#[tokio::test]
async fn a_provider_has_no_copy_for_a_scope_that_never_uses_it() {
    let mut resolver = resolver([
        (
            "plugin".to_string(),
            required_peer("plugin", "provider", "*"),
        ),
        pkg(
            "runner",
            "1.0.0",
            &[],
            &[("plugin", "1.0.0"), ("provider", "1.0.0"), ("x", "1.0.0")],
        ),
        ("provider".to_string(), required_peer("provider", "x", "*")),
        (
            "x".to_string(),
            make_packument("x", &["1.0.0", "2.0.0"], "2.0.0"),
        ),
    ]);
    let graph = members(
        &mut resolver,
        &[("packages/a", &[("runner", "1.0.0"), ("x", "2.0.0")])],
    )
    .await;

    assert_eq!(copies(&graph, "provider"), ["provider@1.0.0(x@1.0.0)"]);
}

/// `p` is outside `parent`'s range, so member `a` cannot hoist it and its copy of
/// `parent` has fewer dependencies than `b`'s. Their `child` binds different
/// versions of `x` though, so the copy is not a subset and each member keeps its own.
#[tokio::test]
async fn a_copy_whose_child_binds_another_peer_version_is_not_a_subset() {
    let mut resolver = resolver([
        pkg("parent", "1.0.0", &[("p", "^2")], &[("child", "1.0.0")]),
        ("child".to_string(), required_peer("child", "x", "*")),
        pkg("p", "1.0.0", &[], &[]),
        (
            "x".to_string(),
            make_packument("x", &["1.0.0", "2.0.0"], "2.0.0"),
        ),
    ]);
    let graph = members(
        &mut resolver,
        &[
            ("packages/a", &[("parent", "1.0.0"), ("x", "1.0.0")]),
            (
                "packages/b",
                &[("p", "1.0.0"), ("parent", "1.0.0"), ("x", "2.0.0")],
            ),
        ],
    )
    .await;

    let child = |importer| {
        let parent = direct(&graph, importer, "parent").expect("a direct dependency");
        graph.packages[parent].dependencies["child"].as_str()
    };
    assert_eq!(child("packages/a"), "1.0.0(x@1.0.0)");
    assert_eq!(child("packages/b"), "1.0.0(x@2.0.0)");
}

/// A peer's own peer keeps copies apart too. `@vitejs/plugin-basic-ssl` peers on
/// `vite`, and two members on different versions of `vite`'s `terser` need one copy
/// each, or one member's plugin imports the other member's `vite`.
#[tokio::test]
async fn members_on_different_versions_of_a_peers_peer_keep_two_copies() {
    let x = make_packument("x", &["1.0.0", "2.0.0"], "2.0.0");
    let mut resolver = resolver([
        ("plugin".to_string(), required_peer("plugin", "p", "*")),
        pkg("p", "1.0.0", &[("x", "*")], &[]),
        ("x".to_string(), x),
    ]);
    let graph = members(
        &mut resolver,
        &[
            (
                "packages/a",
                &[("plugin", "1.0.0"), ("p", "1.0.0"), ("x", "1.0.0")],
            ),
            (
                "packages/b",
                &[("plugin", "1.0.0"), ("p", "1.0.0"), ("x", "2.0.0")],
            ),
        ],
    )
    .await;

    let bound = |importer| {
        let plugin = direct(&graph, importer, "plugin").expect("a direct dependency");
        graph.packages[plugin].dependencies["p"].as_str()
    };
    assert_eq!(bound("packages/a"), "1.0.0(x@1.0.0)");
    assert_eq!(bound("packages/b"), "1.0.0(x@2.0.0)");
}

/// The subset can sit one level down: `a`'s `child` misses the peer `b`'s resolved,
/// so `child` collapses, and `parent`, which differs only by that child, with it.
#[tokio::test]
async fn a_copy_whose_child_is_a_subset_collapses_with_it() {
    let mut resolver = resolver([
        pkg("parent", "1.0.0", &[("p", "^2")], &[("child", "1.0.0")]),
        pkg("child", "1.0.0", &[("vite", ">=6")], &[]),
        pkg("p", "1.0.0", &[], &[]),
        pkg("vite", "5.0.0", &[], &[]),
    ]);
    let graph = members(
        &mut resolver,
        &[
            ("packages/a", &[("parent", "1.0.0")]),
            (
                "packages/b",
                &[("p", "1.0.0"), ("parent", "1.0.0"), ("vite", "5.0.0")],
            ),
        ],
    )
    .await;

    assert_eq!(copies(&graph, "child"), ["child@1.0.0(vite@5.0.0)"]);
    assert_eq!(copies(&graph, "parent").len(), 1);
}

/// Each side of a dependency cycle differs from its larger copy only by the other
/// side, so neither is identical to anything and only comparing them as a pair can
/// collapse them. A pair reached twice counts as fitting, as in pnpm.
#[tokio::test]
async fn copies_in_a_dependency_cycle_collapse_together() {
    let mut resolver = resolver([
        pkg("left", "1.0.0", &[("vite", ">=6")], &[("right", "1.0.0")]),
        pkg("right", "1.0.0", &[("vite", ">=6")], &[("left", "1.0.0")]),
        pkg("vite", "5.0.0", &[], &[]),
    ]);
    let graph = members(
        &mut resolver,
        &[
            ("packages/a", &[("left", "1.0.0")]),
            ("packages/b", &[("left", "1.0.0"), ("vite", "5.0.0")]),
        ],
    )
    .await;

    assert_eq!(
        copies(&graph, "left").len(),
        1,
        "{:?}",
        copies(&graph, "left")
    );
    assert_eq!(
        copies(&graph, "right").len(),
        1,
        "{:?}",
        copies(&graph, "right")
    );
}

/// `vite` is outside the range, so member `a` cannot hoist it, but the package
/// resolved it for member `b` anyway. `a`'s copy is then a subset of `b`'s and
/// collapses into it (`dedupePeerDependents`).
#[tokio::test]
async fn a_copy_missing_a_peer_collapses_into_the_copy_that_resolved_it() {
    let mut resolver = resolver([
        pkg("plugin", "1.0.0", &[("vite", ">=6")], &[]),
        pkg("vite", "5.0.0", &[], &[]),
    ]);
    let graph = members(
        &mut resolver,
        &[
            ("packages/a", &[("plugin", "1.0.0")]),
            ("packages/b", &[("plugin", "1.0.0"), ("vite", "5.0.0")]),
        ],
    )
    .await;

    assert_eq!(copies(&graph, "plugin"), ["plugin@1.0.0(vite@5.0.0)"]);
    assert_eq!(
        direct(&graph, "packages/a", "plugin"),
        Some("plugin@1.0.0(vite@5.0.0)")
    );
}

/// Off, `dedupe-peer-dependents` keeps each importer's own resolution. The
/// hoist still runs: pnpm gates it on either of the two settings.
#[tokio::test]
async fn turning_off_dedupe_peer_dependents_keeps_the_subset_copy() {
    let mut resolver = resolver([
        pkg("plugin", "1.0.0", &[("vite", ">=6")], &[]),
        pkg("vite", "5.0.0", &[], &[]),
    ])
    .with_dedupe_peer_dependents(false);
    let graph = members(
        &mut resolver,
        &[
            ("packages/a", &[("plugin", "1.0.0")]),
            ("packages/b", &[("plugin", "1.0.0"), ("vite", "5.0.0")]),
        ],
    )
    .await;

    assert_eq!(
        copies(&graph, "plugin"),
        ["plugin@1.0.0", "plugin@1.0.0(vite@5.0.0)"]
    );
}

/// The other half of the contract: a peer the package declares itself splits it
/// across consumers on different versions, under pnpm and here, optional or not.
#[tokio::test]
async fn members_on_different_versions_of_a_declared_peer_keep_two_copies() {
    for optional in [true, false] {
        let mut plugin = pkg("plugin", "1.0.0", &[("vite", "*")], &[]);
        if !optional {
            plugin
                .1
                .versions
                .get_mut("1.0.0")
                .unwrap()
                .peer_dependencies_meta
                .clear();
        }
        let vite = make_packument("vite", &["6.0.0", "7.0.0"], "7.0.0");
        let mut resolver = resolver([plugin, ("vite".to_string(), vite)]);
        let graph = members(
            &mut resolver,
            &[
                ("packages/a", &[("plugin", "1.0.0"), ("vite", "6.0.0")]),
                ("packages/b", &[("plugin", "1.0.0"), ("vite", "7.0.0")]),
            ],
        )
        .await;

        assert_eq!(
            copies(&graph, "plugin"),
            ["plugin@1.0.0(vite@6.0.0)", "plugin@1.0.0(vite@7.0.0)"],
            "optional: {optional}"
        );
    }
}

fn database_entry(selector: &str, peer: &str, range: &str) -> DependencyPolicy {
    DependencyPolicy {
        package_extensions: vec![PackageExtension {
            selector: selector.to_string(),
            database_peers: [(peer.to_string(), range.to_string())].into(),
            ..Default::default()
        }],
        ..Default::default()
    }
}

/// `graph` as an install links it.
fn linked(graph: LockfileGraph, policy: &DependencyPolicy) -> LockfileGraph {
    let peers = crate::DatabasePeers {
        extensions: &policy.package_extensions,
        resolve_from_workspace_root: true,
        root_path_peers: Default::default(),
        lockfile_per_project: false,
    };
    peers.link(graph, std::path::Path::new("nowhere"))
}

fn typescript() -> (String, Packument) {
    let packument = make_packument("typescript", &["5.8.3", "5.9.3"], "5.9.3");
    ("typescript".to_string(), packument)
}

/// A database entry repairs an import pnpm does not know about, so it must not
/// produce a second copy pnpm would not install.
#[tokio::test]
async fn a_database_peer_does_not_split_members_on_different_versions() {
    let policy = database_entry("types@*", "typescript", "*");
    let mut resolver = resolver([pkg("types", "1.0.0", &[], &[]), typescript()])
        .with_dependency_policy(policy.clone());
    let graph = members(
        &mut resolver,
        &[
            ("packages/a", &[("types", "1.0.0"), ("typescript", "5.8.3")]),
            ("packages/b", &[("types", "1.0.0"), ("typescript", "5.9.3")]),
        ],
    )
    .await;

    assert_eq!(copies(&graph, "types"), ["types@1.0.0"]);
    assert!(
        graph.packages["types@1.0.0"].dependencies.is_empty(),
        "a lockfile gets nothing that pnpm wouldn't write"
    );
    let graph = linked(graph, &policy);
    assert_eq!(copies(&graph, "types"), ["types@1.0.0"]);
    let types = &graph.packages["types@1.0.0"];
    assert_eq!(
        types.dependencies["typescript"], "5.9.3",
        "the sibling a store-resident copy resolves its import from"
    );
    assert!(types.optional_dependencies.contains_key("typescript"));
    assert!(
        types.peer_dependencies.is_empty(),
        "a repair is not a peer pnpm would write: {:?}",
        types.peer_dependencies
    );
}

/// `b` provides the target and `a` does not. They still share one copy, the way
/// a declared optional peer collapses, and `a`'s copy resolves the same target.
#[tokio::test]
async fn a_database_peer_does_not_split_a_member_without_the_target() {
    let mut resolver = resolver([pkg("types", "1.0.0", &[], &[]), typescript()]);
    let graph = members(
        &mut resolver,
        &[
            ("packages/a", &[("types", "1.0.0")]),
            ("packages/b", &[("types", "1.0.0"), ("typescript", "5.9.3")]),
        ],
    )
    .await;
    let graph = linked(graph, &database_entry("types@*", "typescript", "*"));

    assert_eq!(copies(&graph, "types"), ["types@1.0.0"]);
    assert_eq!(
        graph.packages["types@1.0.0"].dependencies["typescript"],
        "5.9.3"
    );
}

/// A target only a cousin brought in is not on the package's path, so the
/// package keeps resolving its import through its phantom eject. An edge here
/// would stop that eject, and take the target's `@types` package out of reach.
#[tokio::test]
async fn a_database_peer_does_not_bind_a_target_only_a_cousin_holds() {
    let mut resolver = resolver([
        pkg("types", "1.0.0", &[], &[]),
        pkg("runner", "1.0.0", &[], &[("typescript", "5.9.3")]),
        typescript(),
    ]);
    let graph = members(
        &mut resolver,
        &[("packages/a", &[("runner", "1.0.0"), ("types", "1.0.0")])],
    )
    .await;
    let graph = linked(graph, &database_entry("types@*", "typescript", "*"));

    assert!(graph.packages["types@1.0.0"].dependencies.is_empty());
}

/// The nearest provider on each path to the package counts, and the highest of those.
#[tokio::test]
async fn a_database_peer_is_what_the_paths_to_its_package_provide() {
    let types = ("types", "1.0.0");
    let older = ("typescript", "5.8.3");
    let newer = ("typescript", "5.9.3");
    let wrap = ("wrap", "1.0.0");
    let holder = ("holder", "1.0.0");
    type Projects<'a> = &'a [(&'a str, &'a [(&'a str, &'a str)])];
    let cases: &[(Projects, Option<&str>)] = &[
        // `wrap` holds `types` alone, `holder` holds `typescript` 5.8.3 beside it.
        (&[(".", &[wrap, newer])], Some("5.9.3")),
        (&[(".", &[holder, newer])], Some("5.8.3")),
        (&[(".", &[holder, types, newer])], Some("5.9.3")),
        (&[(".", &[holder, wrap])], Some("5.8.3")),
        // The root provides what a member doesn't have, and the member's own comes first.
        (&[(".", &[newer]), ("a", &[wrap])], Some("5.9.3")),
        (&[(".", &[newer]), ("a", &[wrap, older])], Some("5.8.3")),
        (&[(".", &[]), ("a", &[wrap]), ("b", &[newer])], None),
    ];
    for (projects, expected) in cases {
        let mut resolver = resolver([
            pkg("types", "1.0.0", &[], &[]),
            pkg("wrap", "1.0.0", &[], &[types]),
            pkg("holder", "1.0.0", &[], &[types, older]),
            typescript(),
        ]);
        let graph = members(&mut resolver, projects).await;
        let graph = linked(graph, &database_entry("types@*", "typescript", "*"));
        let types = &graph.packages["types@1.0.0"];
        let found = types.dependencies.get("typescript").map(String::as_str);
        assert_eq!(found, *expected, "{projects:?}");
    }
}

/// `adapter` has `types` as a peer and `typescript` 5.9.3 as a dependency of its own. That
/// says nothing about `types`, which comes from the project, declared there or not. `around`
/// brings `adapter` and has 5.9.3 too, which counts only where the project has none. It is
/// the version that the `types` of `adapter` would get if it declared the peer.
#[tokio::test]
async fn a_database_peer_is_not_what_a_consumer_of_its_package_depends_on() {
    let adapter = ("adapter", "1.0.0");
    let around = ("around", "1.0.0");
    let types = ("types", "1.0.0");
    let older = ("typescript", "5.8.3");
    let newer = ("typescript", "5.9.3");
    type Projects<'a> = &'a [(&'a str, &'a [(&'a str, &'a str)])];
    let cases: &[(Projects, Option<&str>)] = &[
        (&[(".", &[adapter, types, older])], Some("5.8.3")),
        (&[(".", &[adapter, types])], None),
        (&[(".", &[adapter, older])], Some("5.8.3")),
        (&[(".", &[adapter])], None),
        (&[(".", &[around, types, older])], Some("5.8.3")),
        (&[(".", &[around, older])], Some("5.8.3")),
        (&[(".", &[around])], Some("5.9.3")),
        (&[(".", &[around, types])], None),
        // Another project that has `types` itself doesn't change what this one provides.
        (&[("a", &[adapter, older]), ("b", &[types])], Some("5.8.3")),
        (&[("a", &[around, older]), ("b", &[types])], Some("5.8.3")),
        (&[("a", &[around]), ("b", &[types])], Some("5.9.3")),
        (&[("a", &[adapter]), ("b", &[types])], None),
        (
            &[("a", &[adapter, newer]), ("b", &[types, older])],
            Some("5.9.3"),
        ),
        (
            &[(".", &[types, older]), ("a", &[adapter, newer])],
            Some("5.9.3"),
        ),
    ];
    for (projects, expected) in cases {
        let mut packument = make_packument("adapter", &["1.0.0"], "1.0.0");
        let meta = packument.versions.get_mut("1.0.0").unwrap();
        meta.dependencies = [("typescript".into(), "5.9.3".into())].into();
        meta.peer_dependencies = [("types".into(), "1.0.0".into())].into();
        let resolved = async |declared: &[(&str, &str)]| {
            let mut resolver = resolver([
                ("adapter".to_string(), packument.clone()),
                pkg("around", "1.0.0", &[], &[adapter, newer]),
                pkg("types", "1.0.0", declared, &[]),
                typescript(),
            ]);
            members(&mut resolver, projects).await
        };
        let graph = linked(
            resolved(&[]).await,
            &database_entry("types@*", "typescript", "*"),
        );
        let types = &graph.packages["types@1.0.0"];
        let found = types.dependencies.get("typescript").map(String::as_str);
        assert_eq!(found, *expected, "{projects:?}");

        // pnpm takes any version in the tree for an optional peer that nothing provides.
        if expected.is_some() {
            let graph = resolved(&[("typescript", "*")]).await;
            let mut packages = graph.packages.values();
            let adapter = packages.find(|pkg| pkg.name == "adapter").unwrap();
            let types = graph.edge_target("types", &adapter.dependencies["types"]);
            let types = &graph.packages[&types.unwrap()];
            let found = types.dependencies.get("typescript").map(String::as_str);
            assert_eq!(found, *expected, "{projects:?}, declared");
        }
    }
}

/// Projects with a lockfile each are linked alone, as each of them installs.
#[tokio::test]
async fn a_database_peer_is_the_projects_own_with_a_lockfile_per_project() {
    let mut resolver = resolver([pkg("types", "1.0.0", &[], &[]), typescript()]);
    let projects: &[(&str, &[(&str, &str)])] = &[
        ("a", &[("types", "1.0.0"), ("typescript", "5.8.3")]),
        ("b", &[("types", "1.0.0"), ("typescript", "5.9.3")]),
    ];
    let graph = members(&mut resolver, projects).await;
    let policy = database_entry("types@*", "typescript", "*");
    let peers = crate::DatabasePeers {
        extensions: &policy.package_extensions,
        resolve_from_workspace_root: false,
        root_path_peers: Default::default(),
        lockfile_per_project: true,
    };
    let graph = peers.link(graph, std::path::Path::new("nowhere"));
    for (project, deps) in projects {
        let direct = &graph.importers[*project];
        let types = direct.iter().find(|dep| dep.name == "types").unwrap();
        let types = &graph.packages[&types.dep_path];
        assert_eq!(types.dependencies["typescript"], deps[1].1, "{project}");
    }
}

#[tokio::test]
async fn a_database_peer_binds_nothing_when_the_graph_lacks_the_target() {
    let mut resolver = resolver([pkg("types", "1.0.0", &[], &[])]);
    let graph = members(&mut resolver, &[("packages/a", &[("types", "1.0.0")])]).await;
    let graph = linked(graph, &database_entry("types@*", "typescript", "*"));

    assert!(graph.packages["types@1.0.0"].dependencies.is_empty());
}

#[tokio::test]
async fn a_peer_the_package_declares_outranks_a_database_entry_for_it() {
    let mut resolver = resolver([
        pkg("types", "1.0.0", &[("typescript", "*")], &[]),
        typescript(),
    ]);
    let graph = members(
        &mut resolver,
        &[
            ("packages/a", &[("types", "1.0.0"), ("typescript", "5.8.3")]),
            ("packages/b", &[("types", "1.0.0"), ("typescript", "5.9.3")]),
        ],
    )
    .await;
    let linked = linked(graph.clone(), &database_entry("types@*", "typescript", "*"));

    assert_eq!(copies(&graph, "types").len(), 2);
    let edges = |graph: &LockfileGraph| -> Vec<_> {
        let packages = graph.packages.values();
        packages.map(|pkg| pkg.dependencies.clone()).collect()
    };
    assert_eq!(edges(&linked), edges(&graph));
}

/// A lockfile's edge is what the last resolve chose, not a pin: an upgraded
/// target must not stay installed just because the old edge named it.
#[tokio::test]
async fn a_lockfile_does_not_pin_a_database_peer() {
    let typescript_pkg = |version: &str| LockedPackage {
        name: "typescript".to_string(),
        version: version.to_string(),
        dep_path: format!("typescript@{version}"),
        ..Default::default()
    };
    let mut existing = LockfileGraph::default();
    existing.packages.insert(
        "types@1.0.0".to_string(),
        LockedPackage {
            name: "types".to_string(),
            version: "1.0.0".to_string(),
            dep_path: "types@1.0.0".to_string(),
            dependencies: BTreeMap::from([("typescript".to_string(), "5.8.3".to_string())]),
            optional_dependencies: BTreeMap::from([(
                "typescript".to_string(),
                "5.8.3".to_string(),
            )]),
            ..Default::default()
        },
    );
    existing
        .packages
        .insert("typescript@5.8.3".to_string(), typescript_pkg("5.8.3"));

    let policy = database_entry("types@*", "typescript", "*");
    let mut resolver = resolver([pkg("types", "1.0.0", &[], &[]), typescript()])
        .with_dependency_policy(policy.clone());
    let graph = resolver
        .resolve(
            &manifest(&[("types", "1.0.0"), ("typescript", "5.9.3")]),
            Some(&existing),
        )
        .await
        .expect("resolve failed");
    let graph = linked(graph, &policy);

    assert_eq!(
        graph.packages["types@1.0.0"].dependencies["typescript"],
        "5.9.3"
    );
    assert_eq!(
        copies(&graph, "typescript"),
        ["typescript@5.9.3"],
        "nothing else names the old target, so it must leave the graph"
    );
}

/// Before these entries left the peer set, a lockfile recorded one the way it
/// records an optional peer the package declares.
#[tokio::test]
async fn a_relock_drops_a_database_peer_an_older_release_recorded_as_a_peer() {
    let policy = || database_entry("types@*", "typescript", "*");
    let deps: &[(&str, &[(&str, &str)])] =
        &[("packages/a", &[("types", "1.0.0"), ("typescript", "5.8.3")])];
    let locked = members(
        &mut resolver([
            pkg("types", "1.0.0", &[("typescript", "*")], &[]),
            typescript(),
        ]),
        deps,
    )
    .await;
    assert_eq!(copies(&locked, "types"), ["types@1.0.0(typescript@5.8.3)"]);

    let undeclared = pkg("types", "1.0.0", &[], &[]);
    let graph = relock(
        &mut resolver([undeclared, typescript()]).with_dependency_policy(policy()),
        deps,
        Some(locked.clone()),
    )
    .await;
    assert_eq!(copies(&graph, "types"), ["types@1.0.0"]);
    assert!(graph.packages["types@1.0.0"].dependencies.is_empty());
    let graph = linked(graph, &policy());
    assert_eq!(
        graph.packages["types@1.0.0"].dependencies["typescript"], "5.8.3",
        "the repair still links the package"
    );

    // With the entry gone too, only the manifest can tell.
    let undeclared = pkg("types", "1.0.0", &[], &[]);
    let graph = relock(
        &mut resolver([undeclared, typescript()]).with_peer_hoisting(PeerHoisting::Pnpm10),
        deps,
        Some(locked.clone()),
    )
    .await;
    let types = &graph.packages["types@1.0.0"];
    assert!(types.dependencies.is_empty() && types.peer_dependencies.is_empty());

    let declared = pkg("types", "1.0.0", &[("typescript", "*")], &[]);
    let graph = relock(
        &mut resolver([declared, typescript()]).with_dependency_policy(policy()),
        deps,
        Some(locked),
    )
    .await;
    assert_eq!(copies(&graph, "types"), ["types@1.0.0(typescript@5.8.3)"]);
}

/// A lockfile holding `host` with a locked optional edge to `backend@1.0.0`.
fn locked_optional_edge() -> LockfileGraph {
    let mut existing = LockfileGraph::default();
    existing.packages.insert(
        "host@1.0.0".to_string(),
        LockedPackage {
            name: "host".to_string(),
            version: "1.0.0".to_string(),
            dep_path: "host@1.0.0".to_string(),
            dependencies: BTreeMap::from([("backend".to_string(), "1.0.0".to_string())]),
            optional_dependencies: BTreeMap::from([("backend".to_string(), "1.0.0".to_string())]),
            ..Default::default()
        },
    );
    existing.packages.insert(
        "backend@1.0.0".to_string(),
        LockedPackage {
            name: "backend".to_string(),
            version: "1.0.0".to_string(),
            dep_path: "backend@1.0.0".to_string(),
            ..Default::default()
        },
    );
    existing
}

/// A resolver where a database entry names `backend` for `host`, whose manifest
/// declares it as an optional dependency or does not.
fn resolver_for_locked_edge(declared: bool) -> Resolver {
    let mut host = make_packument("host", &["1.0.0"], "1.0.0");
    if declared {
        host.versions
            .get_mut("1.0.0")
            .unwrap()
            .optional_dependencies
            .insert("backend".to_string(), "^1.0.0".to_string());
    }
    resolver([
        ("host".to_string(), host),
        (
            "backend".to_string(),
            make_packument("backend", &["1.0.0", "2.0.0"], "2.0.0"),
        ),
    ])
    .with_dependency_policy(database_entry("host@*", "backend", "*"))
}

/// `sharp` has a database entry naming `@img/sharp-wasm32`, which it also declares
/// as optional, so the edge is not the repair even with nothing else holding the name.
#[tokio::test]
async fn a_lockfile_keeps_a_declared_optional_dependency_a_database_entry_also_names() {
    let graph = resolver_for_locked_edge(true)
        .resolve(
            &manifest(&[("host", "1.0.0")]),
            Some(&locked_optional_edge()),
        )
        .await
        .expect("resolve failed");

    assert_eq!(
        graph.packages["host@1.0.0"].dependencies["backend"],
        "1.0.0"
    );
    assert_eq!(copies(&graph, "backend"), ["backend@1.0.0"]);
}

/// Another version of the name in the graph does not make it a repair either: `host`
/// declares `backend` 1, which must not follow the root to 2.
#[tokio::test]
async fn a_lockfile_keeps_a_declared_optional_dependency_when_another_version_is_in_the_graph() {
    let graph = resolver_for_locked_edge(true)
        .resolve(
            &manifest(&[("backend", "2.0.0"), ("host", "1.0.0")]),
            Some(&locked_optional_edge()),
        )
        .await
        .expect("resolve failed");

    assert_eq!(
        graph.packages["host@1.0.0"].dependencies["backend"],
        "1.0.0"
    );
}

struct AddsBackendToHost;

impl ReadPackageHook for AddsBackendToHost {
    fn read_package<'a>(
        &'a mut self,
        mut pkg: aube_registry::VersionMetadata,
    ) -> std::pin::Pin<
        Box<
            dyn std::future::Future<Output = Result<aube_registry::VersionMetadata, String>>
                + Send
                + 'a,
        >,
    > {
        if pkg.name == "host" {
            pkg.optional_dependencies
                .insert("backend".to_string(), "^1.0.0".to_string());
        }
        Box::pin(async move { Ok(pkg) })
    }
}

/// A dependency `readPackage` adds counts as declared, as it does on a fresh resolve.
#[tokio::test]
async fn a_lockfile_keeps_an_optional_dependency_a_read_package_hook_adds() {
    let graph = resolver_for_locked_edge(false)
        .with_read_package_hook(Box::new(AddsBackendToHost))
        .resolve(
            &manifest(&[("backend", "2.0.0"), ("host", "1.0.0")]),
            Some(&locked_optional_edge()),
        )
        .await
        .expect("resolve failed");

    assert_eq!(
        graph.packages["host@1.0.0"].dependencies["backend"],
        "1.0.0"
    );
}

/// With its last provider gone, a repair must not keep the target installed: the same
/// manifest resolved from nothing has neither.
#[tokio::test]
async fn a_lockfile_drops_a_database_peer_when_its_last_provider_leaves() {
    let graph = resolver_for_locked_edge(false)
        .resolve(
            &manifest(&[("host", "1.0.0")]),
            Some(&locked_optional_edge()),
        )
        .await
        .expect("resolve failed");

    assert!(graph.packages["host@1.0.0"].dependencies.is_empty());
    assert!(copies(&graph, "backend").is_empty());
}

/// A repair stays on its locked target while that target is in the graph, even with
/// only another member holding it, so an unrelated change does not move it.
#[tokio::test]
async fn a_lockfile_keeps_a_database_peer_while_its_target_stays() {
    let graph = resolver_for_locked_edge(false)
        .resolve_workspace(
            &[
                (".".to_string(), PackageJson::default()),
                ("packages/a".to_string(), manifest(&[("host", "1.0.0")])),
                ("packages/b".to_string(), manifest(&[("backend", "1.0.0")])),
            ],
            Some(&locked_optional_edge()),
            &Members::default(),
        )
        .await
        .expect("resolve failed");

    assert_eq!(
        graph.packages["host@1.0.0"].dependencies["backend"],
        "1.0.0"
    );
}

/// `nx` holds `supports-color` 7 and has a database entry for `@nx/js`, whose
/// subtree reaches `debug`. pnpm has no such edge, so that `debug` takes the 8 the
/// hoist put on its path, and neither `nx`'s dependencies nor `@nx/js`'s peers
/// change anything's identity. `atool` sorts first because the pass visits a
/// package without peers of its own once, from wherever it reaches it first.
#[tokio::test]
async fn a_database_edge_changes_no_peer_binding_in_its_targets_subtree() {
    let mut resolver = resolver([
        pkg("atool", "1.0.0", &[], &[("color", "7.0.0")]),
        pkg("js", "1.0.0", &[], &[("dbg", "1.0.0")]),
        pkg("dbg", "1.0.0", &[("color", "*")], &[]),
        pkg("worker", "1.0.0", &[], &[("color", "8.0.0")]),
        (
            "color".to_string(),
            make_packument("color", &["7.0.0", "8.0.0"], "8.0.0"),
        ),
    ]);
    let graph = members(
        &mut resolver,
        &[(
            "packages/a",
            &[("atool", "1.0.0"), ("js", "1.0.0"), ("worker", "1.0.0")],
        )],
    )
    .await;
    let graph = linked(graph, &database_entry("atool@*", "js", "*"));

    assert_eq!(copies(&graph, "dbg"), ["dbg@1.0.0(color@8.0.0)"]);
    assert_eq!(copies(&graph, "atool"), ["atool@1.0.0"]);
    assert!(
        graph.packages["atool@1.0.0"].dependencies["js"].starts_with("1.0.0"),
        "the import stays repaired"
    );
}

/// A required peer nothing on the path provides is hoisted first, so an optional
/// peer of the same name binds that version rather than the highest in the graph.
/// `ts-jest` beside a package needing `@babel/core@^7` and another bringing 8.
#[tokio::test]
async fn a_missing_required_peer_decides_the_version_an_optional_one_binds() {
    let mut resolver = resolver([
        pkg("plugin", "1.0.0", &[("core", ">=7 <9")], &[]),
        pkg("runner", "1.0.0", &[], &[("needs-core", "1.0.0")]),
        (
            "needs-core".to_string(),
            required_peer("needs-core", "core", "^7.0.0"),
        ),
        pkg("other", "1.0.0", &[], &[("core", "8.0.0")]),
        (
            "core".to_string(),
            make_packument("core", &["7.0.0", "8.0.0"], "8.0.0"),
        ),
    ]);
    let graph = members(
        &mut resolver,
        &[(
            "packages/a",
            &[("other", "1.0.0"), ("plugin", "1.0.0"), ("runner", "1.0.0")],
        )],
    )
    .await;

    assert_eq!(copies(&graph, "plugin"), ["plugin@1.0.0(core@7.0.0)"]);
    assert_eq!(
        copies(&graph, "needs-core"),
        ["needs-core@1.0.0(core@7.0.0)"]
    );
}

/// A package binding a peer from its parent decides the version for the rest of
/// the importer, ahead of a higher one in the graph. `styled-jsx`'s optional
/// `@babel/core` takes 7 beside `@vitejs/plugin-react`, which holds 7 and has a
/// plugin peering on it, while `@angular/compiler-cli` brings 8.
#[tokio::test]
async fn a_peer_bound_from_a_parent_decides_the_version_an_optional_one_binds() {
    let mut resolver = resolver([
        pkg("plugin", "1.0.0", &[("core", "*")], &[]),
        pkg(
            "holder",
            "1.0.0",
            &[],
            &[("core", "7.0.0"), ("needs-core", "1.0.0")],
        ),
        (
            "needs-core".to_string(),
            required_peer("needs-core", "core", ">=7 <9"),
        ),
        pkg("other", "1.0.0", &[], &[("core", "8.0.0")]),
        (
            "core".to_string(),
            make_packument("core", &["7.0.0", "8.0.0"], "8.0.0"),
        ),
    ]);
    let graph = members(
        &mut resolver,
        &[(
            "packages/a",
            &[("holder", "1.0.0"), ("other", "1.0.0"), ("plugin", "1.0.0")],
        )],
    )
    .await;

    assert_eq!(copies(&graph, "plugin"), ["plugin@1.0.0(core@7.0.0)"]);
    assert_eq!(
        copies(&graph, "needs-core"),
        ["needs-core@1.0.0(core@7.0.0)"]
    );
}

/// Nothing binds the peer from a parent here, so the optional peer takes the
/// highest version, as `styled-jsx` beside `@angular/compiler-cli` alone does.
#[tokio::test]
async fn an_optional_peer_nobody_bound_takes_the_highest_version() {
    let mut resolver = resolver([
        pkg("plugin", "1.0.0", &[("core", "*")], &[]),
        pkg("holder", "1.0.0", &[], &[("core", "7.0.0")]),
        pkg("other", "1.0.0", &[], &[("core", "8.0.0")]),
        (
            "core".to_string(),
            make_packument("core", &["7.0.0", "8.0.0"], "8.0.0"),
        ),
    ]);
    let graph = members(
        &mut resolver,
        &[(
            "packages/a",
            &[("holder", "1.0.0"), ("other", "1.0.0"), ("plugin", "1.0.0")],
        )],
    )
    .await;

    assert_eq!(copies(&graph, "plugin"), ["plugin@1.0.0(core@8.0.0)"]);
}

/// `vite` peers on `esbuild` 0.27 or later. One member has 0.25 beside it, which
/// binds there as it does in pnpm, and the others share what `tsx` brings.
fn vite_and_esbuild() -> Resolver {
    resolver([
        pkg("vite", "8.0.0", &[("esbuild", "^0.27.0 || ^0.28.0")], &[]),
        pkg("tsx", "4.0.0", &[], &[("esbuild", "^0.28.0")]),
        (
            "esbuild".to_string(),
            make_packument("esbuild", &["0.25.0", "0.27.0", "0.28.0"], "0.28.0"),
        ),
        (
            "unrelated".to_string(),
            make_packument("unrelated", &["1.0.0", "1.0.1"], "1.0.1"),
        ),
    ])
}

/// The bound member's copy comes first in the lockfile, so reuse takes that one.
#[tokio::test]
async fn a_relock_leaves_a_peer_one_member_bound_to_that_member() {
    for required in [false, true] {
        let mut resolver = vite_and_esbuild();
        if required {
            let vite = RegistryPackage::configured("vite");
            let vite = resolver.cache.get_mut(&vite).unwrap();
            let vite = vite.versions.get_mut("8.0.0").unwrap();
            vite.peer_dependencies_meta.clear();
        }
        let a: &[(&str, &str)] = &[("esbuild", "0.25.0"), ("vite", "8.0.0")];
        let b: &[(&str, &str)] = &[("tsx", "4.0.0"), ("vite", "8.0.0")];
        let locked = members(&mut resolver, &[("packages/a", a), ("packages/b", b)]).await;

        let b = [b, &[("unrelated", "1.0.1")]].concat();
        let graph = relock(
            &mut resolver,
            &[("packages/a", a), ("packages/b", &b)],
            Some(locked.clone()),
        )
        .await;

        for graph in [&locked, &graph] {
            assert_eq!(
                direct(graph, "packages/a", "vite"),
                Some("vite@8.0.0(esbuild@0.25.0)")
            );
            assert_eq!(
                direct(graph, "packages/b", "vite"),
                Some("vite@8.0.0(esbuild@0.28.0)")
            );
        }
    }
}

/// The version a member depends on is the one it binds, in range or not, with or
/// without a lockfile that recorded another.
#[tokio::test]
async fn a_relock_moves_a_peer_with_the_dependency_that_provides_it() {
    let mut resolver = vite_and_esbuild();
    let before: &[(&str, &str)] = &[("esbuild", "0.28.0"), ("vite", "8.0.0")];
    let locked = members(&mut resolver, &[("packages/a", before)]).await;

    let after: &[(&str, &str)] = &[("esbuild", "0.25.0"), ("vite", "8.0.0")];
    for locked in [None, Some(locked)] {
        let graph = relock(&mut resolver, &[("packages/a", after)], locked).await;

        assert_eq!(copies(&graph, "vite"), ["vite@8.0.0(esbuild@0.25.0)"]);
        assert_eq!(copies(&graph, "esbuild"), ["esbuild@0.25.0"]);
    }
}

/// The root's version of a member's missing peer, when it is out of range or a
/// higher one is in range too. pnpm hoists an optional peer before the root's can
/// stand in for it, unless pnpm 11.18 finds that one in range. npm keeps every peer in
/// range where it can, and Bun binds the root's version whatever its range.
#[tokio::test]
async fn whether_the_roots_version_provides_an_optional_peer_depends_on_the_rules() {
    let (pnpm_11, pnpm_10) = (PeerHoisting::Pnpm11, PeerHoisting::Pnpm10);
    let early_pnpm_11 = PeerHoisting::EarlyPnpm11;
    let (npm, bun) = (PeerHoisting::Npm, PeerHoisting::Bun);
    let beside_tsx: &[(&str, &str)] = &[("tsx", "4.0.0"), ("vite", "8.0.0")];
    let alone: &[(&str, &str)] = &[("vite", "8.0.0")];
    for (rules, root, member, esbuild) in [
        (pnpm_11, "0.25.0", beside_tsx, "0.28.0"),
        (pnpm_10, "0.25.0", beside_tsx, "0.28.0"),
        (npm, "0.25.0", beside_tsx, "0.28.0"),
        (bun, "0.25.0", beside_tsx, "0.25.0"),
        (pnpm_11, "0.25.0", alone, "0.25.0"),
        (pnpm_10, "0.25.0", alone, "0.25.0"),
        (pnpm_11, "0.27.0", beside_tsx, "0.27.0"),
        (early_pnpm_11, "0.27.0", beside_tsx, "0.28.0"),
        (pnpm_10, "0.27.0", beside_tsx, "0.28.0"),
        (npm, "0.27.0", beside_tsx, "0.27.0"),
    ] {
        let mut resolver = vite_and_esbuild().with_peer_hoisting(rules);
        let deps: &[(&str, &str)] = &[("esbuild", root)];
        let graph = members(&mut resolver, &[(".", deps), ("packages/b", member)]).await;

        let bound = format!("vite@8.0.0(esbuild@{esbuild})");
        assert_eq!(copies(&graph, "vite"), [bound], "{rules:?}, root {root}");
    }
}

/// The same where the lockfile has the version of another member for it.
#[tokio::test]
async fn whether_a_recorded_peer_moves_to_the_roots_version_depends_on_the_rules() {
    let a: (&str, &[(&str, &str)]) = ("packages/a", &[("vite", "8.0.0")]);
    let b: (&str, &[(&str, &str)]) = ("packages/b", &[("tsx", "4.0.0")]);
    for (rules, root, esbuild) in [
        (PeerHoisting::Pnpm11, "0.27.0", "0.27.0"),
        (PeerHoisting::EarlyPnpm11, "0.27.0", "0.28.0"),
        (PeerHoisting::Pnpm10, "0.27.0", "0.28.0"),
        (PeerHoisting::Pnpm11, "0.25.0", "0.28.0"),
    ] {
        let mut resolver = vite_and_esbuild().with_peer_hoisting(rules);
        let locked = members(&mut resolver, &[a, b]).await;
        assert_eq!(copies(&locked, "vite"), ["vite@8.0.0(esbuild@0.28.0)"]);

        let deps: &[(&str, &str)] = &[("esbuild", root)];
        let graph = relock(&mut resolver, &[(".", deps), a, b], Some(locked)).await;

        let bound = format!("vite@8.0.0(esbuild@{esbuild})");
        assert_eq!(copies(&graph, "vite"), [bound], "{rules:?}, root {root}");
    }
}

/// pnpm goes by the range that the root asks for, here with a version in it that the root
/// doesn't have.
#[tokio::test]
async fn a_peer_stays_in_the_range_that_the_root_asks_for() {
    type Deps<'a> = &'a [(&'a str, &'a str)];
    let (alone, beside): (Deps, Deps) = (
        &[("vite", "8.0.0")],
        &[("unrelated", "1.0.0"), ("vite", "8.0.0")],
    );
    let b: (&str, Deps) = ("packages/b", &[("tsx", "4.0.0")]);
    let rows = [
        (false, PeerHoisting::Pnpm11, "0.27.0"),
        (false, PeerHoisting::EarlyPnpm11, "0.28.0"),
        (false, PeerHoisting::Pnpm10, "0.28.0"),
        (true, PeerHoisting::Pnpm11, "0.27.0"),
        (true, PeerHoisting::Pnpm10, "0.27.0"),
    ];
    for (required, rules, out_of_range) in rows {
        let catalog = BTreeMap::from([("esbuild".to_string(), ">=0.27.0".to_string())]);
        let mut resolver = vite_and_esbuild()
            .with_peer_hoisting(rules)
            .with_catalogs(BTreeMap::from([("default".to_string(), catalog)]));
        if required {
            let vite = RegistryPackage::configured("vite");
            let vite = resolver.cache.get_mut(&vite).unwrap();
            let vite = vite.versions.get_mut("8.0.0").unwrap();
            vite.peer_dependencies_meta.clear();
        }
        // What pnpm gives a new peer there is what it has without a root.
        let locked = [
            (".", &[("esbuild", "0.27.0")][..]),
            ("packages/a", alone),
            b,
        ];
        resolver.resolve_peers_from_workspace_root = false;
        let locked = members(&mut resolver, &locked).await;
        resolver.resolve_peers_from_workspace_root = true;
        assert_eq!(copies(&locked, "vite"), ["vite@8.0.0(esbuild@0.28.0)"]);

        for (range, esbuild) in [
            (">=0.27.0", "0.28.0"),
            ("catalog:", "0.28.0"),
            ("~0.27.0", out_of_range),
        ] {
            let deps = [(".", &[("esbuild", range)][..]), ("packages/a", beside), b];
            let graph = relock(&mut resolver, &deps, Some(locked.clone())).await;

            assert_eq!(
                direct(&graph, ".", "esbuild"),
                Some("esbuild@0.27.0"),
                "{range}"
            );
            let bound = format!("vite@8.0.0(esbuild@{esbuild})");
            let case = format!("{rules:?}, required {required}, {range}");
            assert_eq!(copies(&graph, "vite"), [bound], "{case}");
        }
    }

    let mut resolver = vite_and_esbuild();
    let root: Deps = &[("esbuild", "0.27.0")];
    let locked = members(&mut resolver, &[(".", root), b]).await;
    for (range, esbuild) in [(">=0.27.0", "0.28.0"), ("~0.27.0", "0.27.0")] {
        let deps = [(".", &[("esbuild", range)][..]), ("packages/a", alone), b];
        let graph = relock(&mut resolver, &deps, Some(locked.clone())).await;

        let bound = format!("vite@8.0.0(esbuild@{esbuild})");
        assert_eq!(copies(&graph, "vite"), [bound], "new, {range}");
    }
}

/// A required one takes the root's version first, in range or not, with or without
/// a lockfile (`workspaceRootDeps` in pnpm's `hoistPeers`). npm keeps it in range.
#[tokio::test]
async fn the_roots_version_comes_first_for_a_members_required_peer() {
    let deps: &[(&str, &[(&str, &str)])] = &[
        (".", &[("esbuild", "0.25.0")]),
        ("packages/b", &[("tsx", "4.0.0"), ("vite", "1.0.0")]),
    ];
    for (rules, bound) in [
        (PeerHoisting::Pnpm11, "vite@1.0.0(esbuild@0.25.0)"),
        (PeerHoisting::Pnpm10, "vite@1.0.0(esbuild@0.25.0)"),
        (PeerHoisting::Bun, "vite@1.0.0(esbuild@0.25.0)"),
        (PeerHoisting::Npm, "vite@1.0.0(esbuild@0.28.0)"),
    ] {
        let mut resolver = vite_and_esbuild().with_peer_hoisting(rules);
        let vite = required_peer("vite", "esbuild", "^0.27.0 || ^0.28.0");
        resolver
            .cache
            .insert(RegistryPackage::configured("vite"), vite);

        let locked = members(&mut resolver, deps).await;
        let graph = relock(&mut resolver, deps, Some(locked.clone())).await;

        for graph in [locked, graph] {
            assert_eq!(copies(&graph, "vite"), [bound], "{rules:?}");
        }
    }
}

/// The root's version is hoisted into the member that misses it, so it is the
/// provider there for an optional peer it is out of range for as well.
#[tokio::test]
async fn an_optional_peer_takes_the_version_a_required_one_brought_from_the_root() {
    let packuments = [
        pkg(
            "plugin",
            "1.0.0",
            &[("backend", "^1.0.0")],
            &[("client", "1.0.0")],
        ),
        (
            "client".to_string(),
            required_peer("client", "backend", "^2.0.0"),
        ),
        (
            "backend".to_string(),
            make_packument("backend", &["1.0.0", "2.0.0"], "2.0.0"),
        ),
    ];
    for rules in [PeerHoisting::Pnpm11, PeerHoisting::Pnpm10] {
        let mut resolver = resolver(packuments.clone()).with_peer_hoisting(rules);
        let graph = members(
            &mut resolver,
            &[
                (".", &[("backend", "2.0.0")]),
                ("packages/a", &[("backend", "1.0.0")]),
                ("packages/b", &[("plugin", "1.0.0")]),
            ],
        )
        .await;

        assert_eq!(
            direct(&graph, "packages/b", "plugin"),
            Some("plugin@1.0.0(backend@2.0.0)"),
            "{rules:?}"
        );
    }
}

/// Every copy the lockfile holds agrees on the binding, so it outlives the
/// dependency that provided it. Bound from nothing, `host` would take 2, where
/// pnpm 11 weighs the range below it too and stays on 1.
#[tokio::test]
async fn a_relock_keeps_a_binding_every_copy_agrees_on() {
    let mut host = required_peer("host", "backend", ">=1");
    host.versions
        .get_mut("1.0.0")
        .unwrap()
        .dependencies
        .insert("tool".to_string(), "1.0.0".to_string());
    let mut resolver = resolver([
        ("host".to_string(), host),
        pkg("tool", "1.0.0", &[("backend", "^1.0.0")], &[]),
        (
            "backend".to_string(),
            make_packument("backend", &["1.0.0", "2.0.0"], "2.0.0"),
        ),
    ]);
    let b: (&str, &[(&str, &str)]) = ("packages/b", &[("backend", "2.0.0")]);
    let before: &[(&str, &str)] = &[("backend", "1.0.0"), ("host", "1.0.0")];
    let locked = members(&mut resolver, &[("packages/a", before), b]).await;

    let after: &[(&str, &str)] = &[("host", "1.0.0")];
    let graph = relock(&mut resolver, &[("packages/a", after), b], Some(locked)).await;

    assert_eq!(copies(&graph, "host"), ["host@1.0.0(backend@1.0.0)"]);
    assert_eq!(copies(&graph, "tool"), ["tool@1.0.0(backend@1.0.0)"]);
}

/// A lockfile an earlier Nub wrote has the one member's version everywhere, while
/// the version in range is still locked for `tsx`.
#[tokio::test]
async fn a_relock_replaces_a_binding_out_of_range_with_a_locked_version_in_range() {
    let mut resolver = vite_and_esbuild();
    let deps: &[(&str, &[(&str, &str)])] =
        &[("packages/b", &[("tsx", "4.0.0"), ("vite", "8.0.0")])];
    let mut locked = members(&mut resolver, deps).await;
    let mut vite = locked
        .packages
        .remove("vite@8.0.0(esbuild@0.28.0)")
        .expect("vite binds the version tsx brings");
    vite.dep_path = "vite@8.0.0(esbuild@0.25.0)".to_string();
    vite.dependencies
        .insert("esbuild".to_string(), "0.25.0".to_string());
    for dep in locked.importers.get_mut("packages/b").unwrap() {
        if dep.name == "vite" {
            dep.dep_path = vite.dep_path.clone();
        }
    }
    let mut esbuild = locked.packages["esbuild@0.28.0"].clone();
    esbuild.version = "0.25.0".to_string();
    esbuild.dep_path = "esbuild@0.25.0".to_string();
    for pkg in [vite, esbuild] {
        locked.packages.insert(pkg.dep_path.clone(), pkg);
    }

    let graph = relock(&mut resolver, deps, Some(locked)).await;

    assert_eq!(copies(&graph, "vite"), ["vite@8.0.0(esbuild@0.28.0)"]);
    assert_eq!(copies(&graph, "esbuild"), ["esbuild@0.28.0"]);
}

/// pnpm 11 prefers a version the tree has to a higher one only its lockfile holds,
/// and pnpm 10 takes the highest of both.
#[tokio::test]
async fn a_relock_can_bind_a_version_only_the_lockfile_holds() {
    let (name, jiti) = pkg("jiti", "1.0.0", &[], &[("esbuild", "0.27.0")]);
    let a: &[(&str, &str)] = &[("esbuild", "0.25.0"), ("vite", "8.0.0")];
    let before: &[(&str, &str)] = &[("tsx", "4.0.0"), ("vite", "8.0.0")];
    let beside_jiti: &[(&str, &str)] = &[("jiti", "1.0.0"), ("vite", "8.0.0")];
    let alone: &[(&str, &str)] = &[("vite", "8.0.0")];
    let (pnpm_11, pnpm_10) = (PeerHoisting::Pnpm11, PeerHoisting::Pnpm10);
    for (rules, after, bound) in [
        (pnpm_11, beside_jiti, "vite@8.0.0(esbuild@0.27.0)"),
        (pnpm_10, beside_jiti, "vite@8.0.0(esbuild@0.28.0)"),
        (pnpm_11, alone, "vite@8.0.0(esbuild@0.28.0)"),
        (pnpm_10, alone, "vite@8.0.0(esbuild@0.28.0)"),
    ] {
        let mut resolver = vite_and_esbuild().with_peer_hoisting(rules);
        resolver
            .cache
            .insert(RegistryPackage::configured(name.clone()), jiti.clone());
        let members_before = [("packages/a", a), ("packages/b", before)];
        let locked = members(&mut resolver, &members_before).await;

        let members_after = [("packages/a", a), ("packages/b", after)];
        let graph = relock(&mut resolver, &members_after, Some(locked)).await;

        assert_eq!(direct(&graph, "packages/b", "vite"), Some(bound));
    }
}

/// Neither locked version has a provider left, so each member takes the highest its
/// own range accepts, whichever member settles first.
#[tokio::test]
async fn a_version_taken_from_the_lockfile_for_one_member_does_not_decide_for_another() {
    for (first, second) in [("any", "old"), ("old", "any")] {
        let mut resolver = resolver([
            pkg("any", "1.0.0", &[("backend", "*")], &[]),
            pkg("old", "1.0.0", &[("backend", "^1.0.0")], &[]),
            (
                "backend".to_string(),
                make_packument("backend", &["1.0.0", "2.0.0"], "2.0.0"),
            ),
        ]);
        let both = |backend| [("any", "1.0.0"), ("backend", backend), ("old", "1.0.0")];
        let (on_1, on_2) = (both("1.0.0"), both("2.0.0"));
        let before = [("packages/c", &on_1[..]), ("packages/d", &on_2[..])];
        let locked = members(&mut resolver, &before).await;

        let after: &[(&str, &[(&str, &str)])] = &[
            ("packages/a", &[(first, "1.0.0")]),
            ("packages/b", &[(second, "1.0.0")]),
        ];
        let graph = relock(&mut resolver, after, Some(locked)).await;

        assert_eq!(copies(&graph, "any"), ["any@1.0.0(backend@2.0.0)"]);
        assert_eq!(copies(&graph, "old"), ["old@1.0.0(backend@1.0.0)"]);
    }
}

/// Another member binds `any` to 2, so its peer is missing here again, and `old`
/// beside it takes only 1. One version serves both: pnpm 11 takes the one in range
/// and pnpm 10 the highest there is.
#[tokio::test]
async fn a_relock_binds_one_version_for_every_range_a_member_declares() {
    let required =
        |name: &str, range: &str| (name.to_string(), required_peer(name, "backend", range));
    let packuments = [
        required("any", "*"),
        required("old", "^1.0.0"),
        (
            "backend".to_string(),
            make_packument("backend", &["1.0.0", "2.0.0"], "2.0.0"),
        ),
    ];
    let without: &[(&str, &str)] = &[("any", "1.0.0"), ("old", "1.0.0")];
    let on_1: &[(&str, &str)] = &[("any", "1.0.0"), ("backend", "1.0.0"), ("old", "1.0.0")];
    let on_2: &[(&str, &str)] = &[("any", "1.0.0"), ("backend", "2.0.0")];
    for (rules, version) in [
        (PeerHoisting::Pnpm11, "1.0.0"),
        (PeerHoisting::Pnpm10, "2.0.0"),
    ] {
        let mut resolver = resolver(packuments.clone()).with_peer_hoisting(rules);
        let before = [("packages/b", on_2), ("packages/c", on_1)];
        let locked = members(&mut resolver, &before).await;

        let after = [("packages/a", without), before[0], before[1]];
        let graph = relock(&mut resolver, &after, Some(locked)).await;

        for name in ["any", "old"] {
            assert_eq!(
                direct(&graph, "packages/a", name),
                Some(format!("{name}@1.0.0(backend@{version})").as_str())
            );
        }
    }
}

/// Another member depends on 2.0.0 itself, and `any` takes only that. pnpm 10 binds the
/// highest version to a range such as `^1.0.0`, but not to the one version an override names.
#[tokio::test]
async fn a_relock_keeps_the_one_version_that_a_peer_takes_for_pnpm_10() {
    let packuments = [
        ("any".to_string(), required_peer("any", "backend", "^2.0.0")),
        ("old".to_string(), required_peer("old", "backend", "^1.0.0")),
        (
            "backend".to_string(),
            make_packument("backend", &["1.0.0", "2.0.0"], "2.0.0"),
        ),
    ];
    let overrides = OverrideMap::from([("old>backend".to_string(), "1.0.0".to_string())]);
    let alone: &[(&str, &str)] = &[("old", "1.0.0")];
    let beside_any: &[(&str, &str)] = &[("any", "1.0.0"), ("old", "1.0.0")];
    for deps in [alone, beside_any] {
        let mut resolver = resolver(packuments.clone())
            .with_overrides(overrides.clone())
            .with_peer_hoisting(PeerHoisting::Pnpm10);
        let project = [
            ("packages/a", deps),
            ("packages/b", &[("backend", "2.0.0")]),
        ];
        let mut locked = None;
        for round in ["fresh", "relocked", "relocked again"] {
            let graph = relock(&mut resolver, &project, locked).await;
            let old = direct(&graph, "packages/a", "old");
            assert_eq!(old, Some("old@1.0.0(backend@1.0.0)"), "{round}, {deps:?}");
            locked = Some(graph);
        }
    }
}

/// The copy of `debug` without `color` gave way to the one beside it, so every copy the
/// lockfile holds binds the version out of range. `tool` was named before that.
#[tokio::test]
async fn a_relock_keeps_the_name_of_a_package_whose_dependency_gave_way() {
    let mut resolver = resolver([
        pkg("color", "1.0.0", &[], &[]),
        pkg("debug", "1.0.0", &[("color", "^2.0.0")], &[]),
        pkg("tool", "1.0.0", &[], &[("debug", "1.0.0")]),
    ]);
    let deps: &[(&str, &[(&str, &str)])] = &[
        ("packages/a", &[("tool", "1.0.0")]),
        ("packages/b", &[("color", "1.0.0"), ("debug", "1.0.0")]),
    ];
    let locked = members(&mut resolver, deps).await;
    let graph = relock(&mut resolver, deps, Some(locked.clone())).await;

    for (round, graph) in [("fresh", &locked), ("relocked", &graph)] {
        let debug = copies(graph, "debug");
        assert_eq!(debug, ["debug@1.0.0(color@1.0.0)"], "{round}");
        assert_eq!(copies(graph, "tool"), ["tool@1.0.0"], "{round}");
    }
}

/// pnpm 9 and 10 never hoist a peer named only in `peerDependenciesMeta`, so one the
/// lockfile recorded goes with the package that brought it.
#[tokio::test]
async fn a_relock_binds_a_meta_only_peer_from_the_path_alone() {
    let (name, mut debug) = pkg("debug", "4.0.0", &[("color", "*")], &[]);
    let meta = debug.versions.get_mut("4.0.0").unwrap();
    meta.peer_dependencies.clear();
    let packuments = [
        (name, debug),
        pkg("color", "8.0.0", &[], &[]),
        pkg(
            "core",
            "1.0.0",
            &[],
            &[("color", "8.0.0"), ("debug", "4.0.0")],
        ),
    ];
    for (rules, bound, colors) in [
        (PeerHoisting::Pnpm10, "debug@4.0.0", 0),
        (PeerHoisting::Pnpm11, "debug@4.0.0(color@8.0.0)", 1),
    ] {
        let mut resolver = resolver(packuments.clone()).with_peer_hoisting(rules);
        let before: &[(&str, &str)] = &[("core", "1.0.0"), ("debug", "4.0.0")];
        let locked = members(&mut resolver, &[("packages/a", before)]).await;
        assert_eq!(copies(&locked, "debug"), ["debug@4.0.0(color@8.0.0)"]);

        let after: &[(&str, &str)] = &[("debug", "4.0.0")];
        let graph = relock(&mut resolver, &[("packages/a", after)], Some(locked)).await;

        assert_eq!(copies(&graph, "debug"), [bound]);
        assert_eq!(copies(&graph, "color").len(), colors);
    }
}

/// pnpm 9 and 10 hoist `db` for `orm` alone, and `query` finds it there. The lockfile already
/// has one for `orm`, which is no reason to leave it out of the project.
#[tokio::test]
async fn a_relock_keeps_a_meta_only_peer_that_is_hoisted_for_another_package() {
    let (name, mut query) = pkg("query", "1.0.0", &[("db", "*")], &[]);
    let meta = query.versions.get_mut("1.0.0").unwrap();
    meta.peer_dependencies.clear();
    let packuments = [
        (name, query),
        pkg("orm", "1.0.0", &[("db", "^3.0.0")], &[]),
        pkg("db", "3.1.0", &[], &[]),
        pkg("added", "1.0.0", &[], &[]),
    ];
    let mut resolver = resolver(packuments).with_peer_hoisting(PeerHoisting::Pnpm10);
    let deps = [("orm", "1.0.0"), ("query", "1.0.0"), ("added", "1.0.0")];
    let project = |deps| [("packages/a", deps), ("packages/b", &[("db", "3.1.0")][..])];
    let fresh = members(&mut resolver, &project(&deps[..2])).await;
    let mut locked = fresh.clone();
    // What a lockfile read gives back.
    for package in locked.packages.values_mut() {
        package.meta_only_peers.clear();
    }
    let relocked = relock(&mut resolver, &project(&deps), Some(locked)).await;
    for (graph, round) in [(fresh, "fresh"), (relocked, "relocked")] {
        assert_eq!(copies(&graph, "orm"), ["orm@1.0.0(db@3.1.0)"], "{round}");
        assert_eq!(
            copies(&graph, "query"),
            ["query@1.0.0(db@3.1.0)"],
            "{round}"
        );
    }
}

/// Every project of a pnpm workspace sees what the root got for its own packages, `db` for
/// `orm` here. That goes for one out of range where nothing else is there, and for a package
/// that names `db` only in its meta field.
#[tokio::test]
async fn a_relock_keeps_a_peer_that_the_root_got_for_another_package() {
    let hoistings = [
        (PeerHoisting::Pnpm10, true),
        (PeerHoisting::Pnpm10, false),
        (PeerHoisting::EarlyPnpm11, false),
        (PeerHoisting::Pnpm11, false),
    ];
    for (hoisting, meta_only) in hoistings {
        let (name, mut query) = pkg("query", "1.0.0", &[("db", "^2.0.0")], &[]);
        if meta_only {
            let meta = query.versions.get_mut("1.0.0").unwrap();
            meta.peer_dependencies.clear();
        }
        let packuments = [
            (name, query),
            pkg("orm", "1.0.0", &[("db", "^3.0.0")], &[]),
            pkg("db", "3.1.0", &[], &[]),
            pkg("added", "1.0.0", &[], &[]),
        ];
        let mut resolver = resolver(packuments).with_peer_hoisting(hoisting);
        let root = [("orm", "1.0.0"), ("added", "1.0.0")];
        let project = |root| {
            [
                (".", root),
                ("packages/a", &[("query", "1.0.0")][..]),
                ("packages/b", &[("db", "3.1.0")][..]),
            ]
        };
        let fresh = members(&mut resolver, &project(&root[..1])).await;
        let mut locked = fresh.clone();
        // What a lockfile read gives back.
        for package in locked.packages.values_mut() {
            package.meta_only_peers.clear();
        }
        let relocked = relock(&mut resolver, &project(&root), Some(locked)).await;
        for (graph, round) in [(fresh, "fresh"), (relocked, "relocked")] {
            let case = format!("{round}, {hoisting:?}, {meta_only}");
            assert_eq!(copies(&graph, "orm"), ["orm@1.0.0(db@3.1.0)"], "{case}");
            assert_eq!(copies(&graph, "query"), ["query@1.0.0(db@3.1.0)"], "{case}");
        }
    }
}

/// `runner` is there for `config` alone, and `swc` in turn for `runner`. `bundler` finds that
/// where the range of `runner` alone counts. So is `linter`, which has a `swc` of its own.
#[tokio::test]
async fn a_relock_keeps_a_peer_that_a_hoisted_package_asks_for() {
    for (pnpm, asks_alone) in [
        ("9.6.0", false),
        ("9.7.0", true),
        ("10.34.10", true),
        ("11.0.0", true),
        ("11.29.1", true),
        ("12.0.0", false),
        ("12.30.1", false),
    ] {
        let peers = [("linter", "^1.0.0"), ("runner", "^1.0.0")];
        let packuments = [
            pkg("bundler", "1.0.0", &[("swc", "^9.0.0")], &[]),
            pkg("config", "1.0.0", &peers, &[]),
            pkg("linter", "1.0.0", &[], &[("swc", "1.0.0")]),
            pkg("runner", "1.0.0", &[("swc", "^1.0.0")], &[]),
            pkg("swc", "1.0.0", &[], &[]),
            pkg("added", "1.0.0", &[], &[]),
        ];
        let resolver = || resolver_of(pnpm, false, packuments.clone());
        let mut deps = vec![("bundler", "1.0.0"), ("config", "1.0.0")];
        let others = vec![("linter", "1.0.0"), ("runner", "1.0.0"), ("swc", "1.0.0")];
        let project = |deps: &Vec<_>| [("a", deps.clone()), ("b", others.clone())];
        let fresh = resolve(resolver(), &project(&deps), None).await;
        deps.push(("added", "1.0.0"));
        let relocked = resolve(resolver(), &project(&deps), Some(&fresh)).await;
        let expected = match asks_alone {
            true => "bundler@1.0.0(swc@1.0.0)",
            false => "bundler@1.0.0",
        };
        for (graph, round) in [(fresh, "fresh"), (relocked, "relocked")] {
            assert_eq!(copies(&graph, "bundler"), [expected], "{round}, {pnpm}");
        }
    }
}

/// `bundler` has a `css` of its own, and `style` for a peer. That is installed in the project,
/// so it finds the project's `css`, and in `packages/b` what the lockfile has.
#[tokio::test]
async fn a_relock_binds_a_hoisted_peer_beside_the_package_that_asks_for_it() {
    for hoisting in [
        PeerHoisting::Pnpm10,
        PeerHoisting::EarlyPnpm11,
        PeerHoisting::Pnpm11,
    ] {
        let css = make_packument("css", &["1.0.0", "2.0.0"], "2.0.0");
        let packuments = [
            pkg(
                "bundler",
                "1.0.0",
                &[("style", "^1.0.0")],
                &[("css", "2.0.0")],
            ),
            ("style".to_string(), required_peer("style", "css", "^1.0.0")),
            ("css".to_string(), css),
            pkg("added", "1.0.0", &[], &[]),
        ];
        let mut resolver = resolver(packuments).with_peer_hoisting(hoisting);
        let a = [("bundler", "1.0.0"), ("css", "1.0.0"), ("added", "1.0.0")];
        let project = |a| {
            [
                ("packages/a", a),
                ("packages/b", &[("bundler", "1.0.0")][..]),
                ("packages/c", &[("css", "1.0.0"), ("style", "1.0.0")][..]),
            ]
        };
        let fresh = members(&mut resolver, &project(&a[..2])).await;
        let relocked = relock(&mut resolver, &project(&a), Some(fresh.clone())).await;
        for (graph, round) in [(fresh, "fresh"), (relocked, "relocked")] {
            assert_eq!(
                copies(&graph, "bundler"),
                ["bundler@1.0.0(style@1.0.0(css@1.0.0))"],
                "{round}, {hoisting:?}"
            );
        }
    }
}

/// `sdk` is there for `kit` alone. Its `schema` has to be 1.0.0, and `kit` has 2.0.0 for
/// `convert`, which asks for 1.0.0 as well.
#[tokio::test]
async fn a_hoisted_peer_takes_no_parents_version_that_is_out_of_range() {
    for hoisting in [
        PeerHoisting::Pnpm10,
        PeerHoisting::EarlyPnpm11,
        PeerHoisting::Pnpm11,
    ] {
        let schema = make_packument("schema", &["1.0.0", "2.0.0"], "2.0.0");
        let packuments = [
            pkg(
                "kit",
                "1.0.0",
                &[("sdk", "^1.0.0")],
                &[("convert", "1.0.0"), ("schema", "2.0.0")],
            ),
            (
                "convert".to_string(),
                required_peer("convert", "schema", "1.0.0"),
            ),
            ("sdk".to_string(), required_peer("sdk", "schema", "1.0.0")),
            ("schema".to_string(), schema),
            pkg("added", "1.0.0", &[], &[]),
        ];
        let mut resolver = resolver(packuments).with_peer_hoisting(hoisting);
        let a = [("kit", "1.0.0"), ("added", "1.0.0")];
        let b = [("schema", "1.0.0"), ("sdk", "1.0.0")];
        let project = |a| [("packages/a", a), ("packages/b", &b[..])];
        let fresh = members(&mut resolver, &project(&a[..1])).await;
        let relocked = relock(&mut resolver, &project(&a), Some(fresh.clone())).await;
        for (graph, round) in [(fresh, "fresh"), (relocked, "relocked")] {
            let case = format!("{round}, {hoisting:?}");
            assert_eq!(copies(&graph, "sdk"), ["sdk@1.0.0(schema@1.0.0)"], "{case}");
            assert_eq!(
                copies(&graph, "convert"),
                ["convert@1.0.0(schema@2.0.0)"],
                "{case}"
            );
        }
    }
}

/// `schema` is there in a prerelease, which pnpm counts as in range for a peer.
#[tokio::test]
async fn a_hoisted_peer_takes_a_parents_prerelease() {
    for hoisting in [
        PeerHoisting::Pnpm10,
        PeerHoisting::EarlyPnpm11,
        PeerHoisting::Pnpm11,
    ] {
        let packuments = [
            pkg(
                "kit",
                "1.0.0",
                &[],
                &[("convert", "1.0.0"), ("schema", "2.0.0-beta.1")],
            ),
            pkg("convert", "1.0.0", &[("schema", "*")], &[]),
            pkg("sdk", "1.0.0", &[("schema", "^2.0.0")], &[]),
            pkg("schema", "2.0.0-beta.1", &[], &[]),
            pkg("added", "1.0.0", &[], &[]),
        ];
        let mut resolver = resolver(packuments).with_peer_hoisting(hoisting);
        let all = [("kit", "1.0.0"), ("sdk", "1.0.0"), ("added", "1.0.0")];
        let fresh = members(&mut resolver, &[("packages/a", &all[..2])]).await;
        let relocked = relock(&mut resolver, &[("packages/a", &all)], Some(fresh.clone())).await;
        for (graph, round) in [(fresh, "fresh"), (relocked, "relocked")] {
            assert_eq!(
                copies(&graph, "sdk"),
                ["sdk@1.0.0(schema@2.0.0-beta.1)"],
                "{round}, {hoisting:?}"
            );
        }
    }
}

/// `graph` as an older Nub wrote it, which bound the peer `backend` of `host` where the
/// package depends on it as well: for each member to a version of its own.
fn bound_by_an_older_nub(
    mut graph: LockfileGraph,
    range: &str,
    members: &[(&str, &str)],
) -> LockfileGraph {
    let mut host = graph.packages.remove("host@1.0.0").unwrap();
    let own = host.dependencies["backend"].clone();
    host.peer_dependencies
        .insert("backend".to_string(), range.to_string());
    host.peer_dependencies_meta.insert(
        "backend".to_string(),
        aube_lockfile::PeerDepMeta { optional: true },
    );
    for (member, version) in members {
        let key = format!("host@1.0.0(backend@{version})");
        let mut copy = host.clone();
        copy.dep_path = key.clone();
        for edges in [&mut copy.dependencies, &mut copy.optional_dependencies] {
            if let Some(edge) = edges.get_mut("backend") {
                *edge = (*version).to_string();
            }
        }
        graph.packages.insert(key.clone(), copy);
        let mut deps = graph.importers.get_mut(*member).unwrap().iter_mut();
        deps.find(|dep| dep.name == "host").unwrap().dep_path = key;
    }
    if members.iter().all(|(_, version)| *version != own) {
        graph.packages.remove(&format!("backend@{own}"));
    }
    graph
}

/// pnpm answers once for all members whether the peer takes the dependency's place, by
/// the first one, which has nothing in scope here.
#[tokio::test]
async fn a_relock_keeps_a_dependency_that_is_also_an_optional_peer() {
    let mut resolver = resolver([
        pkg(
            "host",
            "1.0.0",
            &[("backend", "^3.0.0")],
            &[("backend", "^1.0.0")],
        ),
        (
            "backend".to_string(),
            make_packument("backend", &["1.0.0", "2.0.0"], "2.0.0"),
        ),
    ]);
    let deps: &[(&str, &[(&str, &str)])] = &[
        ("packages/a", &[("host", "1.0.0")]),
        ("packages/b", &[("backend", "2.0.0"), ("host", "1.0.0")]),
    ];
    let fresh = members(&mut resolver, deps).await;
    let old = [("packages/a", "1.0.0"), ("packages/b", "2.0.0")];
    let old = bound_by_an_older_nub(fresh.clone(), "^3.0.0", &old);

    for locked in [None, Some(fresh), Some(old)] {
        let graph = relock(&mut resolver, deps, locked).await;

        assert_eq!(copies(&graph, "host"), ["host@1.0.0"]);
        assert_eq!(
            graph.packages["host@1.0.0"].dependencies["backend"],
            "1.0.0"
        );
    }
}

/// The peer's range takes only the version another member has. pnpm 11 keeps the
/// dependency, and pnpm 10 takes the peer in its place. A manifest that cannot be read
/// changes neither.
#[tokio::test]
async fn a_relock_keeps_a_dependency_an_optional_peer_of_the_same_name_would_replace() {
    let packuments = [
        pkg(
            "host",
            "1.0.0",
            &[("backend", "^2.0.0")],
            &[("backend", "^1.0.0")],
        ),
        (
            "backend".to_string(),
            make_packument("backend", &["1.0.0", "2.0.0"], "2.0.0"),
        ),
    ];
    let deps: &[(&str, &[(&str, &str)])] = &[
        ("packages/a", &[("host", "1.0.0")]),
        ("packages/b", &[("backend", "2.0.0")]),
    ];
    for (rules, expected) in [
        (PeerHoisting::Pnpm11, "host@1.0.0"),
        (PeerHoisting::Pnpm10, "host@1.0.0(backend@2.0.0)"),
    ] {
        let mut resolver = resolver(packuments.clone()).with_peer_hoisting(rules);
        let locked = members(&mut resolver, deps).await;
        assert_eq!(copies(&locked, "host"), [expected], "{rules:?}, fresh");

        let graph = relock(&mut resolver, deps, Some(locked.clone())).await;
        assert_eq!(copies(&graph, "host"), [expected], "{rules:?}");

        resolver.cache.remove(&RegistryPackage::configured("host"));
        let graph = relock(&mut resolver, deps, Some(locked)).await;
        assert_eq!(copies(&graph, "host"), [expected], "{rules:?}, no manifest");
    }
}

/// Where the only copy of `host` has `backend` from: a dependency of its own, or what
/// provides its peer.
fn backend_of(graph: &LockfileGraph) -> String {
    let copies = copies(graph, "host");
    let [key] = copies[..] else {
        return format!("more than one copy: {copies:?}");
    };
    let host = &graph.packages[key];
    let version = &host.dependencies["backend"];
    if key == "host@1.0.0" {
        assert!(host.optional_dependencies.is_empty(), "{key}");
        return format!("own {version}");
    }
    assert_eq!(key, format!("host@1.0.0(backend@{version})"));
    let optional = host.peer_dependencies_meta.contains_key("backend");
    assert_eq!(
        host.optional_dependencies.contains_key("backend"),
        optional,
        "{key}"
    );
    format!("peer {version}")
}

/// Measured with pnpm 10.34, 11.27 to 11.29, 12.0 and 12.30, npm 11 and Bun 1.4. Where
/// nothing provides an optional peer, pnpm 10 installs nothing, and Nub the dependency.
#[tokio::test]
async fn a_dependency_that_is_also_a_peer_goes_by_the_package_managers_rule() {
    type Deps<'a> = &'a [(&'a str, &'a str)];
    let host: Deps = &[("host", "1.0.0")];
    let project: Deps = &[("backend", "2.0.0"), ("host", "1.0.0")];
    let beside: Deps = &[("beside", "1.0.0")];
    let beside_project: Deps = &[("backend", "1.0.0"), ("beside", "1.0.0")];
    let above: Deps = &[("above", "1.0.0")];
    let above_and_host: Deps = &[("above", "1.0.0"), ("host", "1.0.0")];
    let asks_above: Deps = &[("above", "1.0.0"), ("asks", "1.0.0")];
    let asks_in: Deps = &[("asks", "1.0.0"), ("in", "1.0.0")];
    let another_peer: Deps = &[("host", "1.0.0"), ("needs", "1.0.0")];
    let other: Deps = &[("backend", "2.0.0")];
    use PeerHoisting::{Bun, Npm, Pnpm10, Pnpm11};

    let rows = [
        (true, true, Pnpm11, host, None, "own 1.1.0"),
        (true, true, Pnpm11, project, None, "peer 2.0.0"),
        (true, true, Pnpm11, beside, None, "own 1.1.0"),
        (true, true, Pnpm11, beside_project, None, "peer 2.0.0"),
        (true, true, Pnpm11, above, None, "peer 2.0.0"),
        (true, true, Pnpm11, above, Some(above), "peer 2.0.0"),
        (true, true, Pnpm11, above, Some(host), "own 1.1.0"),
        (true, true, Pnpm11, host, Some(above), "own 1.1.0"),
        (true, true, Pnpm11, above_and_host, None, "own 1.1.0"),
        (true, true, Pnpm11, asks_above, Some(above), "peer 2.0.0"),
        (true, true, Pnpm11, asks_in, Some(above), "own 1.1.0"),
        (true, true, Pnpm11, host, Some(other), "own 1.1.0"),
        (true, true, Pnpm11, another_peer, None, "own 1.1.0"),
        (true, true, Pnpm10, host, None, "own 1.1.0"),
        (true, true, Pnpm10, project, None, "peer 2.0.0"),
        (true, true, Pnpm10, beside, None, "peer 2.0.0"),
        (true, true, Pnpm10, host, Some(other), "peer 2.0.0"),
        (true, true, Pnpm10, another_peer, None, "peer 2.0.0"),
        (true, true, Pnpm10, host, Some(above), "peer 2.0.0"),
        (false, true, Pnpm11, host, None, "peer 2.0.0"),
        (false, true, Pnpm10, host, None, "peer 2.0.0"),
        (false, false, Pnpm11, host, None, "own 1.1.0"),
        (false, false, Pnpm11, project, None, "peer 2.0.0"),
        (false, false, Pnpm11, beside, None, "own 1.1.0"),
        (false, false, Pnpm11, above, None, "peer 2.0.0"),
        (false, false, Pnpm10, beside, None, "own 1.1.0"),
        (true, false, Pnpm10, beside, None, "own 1.1.0"),
        (true, true, Npm, project, None, "own 1.1.0"),
        (false, true, Npm, project, None, "own 1.1.0"),
        (false, true, Npm, beside_project, None, "own 1.0.0"),
        (true, true, Bun, project, None, "own 1.1.0"),
        (false, true, Bun, project, None, "own 1.1.0"),
    ];
    let start = |optional: bool, auto_install: bool, rules: PeerHoisting| {
        let mut package = pkg(
            "host",
            "1.0.0",
            &[("backend", "*")],
            &[("backend", "^1.0.0")],
        );
        if !optional {
            let meta = package.1.versions.get_mut("1.0.0").unwrap();
            meta.peer_dependencies_meta.clear();
        }
        let packuments = [
            package,
            pkg("beside", "1.0.0", &[], project),
            pkg("in", "1.0.0", &[], host),
            pkg("asks", "1.0.0", &[("host", "*")], &[]),
            pkg(
                "above",
                "1.0.0",
                &[],
                &[("backend", "2.0.0"), ("in", "1.0.0")],
            ),
            (
                "needs".to_string(),
                required_peer("needs", "backend", "^2.0.0"),
            ),
            (
                "backend".to_string(),
                make_packument("backend", &["1.0.0", "1.1.0", "2.0.0"], "2.0.0"),
            ),
        ];
        resolver(packuments)
            .with_auto_install_peers(auto_install)
            .with_peer_hoisting(rules)
    };
    let projects = |a: Deps<'static>, b: Option<Deps<'static>>| {
        let mut deps = vec![("packages/a", a)];
        deps.extend(b.map(|b| ("packages/b", b)));
        deps
    };
    let mut wrong = Vec::new();
    for (optional, auto_install, rules, a, b, expected) in rows {
        let mut resolver = start(optional, auto_install, rules);
        let deps = projects(a, b);
        let case = format!("{rules:?}, optional {optional}, auto-install {auto_install}, {deps:?}");

        let fresh = members(&mut resolver, &deps).await;
        assert_eq!(backend_of(&fresh), expected, "{case}");
        // An npm or Bun lockfile keeps the declarations that `relock` drops.
        if !rules.is_pnpm() {
            continue;
        }
        // The projects can have been any others before, and lost what provided the peer. An
        // older pnpm keeps what it recorded.
        let before = rows.iter().filter(|row| {
            let same = (row.0, row.1, row.2) == (optional, auto_install, rules);
            same && ((row.3, row.4) == (a, b) || rules != Pnpm10)
        });
        for (.., a, b, _) in before {
            let before = projects(a, *b);
            let locked = members(&mut resolver, &before).await;
            // A dependency takes the version that is locked, if there is one in range.
            let expected = match locked.packages.contains_key("backend@1.0.0") {
                true => expected.replace("own 1.1.0", "own 1.0.0"),
                false => expected.to_string(),
            };
            let found = backend_of(&relock(&mut resolver, &deps, Some(locked)).await);
            if found != expected {
                wrong.push(format!("{case}, after {before:?}: {found}, not {expected}"));
            }
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// With `auto-install-peers` off, pnpm binds a peer to what the project has anyway. A
/// version that is only left in the lockfile goes, and is kept with the setting on.
#[tokio::test]
async fn a_peer_that_is_not_installed_goes_with_its_provider() {
    let host = &[("host", "1.0.0")][..];
    let provided = &[("backend", "1.0.0"), ("host", "1.0.0")][..];
    let elsewhere = &[("holder", "1.0.0"), ("host", "1.0.0")][..];
    for (auto_install, after, expected) in [
        (false, host, None),
        (false, elsewhere, Some("backend@1.0.0")),
        (true, host, Some("backend@1.0.0")),
    ] {
        for (rules, optional) in [
            (PeerHoisting::Pnpm10, true),
            (PeerHoisting::Pnpm11, true),
            (PeerHoisting::Pnpm11, false),
        ] {
            let host = match optional {
                true => pkg("host", "1.0.0", &[("backend", "*")], &[]),
                false => ("host".into(), required_peer("host", "backend", "*")),
            };
            let backend = make_packument("backend", &["1.0.0", "2.0.0"], "2.0.0");
            let holder = pkg("holder", "1.0.0", &[], &[("backend", "1.0.0")]);
            let mut resolver = resolver([host, holder, ("backend".into(), backend)])
                .with_auto_install_peers(auto_install)
                .with_peer_hoisting(rules);
            let locked = members(&mut resolver, &[("packages/a", provided)]).await;
            let deps = [("packages/a", after)];
            let graph = relock(&mut resolver, &deps, Some(locked)).await;
            assert_eq!(
                copies(&graph, "backend").first().copied(),
                expected,
                "{rules:?}, optional {optional}, auto-install {auto_install}, {after:?}"
            );
        }
    }
}

/// The same where another project has the peer at another version, so that the lockfile has
/// two for it.
#[tokio::test]
async fn a_peer_that_is_not_installed_goes_to_the_version_that_is_left() {
    let with = |version| [("backend", version), ("host", "1.0.0")];
    for (rules, optional) in [
        (PeerHoisting::Pnpm10, true),
        (PeerHoisting::Pnpm10, false),
        (PeerHoisting::Pnpm11, true),
        (PeerHoisting::Pnpm11, false),
    ] {
        let host = match optional {
            true => pkg("host", "1.0.0", &[("backend", "*")], &[]),
            false => ("host".into(), required_peer("host", "backend", "*")),
        };
        let backend = make_packument("backend", &["1.0.0", "2.0.0"], "2.0.0");
        let mut resolver = resolver([host, ("backend".into(), backend)])
            .with_auto_install_peers(false)
            .with_peer_hoisting(rules);
        for (kept, changed) in [("packages/a", "packages/b"), ("packages/b", "packages/a")] {
            let left = (kept, &with("1.0.0")[..]);
            let locked = members(&mut resolver, &[left, (changed, &with("2.0.0"))]).await;
            let now = [left, (changed, &with("2.0.0")[1..])];
            let graph = relock(&mut resolver, &now, Some(locked)).await;

            let case = format!("{rules:?}, optional {optional}, {changed} changes");
            assert_eq!(copies(&graph, "backend"), ["backend@1.0.0"], "{case}");
            assert_eq!(
                copies(&graph, "host"),
                ["host@1.0.0(backend@1.0.0)"],
                "{case}"
            );
        }
    }
}

/// `fmt` has the peer as a dependency too, and the lockfile has the peer in its place for
/// each of the packages that bring it, as an older pnpm writes it.
#[tokio::test]
async fn a_peer_stays_when_another_package_that_brings_it_leaves() {
    let brings = |name, core| pkg(name, "1.0.0", &[], &[("core", core), ("fmt", "1.0.0")]);
    let range = &[("core", "^1.0.0")][..];
    let packuments = [
        pkg("fmt", "1.0.0", range, range),
        brings("ls", "1.0.0"),
        brings("conf", "1.2.0"),
        (
            "core".to_string(),
            make_packument("core", &["1.0.0", "1.2.0"], "1.2.0"),
        ),
    ];
    for (now, fmt) in [
        (&["conf"][..], "fmt@1.0.0(core@1.2.0)"),
        (&["ls"], "fmt@1.0.0(core@1.0.0)"),
        (&["fmt"], "fmt@1.0.0"),
    ] {
        let mut resolver = resolver(packuments.clone());
        // Another project that has both puts the peer in the dependency's place.
        let both = ("packages/a", &[("core", "1.2.0"), ("fmt", "1.0.0")][..]);
        let b = &[("conf", "1.0.0"), ("ls", "1.0.0")][..];
        let mut locked = members(&mut resolver, &[both, ("packages/b", b)]).await;
        locked.importers.remove("packages/a");
        assert_eq!(
            copies(&locked, "fmt"),
            ["fmt@1.0.0(core@1.0.0)", "fmt@1.0.0(core@1.2.0)"]
        );

        let now: Vec<_> = now.iter().map(|name| (*name, "1.0.0")).collect();
        let locked = Some(as_pnpm_locks(locked));
        let graph = relock(&mut resolver, &[("packages/b", &now)], locked).await;

        assert_eq!(copies(&graph, "fmt"), [fmt], "{now:?}");
        assert_eq!(copies(&graph, "core").len(), 1, "{now:?}");
    }
}

/// `inner` is new and `tool` can have it as a peer now. Only where it is hoisted for `tool`
/// does it miss a `backend` below 2, and pnpm has the one of `tool` by then.
#[tokio::test]
async fn a_hoisted_peers_own_range_doesnt_choose_the_version_beside_it() {
    let below_2 = |optional| match optional {
        true => pkg("inner", "1.0.0", &[("backend", "<2.0.0")], &[]),
        false => ("inner".into(), required_peer("inner", "backend", "<2.0.0")),
    };
    // Below a project's own dependencies Nub leaves no required peer out of range.
    for (rules, optional, inner) in [
        (PeerHoisting::Pnpm10, true, "2.0.0"),
        (PeerHoisting::Pnpm10, false, "2.0.0"),
        (PeerHoisting::Pnpm11, true, "2.0.0"),
        (PeerHoisting::Pnpm11, false, "1.0.0"),
    ] {
        let backend = make_packument("backend", &["1.0.0", "2.0.0"], "2.0.0");
        let mut resolver = resolver([
            pkg("tool", "1.0.0", &[("backend", "*"), ("inner", "*")], &[]),
            pkg("brings", "1.0.0", &[], &[("backend", "2.0.0")]),
            below_2(optional),
            ("backend".to_string(), backend),
        ])
        .with_peer_hoisting(rules);
        let a = ("packages/a", &[("tool", "1.0.0")][..]);
        let b = [
            ("backend", "1.0.0"),
            ("brings", "1.0.0"),
            ("inner", "1.0.0"),
        ];
        let locked = members(&mut resolver, &[a, ("packages/b", &b[..2])]).await;
        assert_eq!(copies(&locked, "tool"), ["tool@1.0.0(backend@2.0.0)"]);

        let graph = relock(&mut resolver, &[a, ("packages/b", &b)], Some(locked)).await;

        let tool = format!("tool@1.0.0(backend@2.0.0)(inner@1.0.0(backend@{inner}))");
        assert_eq!(
            copies(&graph, "tool"),
            [tool],
            "{rules:?}, optional {optional}"
        );
    }
}

/// The project of `tool` could get the new `backend` for it, but the lockfile has one.
#[tokio::test]
async fn a_peer_that_the_lockfile_has_is_not_hoisted_anew() {
    let backend = make_packument("backend", &["1.0.0", "2.0.0"], "2.0.0");
    let mut resolver = resolver([
        pkg("tool", "1.0.0", &[("backend", "*")], &[]),
        pkg("brings", "1.0.0", &[], &[("backend", "2.0.0")]),
        ("backend".to_string(), backend),
    ]);
    let a = ("packages/a", &[("tool", "1.0.0")][..]);
    let b = [("backend", "1.0.0"), ("brings", "1.0.0")];
    let locked = members(&mut resolver, &[a, ("packages/b", &b[..1])]).await;
    let graph = relock(&mut resolver, &[a, ("packages/b", &b)], Some(locked)).await;
    assert_eq!(copies(&graph, "tool"), ["tool@1.0.0(backend@1.0.0)"]);
}

/// Measured with pnpm 10.34 to 12.30. Those before 11.28 and 12.7 install nothing for an
/// optional peer whose link goes, and Nub the package's own dependency.
#[tokio::test]
async fn a_link_to_a_project_goes_with_the_project_that_depended_on_it() {
    let versions = ["1.0.0", "1.1.0", "3.0.0"];
    let member = PackageJson {
        name: Some("backend".to_string()),
        version: Some("2.0.0".to_string()),
        ..Default::default()
    };
    for (optional, own, auto_install, expected) in [
        (true, &[("backend", "^1.0.0")][..], true, Some("1.1.0")),
        (true, &[("backend", "^1.0.0")], false, Some("1.1.0")),
        (true, &[], true, None),
        (false, &[("backend", "^1.0.0")], true, Some("3.0.0")),
        (false, &[("backend", "^1.0.0")], false, Some("1.1.0")),
        (false, &[], true, Some("3.0.0")),
        (false, &[], false, None),
    ] {
        let mut host = pkg("host", "1.0.0", &[("backend", "*")], own);
        if !optional {
            let meta = host.1.versions.get_mut("1.0.0").unwrap();
            meta.peer_dependencies_meta.clear();
        }
        let backend = make_packument("backend", &versions, "3.0.0");
        let other = pkg("other", "1.0.0", &[], &[]);
        let mut resolver = resolver([host, other, ("backend".to_string(), backend)])
            .with_plain_ranges(aube_util::pkg::PlainRanges::Registry)
            .with_auto_install_peers(auto_install);
        let linked = &[("backend", "workspace:*"), ("host", "1.0.0")][..];
        let another = &[linked[0], linked[1], ("other", "1.0.0")][..];
        let without = &[("host", "1.0.0")][..];
        for (before, after, expected) in [
            (None, linked, Some("2.0.0")),
            (Some(linked), another, Some("2.0.0")),
            (None, without, expected),
            (Some(linked), without, expected),
        ] {
            let mut locked = None;
            for deps in before.into_iter().chain([after]) {
                let projects = [
                    (".".to_string(), PackageJson::default()),
                    ("packages/a".to_string(), manifest(deps)),
                    ("packages/backend".to_string(), member.clone()),
                ];
                let members = Members::new(&projects, ".");
                let graph = resolver.resolve_workspace(&projects, locked.as_ref(), &members);
                locked = Some(as_pnpm_locks(graph.await.expect("resolve failed")));
            }
            let graph = locked.unwrap();
            let host = direct(&graph, "packages/a", "host").unwrap();
            let edge = graph.packages[host].dependencies.get("backend");
            let found = edge.map(|edge| graph.edge_target("backend", edge).unwrap());
            let found = found.map(|key| graph.packages[&key].version.as_str());
            assert_eq!(
                found, expected,
                "optional {optional}, own {own:?}, auto-install {auto_install}, \
                 {before:?} to {after:?}"
            );
        }
    }
}

/// What the lockfile lists for the peer `backend` of `host`, and the version of it that
/// `host` has.
fn listed_backend(graph: &LockfileGraph) -> String {
    let host = graph.packages.values().find(|pkg| pkg.name == "host");
    let host = host.expect("host is installed");
    let listed = host.peer_dependencies.get("backend");
    let installed = host.dependencies.get("backend");
    let parts = [listed.map_or("none", String::as_str)].into_iter();
    let parts: Vec<&str> = parts.chain(installed.map(String::as_str)).collect();
    parts.join(", ")
}

/// pnpm overrides the peers of a package as it does its dependencies, and lists the range
/// it gave them. An alias or a tag is none: that decides what is installed. Measured with
/// pnpm 10.34, 11.27, 11.29 and 12.30.
#[tokio::test]
async fn an_override_of_a_peer_is_the_range_that_the_lockfile_lists() {
    let deps: &[(&str, &[(&str, &str)])] = &[("packages/a", &[("host", "1.0.0")])];
    for (kind, key, value, expected) in [
        ("required", "backend", "2.0.0", "2.0.0, 2.0.0"),
        ("required", "host>backend", "2.0.0", "2.0.0, 2.0.0"),
        ("required", "backend@^1", "~1.1.0", "~1.1.0, 1.1.0"),
        ("required", "backend@^3", "2.0.0", "^1.0.0, 1.1.0"),
        ("required", "backend", "latest", "^1.0.0, 2.0.0"),
        ("required", "backend", "npm:other@3.0.0", "^1.0.0, 3.0.0"),
        ("required", "backend", "-", "none"),
        ("optional", "backend", "2.0.0", "2.0.0"),
        ("optional", "host>backend", "2.0.0", "2.0.0"),
        ("optional", "backend", "npm:other@3.0.0", "^1.0.0"),
        ("optional", "backend", "-", "none"),
        ("named in the meta alone", "backend", "2.0.0", "*"),
        ("named in the meta alone", "backend", "-", "none"),
    ] {
        let mut host = pkg("host", "1.0.0", &[("backend", "^1.0.0")], &[]);
        let manifest = host.1.versions.get_mut("1.0.0").unwrap();
        match kind {
            "required" => manifest.peer_dependencies_meta.clear(),
            "optional" => {}
            _ => manifest.peer_dependencies.clear(),
        }
        let packuments = [
            host,
            (
                "backend".to_string(),
                make_packument("backend", &["1.0.0", "1.1.0", "2.0.0"], "2.0.0"),
            ),
            (
                "other".to_string(),
                make_packument("other", &["3.0.0"], "3.0.0"),
            ),
        ];
        let case = format!("{key}: {value}, {kind}");
        let overrides = OverrideMap::from([(key.to_string(), value.to_string())]);
        let mut plain = resolver(packuments.clone());
        let mut overriding = resolver(packuments.clone()).with_overrides(overrides.clone());

        let declared = members(&mut plain, deps).await;
        let fresh = members(&mut overriding, deps).await;
        assert_eq!(listed_backend(&fresh), expected, "{case}");
        let added = relock(&mut overriding, deps, Some(declared.clone())).await;
        assert_eq!(listed_backend(&added), expected, "{case}, added later");
        let again = relock(&mut overriding, deps, Some(fresh)).await;
        assert_eq!(listed_backend(&again), expected, "{case}, again");
        let taken_away = relock(&mut plain, deps, Some(again)).await;
        let declared = listed_backend(&declared);
        assert_eq!(listed_backend(&taken_away), declared, "{case}, taken away");

        // npm's lockfile lists what the package declares.
        let mut npm = resolver(packuments)
            .with_overrides(overrides)
            .with_peer_hoisting(PeerHoisting::Npm);
        let graph = members(&mut npm, deps).await;
        let listed = |backend: String| backend.split(',').next().unwrap().to_string();
        assert_eq!(
            listed(listed_backend(&graph)),
            listed(declared),
            "{case}, npm"
        );
    }
}

pub(super) fn required_peer(name: &str, peer: &str, range: &str) -> Packument {
    let mut packument = make_packument(name, &["1.0.0"], "1.0.0");
    packument
        .versions
        .get_mut("1.0.0")
        .unwrap()
        .peer_dependencies
        .insert(peer.to_string(), range.to_string());
    packument
}

/// pnpm binds what a project depends on, in range or not, and installs the peer for a
/// project that has none. Both share the one package, and either can reach it first.
#[tokio::test]
async fn a_projects_own_version_outranks_the_peer_installed_for_another() {
    let mut resolver = resolver([
        (
            "host".to_string(),
            required_peer("host", "backend", "^2.0.0"),
        ),
        pkg("wrap", "1.0.0", &[], &[("host", "1.0.0")]),
        (
            "backend".to_string(),
            make_packument("backend", &["1.0.0", "2.0.0"], "2.0.0"),
        ),
    ]);
    let with: &[(&str, &str)] = &[("backend", "1.0.0"), ("host", "1.0.0"), ("wrap", "1.0.0")];
    let without: &[(&str, &str)] = &[("host", "1.0.0"), ("wrap", "1.0.0")];
    for (a, b) in [(with, without), (without, with)] {
        let deps = [("packages/a", a), ("packages/b", b)];
        let locked = members(&mut resolver, &deps).await;
        let graph = relock(&mut resolver, &deps, Some(locked.clone())).await;

        for graph in [locked, graph] {
            for (importer, deps) in deps {
                let backend = if deps.len() == 3 { "1.0.0" } else { "2.0.0" };
                for name in ["host", "wrap"] {
                    let copy = format!("{name}@1.0.0(backend@{backend})");
                    assert_eq!(direct(&graph, importer, name), Some(&*copy));
                }
            }
        }
    }
}

/// Both projects have `backend@1.0.0` above `host`, but only one depends on it. The
/// other holds it for `first`, whose range excludes the one `host` needs.
#[tokio::test]
async fn a_version_held_for_another_peer_is_no_dependency_of_the_project() {
    let mut resolver = resolver([
        (
            "first".to_string(),
            required_peer("first", "backend", "^1.0.0"),
        ),
        (
            "host".to_string(),
            required_peer("host", "backend", "^2.0.0"),
        ),
        (
            "backend".to_string(),
            make_packument("backend", &["1.0.0", "2.0.0"], "2.0.0"),
        ),
    ]);
    let depends: &[(&str, &str)] = &[("backend", "1.0.0"), ("host", "1.0.0")];
    let holds: &[(&str, &str)] = &[("first", "1.0.0"), ("host", "1.0.0")];
    for (a, b) in [(depends, holds), (holds, depends)] {
        let deps = [("packages/a", a), ("packages/b", b)];
        let locked = members(&mut resolver, &deps).await;
        let graph = relock(&mut resolver, &deps, Some(locked.clone())).await;

        for (run, graph) in [("fresh", locked), ("relocked", graph)] {
            for (importer, deps) in deps {
                let backend = if deps == depends { "1.0.0" } else { "2.0.0" };
                let copy = format!("host@1.0.0(backend@{backend})");
                let bound = direct(&graph, importer, "host");
                assert_eq!(bound, Some(&*copy), "{run}, {importer} with {deps:?}");
            }
        }
    }
}

/// `wrap` and the `lib` below it peer on `backend` with ranges that exclude each other,
/// so a project that has none holds a version for each. Its `wrap` then has the key of
/// the one in a project that depends on `backend@2.0.0`, which leads to that alone.
#[tokio::test]
async fn a_shared_key_leads_to_the_version_it_names() {
    let mut wrap = required_peer("wrap", "backend", "^2.0.0");
    let meta = wrap.versions.get_mut("1.0.0").unwrap();
    meta.dependencies
        .insert("lib".to_string(), "1.0.0".to_string());
    let mut resolver = resolver([
        ("lib".to_string(), required_peer("lib", "backend", "^1.0.0")),
        ("wrap".to_string(), wrap),
        pkg("outer", "1.0.0", &[], &[("wrap", "1.0.0")]),
        (
            "backend".to_string(),
            make_packument("backend", &["1.0.0", "2.0.0"], "2.0.0"),
        ),
    ]);
    let none: &[(&str, &str)] = &[("outer", "1.0.0")];
    let one: &[(&str, &str)] = &[("backend", "1.0.0"), ("outer", "1.0.0")];
    let two: &[(&str, &str)] = &[("backend", "2.0.0"), ("outer", "1.0.0")];
    for deps in [[none, one, two], [two, one, none]] {
        let deps = [
            ("packages/a", deps[0]),
            ("packages/b", deps[1]),
            ("packages/c", deps[2]),
        ];
        let locked = members(&mut resolver, &deps).await;
        let graph = relock(&mut resolver, &deps, Some(locked.clone())).await;

        for (run, graph) in [("fresh", locked), ("relocked", graph)] {
            for (importer, deps) in deps {
                let backend = if deps == one { "1.0.0" } else { "2.0.0" };
                let mut key = direct(&graph, importer, "outer").unwrap().to_string();
                for (name, below) in [("outer", "wrap"), ("wrap", "lib"), ("lib", "backend")] {
                    let named = format!("{name}@1.0.0(backend@{backend})");
                    assert_eq!(key, named, "{run}, {importer} with {deps:?}");
                    key = format!("{below}@{}", graph.packages[&key].dependencies[below]);
                }
                assert_eq!(key, format!("backend@{backend}"), "{run}, {importer}");
            }
        }
    }
}

/// The package above `host` has the peer, out of range. pnpm binds that one and looks
/// for no other, so a registry without a version in range is no error.
#[tokio::test]
async fn a_peer_provided_on_every_path_is_not_installed() {
    let mut resolver = resolver([
        (
            "host".to_string(),
            required_peer("host", "backend", "^2.0.0"),
        ),
        pkg(
            "wrap",
            "1.0.0",
            &[],
            &[("backend", "1.0.0"), ("host", "1.0.0")],
        ),
        (
            "backend".to_string(),
            make_packument("backend", &["1.0.0"], "1.0.0"),
        ),
    ]);
    let graph = members(&mut resolver, &[("packages/a", &[("wrap", "1.0.0")])]).await;

    assert_eq!(copies(&graph, "host"), ["host@1.0.0(backend@1.0.0)"]);
}

/// npm keeps a required peer in range: the workspace root's version for the package that
/// accepts it, and a copy of its own for the one that doesn't. Bun takes the root's for
/// both.
#[tokio::test]
async fn npm_installs_a_missing_peer_the_root_holds_out_of_range() {
    let packuments = [
        ("old".to_string(), required_peer("old", "backend", "^1.0.0")),
        ("new".to_string(), required_peer("new", "backend", "^2.0.0")),
        (
            "backend".to_string(),
            make_packument("backend", &["1.0.0", "1.1.0", "2.0.0", "2.1.0"], "2.1.0"),
        ),
    ];
    for (rules, old) in [(PeerHoisting::Npm, "1.1.0"), (PeerHoisting::Bun, "2.0.0")] {
        let mut resolver = resolver(packuments.clone()).with_peer_hoisting(rules);
        let graph = members(
            &mut resolver,
            &[
                (".", &[("backend", "2.0.0")]),
                ("packages/a", &[("old", "1.0.0"), ("new", "1.0.0")]),
            ],
        )
        .await;
        for (name, version) in [("old", old), ("new", "2.0.0")] {
            let copy = format!("{name}@1.0.0(backend@{version})");
            assert_eq!(
                direct(&graph, "packages/a", name),
                Some(&*copy),
                "{rules:?}"
            );
        }
    }
}

fn optional_dependency(
    (name, mut packument): (String, Packument),
    dep: &str,
    range: &str,
) -> (String, Packument) {
    for meta in packument.versions.values_mut() {
        meta.optional_dependencies
            .insert(dep.to_string(), range.to_string());
    }
    (name, packument)
}

/// What the only copy of `name` depends on under `dep`.
fn edge<'g>(graph: &'g LockfileGraph, name: &str, dep: &str) -> &'g str {
    assert_eq!(copies(graph, name), [format!("{name}@1.0.0")]);
    &graph.packages[&format!("{name}@1.0.0")].optional_dependencies[dep]
}

/// pnpm keeps a package's own optional dependency beside any provider on its path, and
/// lists no peer of that name. Nub's lockfiles used to list one, and bind it.
#[tokio::test]
async fn an_optional_dependency_is_not_replaced_by_a_peer_of_the_same_name() {
    for (own, own_version, peer, other) in [
        ("^1.0.0", "1.0.0", "^2.0.0", "2.0.0"),
        ("^2.0.0", "2.0.0", "*", "1.0.0"),
    ] {
        let packuments = [
            optional_dependency(
                pkg("host", "1.0.0", &[("backend", peer)], &[]),
                "backend",
                own,
            ),
            (
                "backend".to_string(),
                make_packument("backend", &["1.0.0", "2.0.0"], "2.0.0"),
            ),
        ];
        let deps: &[(&str, &[(&str, &str)])] = &[
            ("packages/a", &[("host", "1.0.0")]),
            ("packages/b", &[("backend", other), ("host", "1.0.0")]),
        ];
        for rules in [PeerHoisting::Pnpm11, PeerHoisting::Pnpm10] {
            let mut resolver = resolver(packuments.clone()).with_peer_hoisting(rules);
            let fresh = members(&mut resolver, deps).await;
            assert_eq!(edge(&fresh, "host", "backend"), own_version, "{rules:?}");

            let old = [("packages/a", own_version), ("packages/b", other)];
            let old = bound_by_an_older_nub(fresh, peer, &old);
            let again = relock(&mut resolver, deps, Some(old)).await;
            assert_eq!(edge(&again, "host", "backend"), own_version, "{rules:?}");
        }
    }
}

/// Ignoring the dependency leaves the peer, which is bound for each member.
#[tokio::test]
async fn a_relock_binds_the_peer_of_an_ignored_optional_dependency() {
    let mut resolver = resolver([
        optional_dependency(
            pkg("host", "1.0.0", &[("backend", "*")], &[]),
            "backend",
            "^1.0.0",
        ),
        (
            "backend".to_string(),
            make_packument("backend", &["1.0.0", "2.0.0", "3.0.0"], "3.0.0"),
        ),
    ])
    .with_ignored_optional_dependencies(["backend".to_string()].into());
    let deps: &[(&str, &[(&str, &str)])] = &[
        ("packages/a", &[("backend", "2.0.0"), ("host", "1.0.0")]),
        ("packages/b", &[("backend", "3.0.0"), ("host", "1.0.0")]),
    ];
    let locked = members(&mut resolver, deps).await;
    let bound = ["host@1.0.0(backend@2.0.0)", "host@1.0.0(backend@3.0.0)"];
    assert_eq!(copies(&locked, "host"), bound);

    let graph = relock(&mut resolver, deps, Some(locked)).await;

    assert_eq!(copies(&graph, "host"), bound);
}

/// An older Nub could record a member's version where the package's own belongs.
#[tokio::test]
async fn a_relock_holds_a_packages_optional_dependency_to_its_range() {
    let packuments = [
        optional_dependency(
            pkg("host", "1.0.0", &[("backend", "*")], &[]),
            "backend",
            "^1.0.0",
        ),
        (
            "backend".to_string(),
            make_packument("backend", &["1.0.0", "2.0.0", "3.0.0"], "3.0.0"),
        ),
    ];
    let a: (&str, &[(&str, &str)]) = ("packages/a", &[("backend", "2.0.0"), ("host", "1.0.0")]);
    let b: &[(&str, &str)] = &[("backend", "3.0.0"), ("host", "1.0.0")];
    let mut resolver = resolver(packuments);
    let fresh = members(&mut resolver, &[a, ("packages/b", b)]).await;
    let old = [("packages/a", "2.0.0"), ("packages/b", "3.0.0")];
    let old = bound_by_an_older_nub(fresh, "*", &old);

    let deps = [a, ("packages/b", &[("host", "1.0.0")])];
    let graph = relock(&mut resolver, &deps, Some(old)).await;

    assert_eq!(edge(&graph, "host", "backend"), "1.0.0");
}

/// pnpm 11 has a member's own version take the place of a dependency the package also
/// lists as an optional peer. It records that version as an optional dependency, which a
/// relock takes for the peer in every member.
#[tokio::test]
async fn a_relock_binds_the_peer_that_took_the_place_of_a_dependency() {
    let mut resolver = resolver([
        pkg(
            "host",
            "1.0.0",
            &[("backend", "*")],
            &[("backend", "^1.0.0")],
        ),
        (
            "backend".to_string(),
            make_packument("backend", &["1.0.0", "2.0.0", "3.0.0"], "3.0.0"),
        ),
    ]);
    let a: (&str, &[(&str, &str)]) = ("packages/a", &[("backend", "2.0.0"), ("host", "1.0.0")]);
    let deps = [
        a,
        ("packages/b", &[("backend", "3.0.0"), ("host", "1.0.0")]),
    ];
    let locked = members(&mut resolver, &deps).await;
    let bound = ["host@1.0.0(backend@2.0.0)", "host@1.0.0(backend@3.0.0)"];
    assert_eq!(copies(&locked, "host"), bound);

    let deps = [a, ("packages/b", &[("host", "1.0.0")])];
    let graph = relock(&mut resolver, &deps, Some(locked)).await;

    assert_eq!(copies(&graph, "host"), ["host@1.0.0(backend@2.0.0)"]);
    let host = &graph.packages["host@1.0.0(backend@2.0.0)"];
    assert_eq!(host.optional_dependencies["backend"], "2.0.0");
}

/// Answers `bodies` by path and 404 for the rest, and keeps the paths asked for.
async fn registry(bodies: Vec<(&'static str, Vec<u8>)>) -> (String, Arc<Mutex<Vec<String>>>) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/", listener.local_addr().unwrap());
    let asked = Arc::new(Mutex::new(Vec::new()));
    let log = Arc::clone(&asked);
    tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            let mut request = [0_u8; 4096];
            let read = socket.read(&mut request).await.unwrap();
            let request = String::from_utf8_lossy(&request[..read]).into_owned();
            let path = request.split(' ').nth(1).unwrap().to_string();
            let found = bodies.iter().find(|(served, _)| *served == path);
            let status = if found.is_some() {
                "200 OK"
            } else {
                "404 Not Found"
            };
            let body = found.map_or(&b"{}"[..], |(_, body)| body);
            log.lock().unwrap().push(path);
            let head = format!(
                "HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                body.len()
            );
            socket.write_all(head.as_bytes()).await.unwrap();
            socket.write_all(body).await.unwrap();
        }
    });
    (url, asked)
}

/// Whether an edge is the peer or the package's own takes the package's manifest. That is
/// one small request, a larger one where the registry serves no single version, and no
/// wait where there is no registry, which leaves the edge a peer.
#[tokio::test]
async fn a_relock_reads_one_manifest_to_tell_a_peer_from_a_dependency() {
    let (name, host) = optional_dependency(
        pkg("host", "1.0.0", &[("backend", "^2.0.0")], &[]),
        "backend",
        "^1.0.0",
    );
    let backend = make_packument("backend", &["1.0.0", "2.0.0"], "2.0.0");
    let backend = ("backend".to_string(), backend);
    let deps: &[(&str, &[(&str, &str)])] = &[
        ("packages/a", &[("host", "1.0.0")]),
        ("packages/b", &[("backend", "2.0.0")]),
    ];
    let mut fresh = resolver([(name, host.clone()), backend.clone()]);
    let fresh = members(&mut fresh, deps).await;
    let old = bound_by_an_older_nub(fresh, "^2.0.0", &[("packages/a", "1.0.0")]);

    let one = serde_json::to_vec(&host.versions["1.0.0"]).unwrap();
    let all = serde_json::to_vec(&host).unwrap();
    let (with_versions, small) = registry(vec![("/host/1.0.0", one), ("/host", all.clone())]).await;
    let (without, large) = registry(vec![("/host", all)]).await;
    for (url, kept) in [
        (with_versions.as_str(), "host@1.0.0"),
        (without.as_str(), "host@1.0.0"),
        ("http://127.0.0.1:0", "host@1.0.0(backend@2.0.0)"),
    ] {
        let client = Arc::new(aube_registry::client::RegistryClient::new(url));
        let mut resolver = Resolver::new(client);
        cache(&mut resolver, [backend.clone()]);
        let relocked = relock(&mut resolver, deps, Some(old.clone()));
        let graph = tokio::time::timeout(std::time::Duration::from_secs(5), relocked)
            .await
            .expect("a registry that is not there holds nothing up");
        assert_eq!(copies(&graph, "host"), [kept], "{url}");
    }
    assert_eq!(*small.lock().unwrap(), ["/host/1.0.0"]);
    assert_eq!(*large.lock().unwrap(), ["/host/1.0.0", "/host"]);
}

/// An optional peer in range is bound again once its version has left the tree, and that takes
/// the manifest of its package. The server answers for none of the three before it has been
/// asked for all.
#[tokio::test]
async fn a_relock_reads_the_manifests_of_all_whose_peer_moves_at_once() {
    use super::version_choice_tests::resolver_of;

    let hosts = ["host", "other", "third"];
    let packuments = hosts.map(|name| pkg(name, "1.0.0", &[("backend", ">=1.0.0")], &[]));
    let backend = make_packument("backend", &["1.0.0", "2.0.0"], "2.0.0");
    let backend = ("backend".to_string(), backend);
    let asked = hosts.map(|name| (name, "1.0.0"));
    let served = packuments.clone().map(|(_, packument)| packument);
    let (url, _, server) = crate::tests::serve_together(&served, &[&hosts]).await;
    for pnpm in ["11.28.6", "12.30.1"] {
        let peers = |graph: &LockfileGraph| hosts.map(|name| copies(graph, name).join(" "));
        let bound = |version| hosts.map(|name| format!("{name}@1.0.0(backend@{version})"));

        let all = packuments.iter().cloned().chain([backend.clone()]);
        let before: &[(&str, &[(&str, &str)])] = &[
            ("packages/a", &asked),
            ("packages/b", &[("backend", "1.0.0")]),
        ];
        let old = members(&mut resolver_of(pnpm, false, all), before).await;
        assert_eq!(peers(&old), bound("1.0.0"), "pnpm {pnpm}");

        let mut resolver = resolver_of(pnpm, false, [backend.clone()]);
        resolver.client = Arc::new(RegistryClient::new(&url));
        let after: &[(&str, &[(&str, &str)])] = &[
            ("packages/a", &asked),
            ("packages/b", &[("backend", "2.0.0")]),
        ];
        let relocked = relock(&mut resolver, after, Some(old));
        let graph = tokio::time::timeout(std::time::Duration::from_secs(5), relocked)
            .await
            .expect("one manifest was asked for after the other");
        assert_eq!(peers(&graph), bound("2.0.0"), "pnpm {pnpm}");
    }
    server.abort();
}

/// What each `(project, package)` of `asked` has as `core` in a workspace whose own `core` is
/// at 2.0.0: the project itself, or that package of it.
async fn cores_in_a_workspace(
    rules: PeerHoisting,
    overrides: OverrideMap,
    projects: &[(&str, &str)],
    asked: &[(&str, &str)],
) -> Vec<String> {
    let core = make_packument("core", &["1.0.0", "1.1.0"], "1.1.0");
    let plugin = required_peer("plugin", "core", "^1.0.0");
    let packuments = [
        ("core".to_string(), core),
        ("plugin".to_string(), plugin),
        pkg("addon", "1.0.0", &[("core", "^1.0.0")], &[]),
    ];
    let core = ("packages/core", r#"{"name":"core","version":"2.0.0"}"#);
    let manifests: Vec<(String, PackageJson)> = (projects.iter().copied().chain([core]))
        .map(|(path, json)| (path.to_string(), serde_json::from_str(json).unwrap()))
        .collect();
    let members = Members::new(&manifests, ".");

    let mut resolver = resolver(packuments)
        .with_peer_hoisting(rules)
        .with_overrides(overrides);
    let mut locked: Option<LockfileGraph> = None;
    let mut last = None;
    // The second time from what the first one locked.
    for _ in 0..2 {
        let resolved = resolver.resolve_workspace(&manifests, locked.as_ref(), &members);
        let mut graph = resolved.await.unwrap();
        for (importer, deps) in &graph.importers {
            let names: BTreeSet<_> = deps.iter().map(|dep| &dep.name).collect();
            assert_eq!(names.len(), deps.len(), "{importer} of {projects:?}");
        }
        let answers: Vec<String> = asked
            .iter()
            .map(|(importer, package)| {
                let path = if package.is_empty() {
                    direct(&graph, importer, "core").map(str::to_string)
                } else {
                    let package = &graph.packages[direct(&graph, importer, package).unwrap()];
                    let tail = package.dependencies.get("core");
                    tail.map(|tail| dep_path_for("core", tail))
                };
                let Some(path) = path else {
                    return "none".to_string();
                };
                match graph.packages.get(&path) {
                    Some(core) if core.local_source.is_none() => core.version.clone(),
                    Some(_) => "project".to_string(),
                    // A project is no package where another one has it directly.
                    None => path.replace("core@2.0.0", "project"),
                }
            })
            .collect();
        if let Some(last) = last.replace(answers.clone()) {
            assert_eq!(answers, last, "{rules:?} {projects:?}");
        }
        graph.bun_lockfile_version = (rules == PeerHoisting::Bun).then_some(1);
        locked = Some(graph);
    }
    last.unwrap()
}

/// Bun gives a peer what the root has of that name, in range or not, and the root of a
/// workspace has each project. A dependency still goes by its range.
#[tokio::test]
async fn a_peer_in_a_bun_workspace_takes_the_project_of_its_name() {
    let none = r#"{}"#;
    let own = r#"{"peerDependencies":{"core":"^1.0.0"}}"#;
    let own_optional = r#"{"peerDependencies":{"core":"^1.0.0"},
        "peerDependenciesMeta":{"core":{"optional":true}}}"#;
    let tag = r#"{"peerDependencies":{"core":"latest"}}"#;
    let alias = r#"{"peerDependencies":{"core":"npm:other@^1.0.0"}}"#;
    let plugin = r#"{"dependencies":{"plugin":"1.0.0"}}"#;
    let addon = r#"{"dependencies":{"addon":"1.0.0"}}"#;
    let both = r#"{"dependencies":{"core":"^1.0.0","plugin":"1.0.0"}}"#;
    let old = r#"{"dependencies":{"core":"1.0.0"}}"#;
    let link = r#"{"devDependencies":{"core":"workspace:*"}}"#;
    let named = r#"{"name":"core","version":"1.0.0"}"#;
    let (bun, npm) = (PeerHoisting::Bun, PeerHoisting::Npm);
    for (rules, root, a, package, core) in [
        (bun, none, own, "", "project"),
        (bun, none, own_optional, "", "project"),
        (bun, none, tag, "", "project"),
        (bun, none, alias, "", "project"),
        (bun, none, plugin, "plugin", "project"),
        (bun, none, addon, "addon", "project"),
        (bun, named, own, "", "project"),
        (bun, named, plugin, "plugin", "project"),
        (bun, link, own, "", "project"),
        (bun, link, plugin, "plugin", "project"),
        (bun, old, own, "", "1.0.0"),
        (bun, old, own_optional, "", "none"),
        (bun, old, plugin, "plugin", "1.0.0"),
        (bun, none, both, "", "1.1.0"),
        (bun, none, both, "plugin", "1.1.0"),
        (npm, none, own, "", "1.1.0"),
        (npm, none, own_optional, "", "none"),
        (npm, none, plugin, "plugin", "1.1.0"),
        (npm, none, addon, "addon", "none"),
    ] {
        let projects = [(".", root), ("packages/a", a)];
        let asked = [("packages/a", package)];
        let found = cores_in_a_workspace(rules, OverrideMap::new(), &projects, &asked).await;
        assert_eq!(found, [core], "{rules:?}, root {root}, {a}");
    }

    // An override comes first, and the root's own peer goes by its range.
    let version = OverrideMap::from([("core".to_string(), "1.0.0".to_string())]);
    for (overrides, projects, core) in [
        (version, vec![(".", none), ("packages/a", own)], "1.0.0"),
        (OverrideMap::new(), vec![(".", own)], "1.1.0"),
        (OverrideMap::new(), vec![(".", own_optional)], "none"),
    ] {
        let asked = [(projects.last().unwrap().0, "")];
        let found = cores_in_a_workspace(bun, overrides, &projects, &asked).await;
        assert_eq!(found, [core], "{projects:?}");
    }
}
