//! Which package a dependency on `inner` gets where another one is installed under that
//! name (`"inner": "npm:alt@1.0.0"`). The expectations are what pnpm 10.34, 11.29 and
//! 12.30, npm 11.20 and Bun 1.4 install.

use super::optional_peer_tests::{manifest, pkg, required_peer, resolver};
use super::*;
use crate::tests::make_packument;
use aube_lockfile::LockfileGraph;
use aube_manifest::PackageJson;
use aube_util::overrides::OverrideSelection;
use aube_workspace::Members;

type Projects<'a> = &'a [(&'a str, &'a [(&'a str, &'a str)])];

fn registry(rules: PeerHoisting, overrides: &[(&str, &str)]) -> Resolver {
    let versions = |name: &str, versions: &[&str]| {
        let latest = versions.last().unwrap();
        (name.to_string(), make_packument(name, versions, latest))
    };
    let overrides = overrides
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()));
    let selection = match rules {
        PeerHoisting::Npm => OverrideSelection::NPM,
        PeerHoisting::Bun => OverrideSelection::BUN,
        _ => OverrideSelection::CURRENT,
    };
    resolver([
        versions("inner", &["1.0.0", "1.1.0"]),
        versions("alt", &["1.0.0", "1.5.0"]),
        versions("third", &["1.0.0", "1.7.0"]),
        pkg("needs", "1.0.0", &[], &[("inner", "^1.0.0")]),
        pkg("aliases", "1.0.0", &[], &[("inner", "npm:alt@^1.0.0")]),
        pkg("takes", "1.0.0", &[("inner", "^1.0.0")], &[]),
        (
            "peers".to_string(),
            required_peer("peers", "inner", "^1.0.0"),
        ),
        pkg("has-needs", "1.0.0", &[], &[("needs", "1.0.0")]),
        pkg("has-aliases", "1.0.0", &[], &[("aliases", "1.0.0")]),
        pkg("has-peers", "1.0.0", &[], &[("peers", "1.0.0")]),
        pkg("states", "1.0.0", &[], &[("inner", "npm:inner@^1.0.0")]),
        pkg("has-states", "1.0.0", &[], &[("states", "1.0.0")]),
    ])
    .with_peer_hoisting(rules)
    .with_override_selection(selection)
    .with_overrides(overrides.collect())
}

/// Resolve `projects`, from what `locked` holds if there is a lockfile.
async fn resolve(
    rules: PeerHoisting,
    overrides: &[(&str, &str)],
    projects: Projects<'_>,
    locked: Option<&LockfileGraph>,
) -> LockfileGraph {
    let mut manifests: Vec<(String, PackageJson)> = vec![(".".to_string(), manifest(&[]))];
    for (path, deps) in projects {
        if *path == "." {
            manifests.clear();
        }
        manifests.push((path.to_string(), manifest(deps)));
    }
    // pnpm's lockfile keeps no declarations beside a package's edges, npm's no overrides.
    let locked = locked.cloned().map(|mut graph| {
        if rules == PeerHoisting::Npm {
            graph.overrides.clear();
        }
        for pkg in graph.packages.values_mut().filter(|_| rules.is_pnpm()) {
            pkg.declared_dependencies.clear();
            pkg.declared_dependencies_known = false;
        }
        graph
    });
    let mut graph = registry(rules, overrides)
        .resolve_workspace(&manifests, locked.as_ref(), &Members::default())
        .await
        .unwrap();
    // Only pnpm's lockfile has an override's value in place of the manifest's range.
    for (path, deps) in projects.iter().filter(|_| !rules.is_pnpm()) {
        for (name, range) in *deps {
            let mut rows = graph.importers.get_mut(*path).unwrap().iter_mut();
            let row = rows.find(|row| row.name == *name);
            row.unwrap().specifier = Some(range.to_string());
        }
    }
    graph
}

/// What `inner` is to each project that has it, and to each package a project has.
fn inner(graph: &LockfileGraph) -> String {
    let mut found = Vec::new();
    for (project, deps) in &graph.importers {
        for dep in deps {
            let target = match dep.name.as_str() {
                "inner" => Some(dep.dep_path.clone()),
                _ => graph.packages[&dep.dep_path]
                    .dependencies
                    .get("inner")
                    .and_then(|tail| graph.edge_target("inner", tail)),
            };
            let package = target.map_or("nothing".to_string(), |key| {
                let package = &graph.packages[&key];
                format!("{} {}", package.registry_name(), package.version)
            });
            let project = if project == "." { "" } else { project };
            let slash = if project.is_empty() { "" } else { "/" };
            found.push(format!("{project}{slash}{}: {package}", dep.name));
        }
    }
    found.sort();
    found.join(", ")
}

