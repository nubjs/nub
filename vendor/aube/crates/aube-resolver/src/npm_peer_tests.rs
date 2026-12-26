//! Which version a peer brings about in an npm project. Every expectation is what npm 11.21.3
//! and 12.2.3 install.

use super::optional_peer_tests::{manifest, pkg, required_peer, resolver};
use super::*;
use crate::tests::make_packument;
use aube_lockfile::LockfileGraph;
use aube_registry::Packument;
use aube_workspace::Members;
use std::collections::BTreeSet;

type Projects = &'static [(&'static str, &'static [(&'static str, &'static str)])];

const TO_12: (&str, &str) = ("to-1.2", "1.0.0");
const TO_13: (&str, &str) = ("to-1.3", "1.0.0");
const FROM_12: (&str, &str) = ("from-1.2", "1.0.0");
const WRAPS: (&str, &str) = ("wraps", "1.0.0");
const BOTH: (&str, &str) = ("both", "1.0.0");
const REFUSES: (&str, &str) = ("refuses", "1.0.0");

/// What the projects depend on, and who has which `host` then.
const FRESH: &[(&str, Projects, &str)] = &[
    (
        "the project takes it too",
        &[(".", &[("host", "^1.0.0"), TO_12])],
        ". 1.1.0, to-1.2 1.1.0",
    ),
    (
        "it takes the newest",
        &[(".", &[("host", "^1.0.0"), ("any", "1.0.0")])],
        ". 1.4.0, any 1.4.0",
    ),
    (
        "the project takes any",
        &[(".", &[("host", "*"), TO_12])],
        ". 1.1.0, to-1.2 1.1.0",
    ),
    (
        "the project asks for a tag",
        &[(".", &[("host", "latest"), TO_12])],
        ". 1.1.0, to-1.2 1.1.0",
    ),
    (
        "it is optional",
        &[(".", &[("host", "^1.0.0"), ("maybe", "1.0.0")])],
        ". 1.1.0, maybe 1.1.0",
    ),
    (
        "one of two is narrower",
        &[(".", &[("host", "^1.0.0"), TO_12, TO_13])],
        ". 1.1.0, to-1.2 1.1.0, to-1.3 1.1.0",
    ),
    (
        "two overlap",
        &[(".", &[("host", "^1.0.0"), FROM_12, TO_13])],
        ". 1.2.0, from-1.2 1.2.0, to-1.3 1.2.0",
    ),
    (
        "a package of the project has it",
        &[(".", &[("host", "^1.0.0"), WRAPS])],
        ". 1.1.0, to-1.2 1.1.0",
    ),
    (
        "a package has it, and the project takes no such version",
        &[(".", &[("host", "^1.3.0"), WRAPS])],
        ". 1.4.0, to-1.2 1.1.0",
    ),
    (
        "a package depends on both",
        &[(".", &[BOTH])],
        "both 1.1.0, to-1.2 1.1.0",
    ),
    (
        "a package depends on both, and the project takes no such version",
        &[(".", &[BOTH, ("host", "^1.3.0")])],
        ". 1.4.0, both 1.1.0, to-1.2 1.1.0",
    ),
    (
        "another project has it",
        &[("a", &[("host", "^1.0.0")]), ("b", &[TO_12])],
        "a 1.1.0, to-1.2 1.1.0",
    ),
    (
        "another project takes no such version",
        &[
            ("a", &[("host", "^1.0.0"), TO_12]),
            ("b", &[("host", "^1.3.0")]),
        ],
        "a 1.1.0, b 1.4.0, to-1.2 1.1.0",
    ),
    (
        "two that exclude each other are below packages",
        &[(
            ".",
            &[WRAPS, ("wraps-from-1.4", "1.0.0"), ("yields", "1.0.0")],
        )],
        "from-1.4 1.4.0, to-1.2 1.1.0, yields 1.1.0",
    ),
    (
        "a peer that nothing else brings has it",
        &[(".", &[("host", "^1.0.0"), ("plugs", "1.0.0")])],
        ". 1.1.0, to-1.2 1.1.0",
    ),
    // Below, what a package brings refuses the version that this package depends on, so npm
    // puts it at the root.
    (
        "nothing else has the package",
        &[(".", &[REFUSES])],
        "refuses 1.4.0, to-1.2 1.1.0",
    ),
    (
        "another package takes any version",
        &[(".", &[REFUSES, ("loose", "1.0.0")])],
        "loose 1.1.0, refuses 1.4.0, to-1.2 1.1.0",
    ),
    (
        "the root project has a version that suits",
        &[(".", &[REFUSES, ("host", "1.1.0")])],
        ". 1.1.0, refuses 1.4.0, to-1.2 1.1.0",
    ),
    (
        "the root project has a version that does not suit",
        &[(".", &[REFUSES, ("host", "^1.0.0")])],
        ". 1.4.0, refuses 1.4.0, to-1.2 1.4.0",
    ),
    (
        "a workspace project has a version that does not suit",
        &[("a", &[REFUSES, ("host", "^1.3.0")])],
        "a 1.4.0, refuses 1.4.0, to-1.2 1.1.0",
    ),
    (
        "it brings two that exclude each other",
        &[(".", &[("brings-two", "1.0.0")])],
        "brings-two 1.1.0, from-1.2 1.3.0, to-1.2 1.1.0",
    ),
    // Where npm stops with ERESOLVE.
    (
        "the project takes no such version",
        &[(".", &[("host", "^1.3.0"), TO_12])],
        ". 1.4.0, to-1.2 1.4.0",
    ),
    (
        "two exclude each other",
        &[(".", &[("host", "^1.0.0"), FROM_12, TO_12])],
        ". 1.4.0, from-1.2 1.4.0, to-1.2 1.4.0",
    ),
];

