//! What a project gets for a peer that only the workspace's root has, from a path. The
//! expectations are what pnpm 10.34, 11.29 and 12.30 install.

use super::optional_peer_tests::{manifest, pkg, required_peer};
use super::version_choice_tests::resolver_of;
use super::*;
use crate::tests::make_packument;
use aube_lockfile::{DepType, DirectDep, LocalSource, LockedPackage, LockfileGraph};
use aube_util::RootPathPeers::{Copy, FolderVersion, Version};

type Projects<'a> = &'a [(&'a str, &'a [(&'a str, &'a str)])];

/// A workspace on disk with `prov`, `packages/prov` and `packages/one/prov`, each of them
/// `dual` in the same version. The registry has 1.0.0 to 1.2.0 and 2.0.0 of it.
struct Workspace(tempfile::TempDir);

impl Workspace {
    fn with(version: Option<&str>) -> Self {
        let root = tempfile::tempdir().unwrap();
        for folder in ["prov", "packages/prov", "packages/one/prov"] {
            let version = version.map(|version| format!(r#","version":"{version}""#));
            let json = format!(r#"{{"name":"dual"{}}}"#, version.unwrap_or_default());
            std::fs::create_dir_all(root.path().join(folder)).unwrap();
            std::fs::write(root.path().join(folder).join("package.json"), json).unwrap();
        }
        Self(root)
    }

    fn resolver(&self, rule: RootPathPeers) -> Resolver {
        let versions = ["1.0.0", "1.1.0", "1.2.0", "2.0.0"];
        let wants = |name: &str| (name.to_string(), required_peer(name, "dual", "^1.0.0"));
        let pnpm = match rule {
            Copy => "11.17.0",
            Version => "11.29.1",
            FolderVersion => "12.30.1",
        };
        let registry = [
            (
                "dual".to_string(),
                make_packument("dual", &versions, "2.0.0"),
            ),
            wants("wants"),
            pkg("opt", "1.0.0", &[("dual", "^1.0.0")], &[]),
            pkg("deep", "1.0.0", &[], &[("wants", "1.0.0")]),
        ];
        resolver_of(pnpm, false, registry)
            .with_project_root(self.0.path().to_path_buf())
            .with_root_path_peers(rule)
    }
}

async fn lock(
    mut resolver: Resolver,
    projects: Projects<'_>,
    locked: Option<&LockfileGraph>,
) -> Result<LockfileGraph, Error> {
    let projects = projects.iter();
    let manifests: Vec<_> = projects
        .map(|(path, deps)| (path.to_string(), manifest(deps)))
        .collect();
    // pnpm's lockfile keeps no declarations beside a package's edges.
    let locked = locked.cloned().map(|mut graph| {
        for pkg in graph.packages.values_mut() {
            pkg.declared_dependencies.clear();
            pkg.declared_dependencies_known = false;
        }
        graph
    });
    resolver
        .resolve_workspace(
            &manifests,
            locked.as_ref(),
            &aube_workspace::Members::default(),
        )
        .await
}

/// The peer `dual` of each package that `project` depends on: a version or a path.
fn peers(graph: &LockfileGraph, project: &str) -> Vec<String> {
    let deps = graph.importers[project].iter();
    let packages = deps.filter_map(|dep| graph.packages.get(&dep.dep_path));
    let packages = packages.filter(|pkg| pkg.peer_dependencies.contains_key("dual"));
    let provided = packages.map(|pkg| {
        let Some(edge) = pkg.dependencies.get("dual") else {
            return "none".to_string();
        };
        let provider = &graph.packages[&format!("dual@{edge}")];
        let source = provider.local_source.as_ref();
        source.map_or_else(
            || edge.clone(),
            |source| source.specifier().replace(":./", ":"),
        )
    });
    provided.collect()
}

#[tokio::test]
async fn a_project_gets_the_version_of_what_the_root_has_from_a_path() {
    for (path, version, rule, want) in [
        ("file:./prov", Some("1.1.0"), Copy, "file:prov"),
        ("file:./prov", Some("1.1.0"), Version, "1.1.0"),
        ("file:./prov", Some("1.1.0"), FolderVersion, "1.1.0"),
        ("link:./prov", Some("1.1.0"), Copy, "link:prov"),
        ("link:./prov", Some("1.1.0"), FolderVersion, "1.1.0"),
        ("./prov", Some("1.1.0"), FolderVersion, "1.1.0"),
        // Whatever the peer's range is.
        ("file:./prov", Some("2.0.0"), FolderVersion, "2.0.0"),
        ("file:./prov", None, FolderVersion, "1.2.0"),
        // A project of the workspace is everyone's.
        (
            "link:./packages/prov",
            Some("1.1.0"),
            FolderVersion,
            "link:packages/prov",
        ),
        ("^1.0.0", Some("1.1.0"), FolderVersion, "1.2.0"),
    ] {
        let case = format!("{path} {version:?} {rule:?}");
        let workspace = Workspace::with(version);
        let root = [("dual", path)];
        let projects = [
            (".", &root[..]),
            ("packages/prov", &[]),
            ("packages/two", &[("wants", "1.0.0")]),
        ];
        let resolver = || workspace.resolver(rule);
        let graph = lock(resolver(), &projects, None).await.expect(&case);
        assert_eq!(peers(&graph, "packages/two"), [want], "{case}");

        // The next resolve keeps it, and corrects what an earlier Nub wrote.
        let copy = lock(workspace.resolver(Copy), &projects, None).await;
        let copy = copy.expect(&case);
        assert!(!lends_own_paths(&graph, rule), "{case}");
        let is_wrong = peers(&copy, "packages/two") != [want];
        assert_eq!(lends_own_paths(&copy, rule), is_wrong, "{case}");
        for locked in [&graph, &copy] {
            let graph = lock(resolver(), &projects, Some(locked)).await;
            assert_eq!(
                peers(&graph.expect(&case), "packages/two"),
                [want],
                "{case}"
            );
        }
    }
}

/// What another project has from the registry doesn't stand in for the folder's version,
/// unless only that is in the peer's range, nor for the folder.
#[tokio::test]
async fn the_folder_counts_beside_what_another_project_has() {
    for (version, others, rule, want) in [
        ("1.1.0", "1.2.0", FolderVersion, "1.1.0"),
        ("2.0.0", "1.2.0", FolderVersion, "1.2.0"),
        ("1.1.0", "1.1.0", Copy, "file:prov"),
    ] {
        let workspace = Workspace::with(Some(version));
        let projects = [
            (".", &[("dual", "file:./prov")][..]),
            ("packages/one", &[("dual", others)]),
            ("packages/two", &[("wants", "1.0.0")]),
        ];
        let graph = lock(workspace.resolver(rule), &projects, None).await;
        assert_eq!(peers(&graph.unwrap(), "packages/two"), [want], "{version}");
    }
}

/// The root's own packages get the root's copy, and so do those of a project that has the
/// same path. A folder of another project counts for nobody else.
#[tokio::test]
async fn a_path_provides_the_peer_in_the_project_that_declares_it() {
    let workspace = Workspace::with(Some("1.1.0"));
    let asks = ("wants", "1.0.0");
    let projects = [
        (".", &[("dual", "file:./prov"), asks][..]),
        ("packages/one", &[("dual", "file:./prov"), asks]),
        ("packages/two", &[asks]),
        ("packages/three", &[("deep", "1.0.0")]),
    ];
    let graph = lock(workspace.resolver(FolderVersion), &projects, None).await;
    let graph = graph.unwrap();
    assert!(!lends_own_paths(&graph, FolderVersion));
    assert_eq!(peers(&graph, "."), ["file:prov"]);
    assert_eq!(peers(&graph, "packages/one"), ["file:packages/one/prov"]);
    assert_eq!(peers(&graph, "packages/two"), ["1.1.0"]);
    let copies = graph
        .packages
        .keys()
        .filter(|key| key.starts_with("wants@"));
    assert_eq!(copies.count(), 3, "{:?}", graph.packages.keys());

    let shared = [projects[0], projects[2]];
    let graph = lock(workspace.resolver(Copy), &shared, None).await.unwrap();
    assert_eq!(peers(&graph, "packages/two"), ["file:prov"]);
    assert!(lends_own_paths(&graph, FolderVersion));

    let graph = lock(workspace.resolver(FolderVersion), &projects[1..3], None).await;
    assert_eq!(peers(&graph.unwrap(), "packages/two"), ["1.2.0"]);
}

/// A lockfile leaves such an optional peer out. pnpm's packages find the copy all the same,
/// the root's in its `node_modules` and another project's in `node_modules/.pnpm`, and an
/// install of Nub links it.
#[tokio::test]
async fn an_optional_peer_that_a_project_has_from_a_path_is_linked_and_not_locked() {
    let workspace = Workspace::with(Some("1.1.0"));
    let projects = [
        (".", &[("dual", "file:./prov")][..]),
        ("packages/one", &[("dual", "1.0.0")]),
        ("packages/two", &[("opt", "1.0.0")]),
    ];
    let same = [
        projects[0],
        ("packages/one", &[("dual", "1.1.0")]),
        projects[2],
    ];
    for (projects, rule, want, linked) in [
        (&projects[..], Copy, "file:prov", "file:prov"),
        (&same, Copy, "1.1.0", "1.1.0"),
        // What another project has from the registry provides it in the root's version only.
        (&projects, FolderVersion, "none", "file:prov"),
        (&same, FolderVersion, "1.1.0", "1.1.0"),
        (
            &[projects[0], projects[2]],
            FolderVersion,
            "none",
            "file:prov",
        ),
        // The root's `opt` has the peer, and doesn't stand in for the project's.
        (
            &[(".", &[projects[0].1, projects[2].1].concat()), projects[2]],
            FolderVersion,
            "none",
            "file:prov",
        ),
        (
            &[
                (".", &[]),
                ("packages/one", &[("dual", "file:./prov")]),
                projects[2],
            ],
            FolderVersion,
            "none",
            "file:packages/one/prov",
        ),
        // pnpm copies no `link:`, so nobody else finds it.
        (
            &[
                (".", &[]),
                ("packages/one", &[("dual", "link:./prov")]),
                projects[2],
            ],
            FolderVersion,
            "none",
            "none",
        ),
    ] {
        let graph = lock(workspace.resolver(rule), projects, None)
            .await
            .unwrap();
        assert_eq!(peers(&graph, "packages/two"), [want], "{rule:?}");
        let peers_to_link = DatabasePeers {
            extensions: &[],
            resolve_from_workspace_root: true,
            root_path_peers: rule,
            lockfile_per_project: false,
        };
        let graph = peers_to_link.link(graph, workspace.0.path());
        assert_eq!(peers(&graph, "packages/two"), [linked], "{rule:?}");
    }
}

/// npm's lockfile leads every project's `wants` to the one copy it placed. A conversion
/// keeps that where the project has the path itself.
#[test]
fn a_converted_lockfile_leaves_out_a_peer_that_only_another_project_has_from_a_path() {
    let source = LocalSource::Link("prov".into());
    let key = source.dep_path("dual");
    let direct = |name: &str, dep_path: &str| DirectDep {
        name: name.to_string(),
        dep_path: dep_path.to_string(),
        dep_type: DepType::Production,
        specifier: None,
    };
    let dual = LockedPackage {
        name: "dual".to_string(),
        version: "1.1.0".to_string(),
        dep_path: key.clone(),
        local_source: Some(source),
        ..Default::default()
    };
    let wants = LockedPackage {
        name: "wants".to_string(),
        version: "1.0.0".to_string(),
        dep_path: "wants@1.0.0".to_string(),
        dependencies: [("dual".to_string(), key["dual@".len()..].to_string())].into(),
        peer_dependencies: [("dual".to_string(), "^1.0.0".to_string())].into(),
        declared_dependencies_known: true,
        ..Default::default()
    };
    let both = vec![direct("dual", &key), direct("wants", "wants@1.0.0")];
    let graph = LockfileGraph {
        importers: [
            (".".to_string(), both.clone()),
            ("packages/one".to_string(), both),
            (
                "packages/two".to_string(),
                vec![direct("wants", "wants@1.0.0")],
            ),
        ]
        .into(),
        packages: [dual, wants].map(|pkg| (pkg.dep_path.clone(), pkg)).into(),
        ..Default::default()
    };
    for (rule, want) in [(Copy, "link:prov"), (FolderVersion, "none")] {
        let options = PeerContextOptions {
            root_path_peers: rule,
            ..Default::default()
        };
        let dir = std::path::Path::new(".");
        let graph = resolve_lockfile_peers(graph.clone(), dir, &options, false, &[], |_| {});
        assert_eq!(peers(&graph, "."), ["link:prov"], "{rule:?}");
        assert_eq!(peers(&graph, "packages/one"), ["link:prov"], "{rule:?}");
        assert_eq!(peers(&graph, "packages/two"), [want], "{rule:?}");
    }
}

#[tokio::test]
async fn a_path_of_the_root_counts_with_peers_that_are_not_installed() {
    let workspace = Workspace::with(Some("1.1.0"));
    let asks = ("packages/two", &[("wants", "1.0.0")][..]);
    for (root, want) in [("file:./prov", "1.1.0"), ("1.0.0", "1.0.0")] {
        let resolver = workspace.resolver(FolderVersion);
        let resolver = resolver.with_auto_install_peers(false);
        let graph = lock(resolver, &[(".", &[("dual", root)]), asks], None).await;
        assert_eq!(peers(&graph.unwrap(), "packages/two"), [want], "{root}");
    }
}

/// pnpm refuses no path that an override gives, since that is every project's.
#[tokio::test]
async fn a_path_from_an_override_provides_the_peer_everywhere() {
    let workspace = Workspace::with(Some("3.0.0"));
    let overrides = OverrideMap::from([("dual".to_string(), "file:./prov".to_string())]);
    let projects = [
        (".", &[("dual", "^1.0.0")][..]),
        ("packages/two", &[("wants", "1.0.0"), ("opt", "1.0.0")]),
    ];
    let resolver = workspace.resolver(FolderVersion).with_overrides(overrides);
    let graph = lock(resolver, &projects, None).await.unwrap();
    assert_eq!(peers(&graph, "packages/two"), ["file:prov", "file:prov"]);
}

/// pnpm 11 weighs an archive's version like any other that the lockfile holds.
#[test]
fn the_version_of_an_archive_counts_in_range_and_for_pnpm_11() {
    for (version, rule, want) in [
        ("1.1.0", Version, Some("1.1.0")),
        ("2.0.0", Version, None),
        ("1.1.0", FolderVersion, None),
    ] {
        let archive = LockedPackage {
            name: "dual".to_string(),
            version: version.to_string(),
            local_source: Some(LocalSource::Tarball("prov.tgz".into())),
            ..Default::default()
        };
        let own = crate::peer_context::OwnPath::of(&archive, |_| false).unwrap();
        assert_eq!(own.version_for("^1.0.0", rule), want, "{version} {rule:?}");
        // An optional peer takes a higher version of another project all the same.
        assert_eq!(own.range(), None, "{version} {rule:?}");
    }
}