const ALIAS: (&str, &str) = ("inner", "npm:alt@1.0.0");
const NEEDS: (&str, &str) = ("needs", "1.0.0");
const ALIASES: (&str, &str) = ("aliases", "1.0.0");
const PEERS: (&str, &str) = ("peers", "1.0.0");
const TAKES: (&str, &str) = ("takes", "1.0.0");
const REAL: (&str, &str) = ("inner", "^1.0.0");

/// pnpm gives everybody the package they name. For npm a package is what its folder is
/// called. So it is for Bun when it has no lockfile yet, but not to a dependency that is an
/// alias itself. Below the projects' own dependencies Bun's answer can depend on which
/// response arrives first, and the table has one of the two.
#[tokio::test]
async fn a_dependency_gets_its_package_beside_an_alias_as_in_the_projects_manager() {
    let cases: &[(Projects, [&str; 3])] = &[
        (
            &[(".", &[ALIAS, NEEDS])],
            [
                "inner: alt 1.0.0, needs: inner 1.1.0",
                "inner: alt 1.0.0, needs: alt 1.0.0",
                "inner: alt 1.0.0, needs: alt 1.0.0",
            ],
        ),
        (
            &[(".", &[ALIASES, NEEDS])],
            [
                "aliases: alt 1.5.0, needs: inner 1.1.0",
                "aliases: alt 1.5.0, needs: alt 1.5.0",
                "aliases: alt 1.5.0, needs: alt 1.5.0",
            ],
        ),
        (
            &[("a", &[ALIAS]), ("b", &[NEEDS])],
            [
                "a/inner: alt 1.0.0, b/needs: inner 1.1.0",
                "a/inner: alt 1.0.0, b/needs: alt 1.0.0",
                "a/inner: alt 1.0.0, b/needs: alt 1.0.0",
            ],
        ),
        (
            &[("a", &[ALIAS]), ("b", &[REAL])],
            [
                "a/inner: alt 1.0.0, b/inner: inner 1.1.0",
                "a/inner: alt 1.0.0, b/inner: alt 1.0.0",
                "a/inner: alt 1.0.0, b/inner: alt 1.0.0",
            ],
        ),
        (
            &[("a", &[ALIASES]), ("b", &[REAL])],
            [
                "a/aliases: alt 1.5.0, b/inner: inner 1.1.0",
                "a/aliases: inner 1.1.0, b/inner: inner 1.1.0",
                "a/aliases: alt 1.5.0, b/inner: inner 1.1.0",
            ],
        ),
        (
            &[(".", &[ALIAS, PEERS])],
            ["inner: alt 1.0.0, peers: alt 1.0.0"; 3],
        ),
        (
            &[(".", &[ALIASES, PEERS])],
            [
                "aliases: alt 1.5.0, peers: inner 1.1.0",
                "aliases: alt 1.5.0, peers: inner 1.1.0",
                "aliases: alt 1.5.0, peers: alt 1.5.0",
            ],
        ),
        (
            &[("a", &[ALIAS, PEERS]), ("b", &[PEERS])],
            [
                "a/inner: alt 1.0.0, a/peers: alt 1.0.0, b/peers: inner 1.1.0",
                "a/inner: alt 1.0.0, a/peers: alt 1.0.0, b/peers: alt 1.0.0",
                "a/inner: alt 1.0.0, a/peers: alt 1.0.0, b/peers: alt 1.0.0",
            ],
        ),
        (
            &[(".", &[ALIASES, NEEDS, TAKES])],
            [
                "aliases: alt 1.5.0, needs: inner 1.1.0, takes: inner 1.1.0",
                "aliases: alt 1.5.0, needs: alt 1.5.0, takes: alt 1.5.0",
                "aliases: alt 1.5.0, needs: alt 1.5.0, takes: alt 1.5.0",
            ],
        ),
    ];
    for (projects, expected) in cases {
        let managers = [
            (PeerHoisting::Pnpm11, expected[0]),
            (PeerHoisting::Pnpm10, expected[0]),
            (PeerHoisting::Npm, expected[1]),
            (PeerHoisting::Bun, expected[2]),
        ];
        for (rules, expected) in managers {
            let case = format!("{projects:?} by {rules:?}");
            let fresh = resolve(rules, &[], projects, None).await;
            assert_eq!(inner(&fresh), expected, "{case}");
            let again = resolve(rules, &[], projects, Some(&fresh)).await;
            assert_eq!(inner(&again), expected, "{case}, from the lockfile");
        }
    }
}