fn registry() -> Vec<(String, Packument)> {
    let versions = ["1.0.0", "1.1.0", "1.2.0", "1.3.0", "1.4.0", "2.0.0"];
    let host = (
        "host".to_string(),
        make_packument("host", &versions, "2.0.0"),
    );
    let peers = [
        ("to-1.2", "host", ">=1.0.0 <1.2.0"),
        ("to-1.3", "host", ">=1.0.0 <1.3.0"),
        ("from-1.2", "host", ">=1.2.0 <1.4.0"),
        ("from-1.4", "host", ">=1.4.0 <2.0.0"),
        ("any", "host", "*"),
        ("plugs", "to-1.2", "^1.0.0"),
    ];
    let peers =
        peers.map(|(name, peer, range)| (name.to_string(), required_peer(name, peer, range)));
    let others = [
        pkg("maybe", "1.0.0", &[("host", ">=1.0.0 <1.2.0")], &[]),
        pkg("plain", "1.0.0", &[], &[]),
        pkg("wraps", "1.0.0", &[], &[TO_12]),
        pkg("wraps-from-1.4", "1.0.0", &[], &[("from-1.4", "1.0.0")]),
        pkg("yields", "1.0.0", &[], &[("host", "^1.0.0")]),
        pkg("both", "1.0.0", &[], &[TO_12, ("host", "^1.0.0")]),
        pkg("refuses", "1.0.0", &[], &[TO_12, ("host", "^1.3.0")]),
        pkg("loose", "1.0.0", &[], &[("host", "*")]),
        pkg(
            "brings-two",
            "1.0.0",
            &[],
            &[FROM_12, TO_12, ("host", "^1.0.0")],
        ),
    ];
    [host].into_iter().chain(peers).chain(others).collect()
}

async fn install(resolver: Resolver, projects: Projects) -> LockfileGraph {
    let root = (".".to_string(), PackageJson::default());
    let has_root = projects.iter().any(|(path, _)| *path == ".");
    let projects = projects.iter();
    let projects = projects.map(|(path, asked)| (path.to_string(), manifest(asked)));
    let manifests: Vec<_> = (!has_root)
        .then_some(root)
        .into_iter()
        .chain(projects)
        .collect();
    let mut resolver = resolver.with_peer_hoisting(PeerHoisting::Npm);
    let members = Members::default();
    let graph = resolver.resolve_workspace(&manifests, None, &members);
    graph.await.expect("resolve failed")
}

/// Which `host` each project and each package has, as `<who> <version>`.
fn hosts(graph: &LockfileGraph) -> String {
    let rows = graph.importers.iter().flat_map(|(importer, rows)| {
        let rows = rows.iter().filter(|row| row.name == "host");
        rows.map(move |row| (&**importer, row.dep_path.trim_start_matches("host@")))
    });
    let packages = graph.packages.values();
    let packages = packages.filter_map(|it| Some((&*it.name, &**it.dependencies.get("host")?)));
    let hosts: BTreeSet<String> = (rows.chain(packages))
        .map(|(who, version)| format!("{who} {version}"))
        .collect();
    Vec::from_iter(hosts).join(", ")
}

#[tokio::test]
async fn a_peer_takes_part_in_picking_the_version_in_an_npm_project() {
    for (name, projects, expected) in FRESH {
        let graph = install(resolver(registry()), projects).await;
        assert_eq!(hosts(&graph), *expected, "{name}");
    }
}

#[tokio::test]
async fn a_peer_that_only_a_repair_adds_has_no_say_in_the_version() {
    let repair = PackageExtension {
        selector: "plain".to_string(),
        peer_dependencies: [("host".to_string(), "<1.2.0".to_string())].into(),
        ..Default::default()
    };
    let resolver = resolver(registry()).with_dependency_policy(DependencyPolicy {
        package_extensions: vec![repair],
        ..Default::default()
    });
    let projects: Projects = &[(".", &[("host", "^1.0.0"), ("plain", "1.0.0"), TO_13])];
    let hosts = hosts(&install(resolver, projects).await);
    assert!(hosts.starts_with(". 1.2.0"), "{hosts}");
}

#[tokio::test]
async fn an_audit_fix_does_not_go_back_for_a_peer() {
    let vulnerable = [("host".to_string(), vec!["<1.2.0".to_string()])];
    let resolver = resolver(registry()).with_vulnerable_ranges(vulnerable.into());
    let graph = install(resolver, &[(".", &[("host", "^1.0.0"), TO_12])]).await;
    assert_eq!(hosts(&graph), ". 1.4.0, to-1.2 1.4.0");
}