/// Neither the alias's package nor its version holds for whoever names another package
/// once the project has changed.
#[tokio::test]
async fn an_alias_in_the_lockfile_holds_for_its_own_package_only() {
    let cases: &[(Projects, Projects, &str)] = &[
        (
            &[(".", &[ALIAS, NEEDS])],
            &[(".", &[NEEDS])],
            "needs: inner 1.1.0",
        ),
        (
            &[(".", &[ALIASES])],
            &[(".", &[NEEDS])],
            "needs: inner 1.1.0",
        ),
        (
            &[(".", &[ALIASES])],
            &[(".", &[ALIASES, NEEDS])],
            "aliases: alt 1.5.0, needs: inner 1.1.0",
        ),
        (
            &[(".", &[ALIAS, PEERS])],
            &[(".", &[PEERS])],
            "peers: inner 1.1.0",
        ),
        (
            &[(".", &[ALIAS, TAKES])],
            &[(".", &[TAKES])],
            "takes: nothing",
        ),
        (
            &[(".", &[ALIAS, NEEDS, TAKES])],
            &[(".", &[NEEDS, TAKES])],
            "needs: inner 1.1.0, takes: inner 1.1.0",
        ),
        (
            &[
                ("a", &[("inner", "1.0.0"), TAKES]),
                ("b", &[("inner", "1.1.0"), TAKES]),
                ("c", &[ALIASES]),
            ],
            &[("a", &[TAKES]), ("b", &[TAKES]), ("c", &[ALIASES])],
            "a/takes: inner 1.1.0, b/takes: inner 1.1.0, c/aliases: alt 1.5.0",
        ),
        (
            &[("a", &[("again", "npm:alt@1.0.0")])],
            &[
                ("a", &[("again", "npm:alt@1.0.0")]),
                ("b", &[("inner", "npm:alt@^1.0.0")]),
            ],
            "a/again: nothing, b/inner: alt 1.0.0",
        ),
        (&[(".", &[ALIAS])], &[(".", &[REAL])], "inner: inner 1.1.0"),
        (
            &[(".", &[("inner", "1.0.0")])],
            &[(".", &[("inner", "npm:alt@^1.0.0")])],
            "inner: alt 1.5.0",
        ),
        (
            &[(".", &[ALIAS])],
            &[(".", &[("inner", "npm:third@^1.0.0")])],
            "inner: third 1.7.0",
        ),
    ];
    for (before, after, expected) in cases {
        for rules in [PeerHoisting::Pnpm11, PeerHoisting::Pnpm10] {
            let locked = resolve(rules, &[], before, None).await;
            let graph = resolve(rules, &[], after, Some(&locked)).await;
            assert_eq!(
                inner(&graph),
                *expected,
                "{before:?}, then {after:?} by {rules:?}"
            );
        }
    }
    // npm keeps what is in the folder. Bun keeps what a dependency has, and one that is new
    // goes by an alias only if a project has it. What the project itself asks for is new in
    // both, though they would keep the alias's package.
    let cases: &[(Projects, Projects, [&str; 2])] = &[
        (
            &[(".", &[ALIASES])],
            &[(".", &[ALIASES, NEEDS])],
            [
                "aliases: alt 1.5.0, needs: alt 1.5.0",
                "aliases: alt 1.5.0, needs: inner 1.1.0",
            ],
        ),
        (
            &[(".", &[ALIASES])],
            &[(".", &[NEEDS])],
            ["needs: alt 1.5.0", "needs: inner 1.1.0"],
        ),
        (
            &[(".", &[ALIAS])],
            &[(".", &[REAL])],
            ["inner: inner 1.1.0"; 2],
        ),
        (
            &[(".", &[ALIAS])],
            &[(".", &[ALIAS, NEEDS])],
            ["inner: alt 1.0.0, needs: alt 1.0.0"; 2],
        ),
        (
            &[("a", &[ALIAS])],
            &[("a", &[ALIAS]), ("b", &[NEEDS])],
            ["a/inner: alt 1.0.0, b/needs: alt 1.0.0"; 2],
        ),
        (
            &[("a", &[ALIAS])],
            &[(".", &[REAL]), ("a", &[ALIAS])],
            ["a/inner: alt 1.0.0, inner: inner 1.1.0"; 2],
        ),
        (
            &[(".", &[NEEDS])],
            &[(".", &[ALIAS, NEEDS])],
            ["inner: alt 1.0.0, needs: inner 1.1.0"; 2],
        ),
        (
            &[("b", &[REAL])],
            &[("a", &[ALIAS]), ("b", &[REAL])],
            ["a/inner: alt 1.0.0, b/inner: inner 1.1.0"; 2],
        ),
    ];
    for (before, after, expected) in cases {
        for (rules, expected) in [PeerHoisting::Npm, PeerHoisting::Bun]
            .into_iter()
            .zip(expected)
        {
            let locked = resolve(rules, &[], before, None).await;
            let graph = resolve(rules, &[], after, Some(&locked)).await;
            assert_eq!(
                inner(&graph),
                *expected,
                "{before:?}, then {after:?} by {rules:?}"
            );
        }
    }
    // Bun keeps what is locked beside an alias of its version too, and for another range, as
    // long as it fits.
    let first = ("inner", "1.0.0");
    let cases: &[(Projects, Projects, &str)] = &[
        (
            &[(".", &[first, NEEDS])],
            &[(".", &[ALIAS, NEEDS])],
            "inner: alt 1.0.0, needs: inner 1.0.0",
        ),
        (
            &[("b", &[first])],
            &[("a", &[ALIAS]), ("b", &[REAL])],
            "a/inner: alt 1.0.0, b/inner: inner 1.0.0",
        ),
    ];
    for (before, after, expected) in cases {
        let locked = resolve(PeerHoisting::Bun, &[], before, None).await;
        let graph = resolve(PeerHoisting::Bun, &[], after, Some(&locked)).await;
        assert_eq!(inner(&graph), *expected, "{before:?}, then {after:?}");
    }
}

/// An override can turn a dependency into an alias or an alias into a plain dependency.
/// Taken away, it leaves neither its package nor its version behind.
#[tokio::test]
async fn an_alias_comes_and_goes_with_its_override() {
    let to_alias = [("inner", "npm:alt@1.0.0")];
    let to_plain = [("inner", "1.0.0")];
    let needs: Projects = &[(".", &[NEEDS])];
    let aliases: Projects = &[(".", &[ALIASES])];
    for (projects, overrides, without, with) in [
        (needs, to_alias, "needs: inner 1.1.0", "needs: alt 1.0.0"),
        (
            aliases,
            to_plain,
            "aliases: alt 1.5.0",
            "aliases: inner 1.0.0",
        ),
    ] {
        let rules = PeerHoisting::Pnpm11;
        let plain = resolve(rules, &[], projects, None).await;
        assert_eq!(inner(&plain), without);
        let overridden = resolve(rules, &overrides, projects, Some(&plain)).await;
        assert_eq!(inner(&overridden), with);
        let restored = resolve(rules, &[], projects, Some(&overridden)).await;
        assert_eq!(inner(&restored), without, "{overrides:?} taken away");
    }
}

/// An override changes what a project's own dependency is without a word in the manifest's
/// range. npm's lockfile has no overrides, so one that goes leaves its package behind.
#[tokio::test]
async fn a_projects_own_dependency_follows_its_override() {
    type Overrides = &'static [(&'static str, &'static str)];
    let to_alt: Overrides = &[("inner", "npm:alt@^1.0.0")];
    let to_third: Overrides = &[("inner", "npm:third@^1.0.0")];
    let own: Projects = &[(".", &[REAL])];
    let shared: Projects = &[("a", &[ALIAS]), ("b", &[REAL])];
    let as_it_was = "a/inner: alt 1.0.0, b/inner: alt 1.0.0";
    let cases: &[(Projects, Overrides, Overrides, [&str; 2])] = &[
        (own, &[], to_alt, ["inner: alt 1.5.0"; 2]),
        (own, to_alt, to_third, ["inner: third 1.7.0"; 2]),
        (own, to_alt, &[], ["inner: inner 1.1.0", "inner: alt 1.5.0"]),
        // The range is the same, and yet the override asks for `inner` itself. In npm it
        // goes for an alias of that name too.
        (
            shared,
            &[],
            &[("inner", "^1.0.0")],
            [
                "a/inner: alt 1.0.0, b/inner: inner 1.1.0",
                "a/inner: inner 1.1.0, b/inner: inner 1.1.0",
            ],
        ),
        // One that no range here meets.
        (shared, &[], &[("inner@^2.0.0", "2.0.0")], [as_it_was; 2]),
    ];
    for (projects, before, after, expected) in cases {
        let managers = [PeerHoisting::Bun, PeerHoisting::Npm];
        for (rules, expected) in managers.into_iter().zip(expected) {
            let case = format!("{projects:?}, {before:?}, then {after:?} by {rules:?}");
            let locked = resolve(rules, before, projects, None).await;
            let graph = resolve(rules, after, projects, Some(&locked)).await;
            assert_eq!(inner(&graph), *expected, "{case}");
        }
    }
}

/// Every package that is installed as `inner`.
fn installed(graph: &LockfileGraph) -> Vec<String> {
    let packages = graph.packages.values();
    let packages = packages.filter(|package| package.name == "inner");
    let packages = packages.map(|it| format!("{} {}", it.registry_name(), it.version));
    packages.collect()
}

/// npm goes by the folder, also for a package that has to be resolved again because a second
/// path brings an override to what is below it.
#[tokio::test]
async fn a_package_that_a_nested_override_reaches_stays_the_one_in_its_folder() {
    let has_needs = ("has-needs", "1.0.0");
    let has_aliases = ("has-aliases", "1.0.0");
    let overrides = [
        ("has-needs>**>third", "1.0.0"),
        ("has-aliases>**>third", "1.0.0"),
    ];
    let cases = [
        // `inner` has this version as well.
        ([ALIAS, has_needs], "alt 1.0.0"),
        ([ALIASES, has_needs], "alt 1.5.0"),
        ([REAL, has_aliases], "inner 1.1.0"),
    ];
    for (project, expected) in cases {
        let rules = PeerHoisting::Npm;
        let projects: Projects = &[(".", &project)];
        let fresh = resolve(rules, &overrides, projects, None).await;
        assert_eq!(installed(&fresh), [expected], "{project:?}");
        let first = resolve(rules, &overrides, &[(".", &project[..1])], None).await;
        for locked in [&fresh, &first] {
            let again = resolve(rules, &overrides, projects, Some(locked)).await;
            assert_eq!(
                installed(&again),
                [expected],
                "{project:?}, from a lockfile"
            );
        }
    }
}

/// An alias that the project has replaced, or the package it has replaced by one, is still in
/// the lockfile. A second path to what is in its place now doesn't bring it back.
#[tokio::test]
async fn a_package_that_the_project_has_replaced_does_not_come_back_from_the_lockfile() {
    let users = ["has-needs", "has-aliases", "has-states"];
    let overrides = [
        ("has-needs>**>third", "1.0.0"),
        ("has-aliases>**>third", "1.0.0"),
        ("has-states>**>third", "1.0.0"),
    ];
    let real = ("inner", "1.0.0");
    for (before, now, expected) in [(ALIAS, real, "inner 1.0.0"), (real, ALIAS, "alt 1.0.0")] {
        let rules = PeerHoisting::Npm;
        let locked = resolve(rules, &overrides, &[(".", &[before])], None).await;
        for user in users {
            let projects: Projects = &[(".", &[now, (user, "1.0.0")])];
            let graph = resolve(rules, &overrides, projects, Some(&locked)).await;
            assert_eq!(installed(&graph), [expected], "{now:?} with {user}");
        }
    }
}

/// An advisory on `alt` keeps other packages off the alias, and one on `inner` doesn't.
#[tokio::test]
async fn an_alias_is_held_to_the_advisories_of_its_own_package() {
    for user in ["needs", "has-peers"] {
        for (vulnerable, expected) in [
            ("alt", &["alt 1.0.0", "inner 1.1.0"][..]),
            ("inner", &["alt 1.0.0"]),
        ] {
            let ranges = [(vulnerable.to_string(), vec!["<=1.0.0".to_string()])];
            let mut resolver =
                registry(PeerHoisting::Npm, &[]).with_vulnerable_ranges(ranges.into());
            let projects = [("a", &[ALIAS]), ("b", &[(user, "1.0.0")])];
            let manifests = projects.map(|(path, deps)| (path.to_string(), manifest(deps)));
            let members = Members::default();
            let graph = resolver.resolve_workspace(&manifests, None, &members);
            let installed = installed(&graph.await.unwrap());
            assert_eq!(installed, expected, "{user}, {vulnerable}");
        }
    }
}
