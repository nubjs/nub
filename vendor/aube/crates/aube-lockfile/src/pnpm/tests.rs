use super::{
    dep_path::{parse_dep_path, version_to_dep_path},
    parse, parse_with_options,
    read::{check_version, parse_str},
    write,
};
use crate::{
    CatalogEntry, DepType, DirectDep, Error, GitSource, LocalSource, LockedPackage, LockfileGraph,
    ParseOptions,
};
use aube_manifest::PackageJson;
use aube_util::overrides::OverrideMap;
use std::collections::BTreeMap;
use std::path::Path;

#[test]
fn test_parse_dep_path_simple() {
    let (name, version) = parse_dep_path("lodash@4.17.21").unwrap();
    assert_eq!(name, "lodash");
    assert_eq!(version, "4.17.21");
}

#[test]
fn test_parse_dep_path_scoped() {
    let (name, version) = parse_dep_path("@babel/core@7.24.0").unwrap();
    assert_eq!(name, "@babel/core");
    assert_eq!(version, "7.24.0");
}

#[test]
fn test_parse_dep_path_scoped_nested() {
    let (name, version) = parse_dep_path("@types/node@20.11.0").unwrap();
    assert_eq!(name, "@types/node");
    assert_eq!(version, "20.11.0");
}

#[test]
fn test_parse_dep_path_with_leading_slash() {
    let (name, version) = parse_dep_path("/lodash@4.17.21").unwrap();
    assert_eq!(name, "lodash");
    assert_eq!(version, "4.17.21");
}

#[test]
fn test_parse_dep_path_with_peer_suffix() {
    let (name, version) = parse_dep_path("foo@1.0.0(react@18.0.0)").unwrap();
    assert_eq!(name, "foo");
    assert_eq!(version, "1.0.0");
}

#[test]
fn test_parse_dep_path_with_multiple_peer_suffixes() {
    let (name, version) = parse_dep_path("foo@2.0.0(react@18.0.0)(react-dom@18.0.0)").unwrap();
    assert_eq!(name, "foo");
    assert_eq!(version, "2.0.0");
}

#[test]
fn test_parse_dep_path_prerelease() {
    let (name, version) = parse_dep_path("foo@1.0.0-beta.1").unwrap();
    assert_eq!(name, "foo");
    assert_eq!(version, "1.0.0-beta.1");
}

#[test]
fn test_parse_dep_path_no_at() {
    assert!(parse_dep_path("invalid").is_none());
}

#[test]
fn test_version_to_dep_path() {
    assert_eq!(version_to_dep_path("foo", "1.0.0"), "foo@1.0.0");
    assert_eq!(
        version_to_dep_path("@scope/pkg", "2.0.0"),
        "@scope/pkg@2.0.0"
    );
}

#[test]
fn test_parse_fixture_lockfile() {
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/basic/pnpm-lock.yaml");
    if !fixture.exists() {
        return;
    }

    let graph = parse(&fixture).unwrap();

    // Check importers
    let root_deps = graph.importers.get(".").unwrap();
    assert_eq!(root_deps.len(), 2);
    assert!(root_deps.iter().any(|d| d.name == "is-odd"));
    assert!(root_deps.iter().any(|d| d.name == "is-even"));

    // Check packages
    assert_eq!(graph.packages.len(), 7);
    assert!(graph.packages.contains_key("is-odd@3.0.1"));
    assert!(graph.packages.contains_key("is-even@1.0.0"));
    assert!(graph.packages.contains_key("is-buffer@1.1.6"));

    // Check dependencies in snapshots
    let is_odd = graph.packages.get("is-odd@3.0.1").unwrap();
    assert_eq!(is_odd.dependencies.get("is-number").unwrap(), "6.0.0");

    let is_even = graph.packages.get("is-even@1.0.0").unwrap();
    assert_eq!(is_even.dependencies.get("is-odd").unwrap(), "0.1.2");

    // Check integrity hashes exist
    assert!(is_odd.integrity.is_some());
}

#[test]
fn test_parse_fixture_dep_types() {
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/basic/pnpm-lock.yaml");
    if !fixture.exists() {
        return;
    }

    let graph = parse(&fixture).unwrap();
    let root_deps = graph.importers.get(".").unwrap();

    // Both deps in basic fixture are production deps
    for dep in root_deps {
        assert_eq!(dep.dep_type, DepType::Production);
    }
}

#[test]
fn test_parse_fixture_transitive_chain() {
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/basic/pnpm-lock.yaml");
    if !fixture.exists() {
        return;
    }

    let graph = parse(&fixture).unwrap();

    // is-odd@3.0.1 -> is-number@6.0.0 (no further deps)
    let is_odd = graph.packages.get("is-odd@3.0.1").unwrap();
    assert_eq!(is_odd.dependencies.len(), 1);
    let is_number_6 = graph.packages.get("is-number@6.0.0").unwrap();
    assert!(is_number_6.dependencies.is_empty());

    // is-even@1.0.0 -> is-odd@0.1.2 -> is-number@3.0.0 -> kind-of@3.2.2 -> is-buffer@1.1.6
    let is_even = graph.packages.get("is-even@1.0.0").unwrap();
    assert_eq!(is_even.dependencies.get("is-odd").unwrap(), "0.1.2");

    let is_odd_old = graph.packages.get("is-odd@0.1.2").unwrap();
    assert_eq!(is_odd_old.dependencies.get("is-number").unwrap(), "3.0.0");

    let is_number_3 = graph.packages.get("is-number@3.0.0").unwrap();
    assert_eq!(is_number_3.dependencies.get("kind-of").unwrap(), "3.2.2");

    let kind_of = graph.packages.get("kind-of@3.2.2").unwrap();
    assert_eq!(kind_of.dependencies.get("is-buffer").unwrap(), "1.1.6");
}

#[test]
fn parse_normalizes_empty_root_importer_key() {
    // Some pnpm v9 lockfiles in the wild (e.g. npmx.dev) write the
    // root importer as `''` (empty key) rather than `'.'`. Both
    // mean "workspace root" — we must normalize so the linker's
    // `importers.get(".")` lookup still hits.
    let dir = tempfile::tempdir().unwrap();
    let lockfile_path = dir.path().join("pnpm-lock.yaml");
    std::fs::write(
        &lockfile_path,
        r#"
lockfileVersion: '9.0'

importers:
  '':
    dependencies:
      host:
        specifier: 1.0.0
        version: 1.0.0

packages:
  host@1.0.0:
    resolution: {integrity: sha512-host}

snapshots:
  host@1.0.0: {}
"#,
    )
    .unwrap();

    let graph = parse(&lockfile_path).unwrap();
    let root = graph
        .importers
        .get(".")
        .expect("empty-string importer should normalize to `.`");
    assert_eq!(root.len(), 1);
    assert_eq!(root[0].name, "host");
    assert!(!graph.importers.contains_key(""));
}

#[test]
fn parse_handles_both_empty_and_dot_root_importer_keys() {
    // Degenerate case pnpm itself never emits: a lockfile with
    // *both* `''` and `'.'` as separate YAML keys for root. The
    // BTreeMap visits `''` first; without the collision guard
    // the real `'.'` entry silently overwrites the normalized
    // empty-key entry and its deps disappear. First-key wins is
    // arbitrary but deterministic; the important behavior is
    // that no deps get silently dropped on the floor.
    let dir = tempfile::tempdir().unwrap();
    let lockfile_path = dir.path().join("pnpm-lock.yaml");
    std::fs::write(
        &lockfile_path,
        r#"
lockfileVersion: '9.0'

importers:
  '':
    dependencies:
      from-empty:
        specifier: 1.0.0
        version: 1.0.0
  '.':
    dependencies:
      from-dot:
        specifier: 1.0.0
        version: 1.0.0

packages:
  from-empty@1.0.0:
    resolution: {integrity: sha512-empty}
  from-dot@1.0.0:
    resolution: {integrity: sha512-dot}

snapshots:
  from-empty@1.0.0: {}
  from-dot@1.0.0: {}
"#,
    )
    .unwrap();

    let graph = parse(&lockfile_path).unwrap();
    let root = graph.importers.get(".").expect("`.` importer present");
    let names: Vec<&str> = root.iter().map(|d| d.name.as_str()).collect();
    // The empty-key entry is visited first and wins; the `.`
    // entry's deps are ignored (rather than silently clobbering).
    assert_eq!(names, vec!["from-empty"]);
    assert!(!graph.importers.contains_key(""));
}

#[test]
fn parse_snapshot_optional_dependencies_as_edges() {
    let dir = tempfile::tempdir().unwrap();
    let lockfile_path = dir.path().join("pnpm-lock.yaml");
    std::fs::write(
        &lockfile_path,
        r#"
lockfileVersion: '9.0'

importers:
  .:
    dependencies:
      host:
        specifier: 1.0.0
        version: 1.0.0

packages:
  host@1.0.0:
    resolution: {integrity: sha512-host}

  native@1.0.0:
    resolution: {integrity: sha512-native}
    cpu: [arm64]
    os: [darwin]

snapshots:
  host@1.0.0:
    optionalDependencies:
      native: 1.0.0

  native@1.0.0: {}
"#,
    )
    .unwrap();

    let graph = parse(&lockfile_path).unwrap();
    let host = graph.packages.get("host@1.0.0").unwrap();
    assert_eq!(host.dependencies.get("native").unwrap(), "1.0.0");
    assert_eq!(host.optional_dependencies.get("native").unwrap(), "1.0.0");
}

/// A snapshot whose key names a peer it declares but whose `dependencies`
/// omit it (written by nub before #937 was fixed) gets the edge back on
/// read, so a plain install against that lockfile links the peer.
#[test]
fn parse_links_a_declared_peer_named_only_in_the_key() {
    let dir = tempfile::tempdir().unwrap();
    let lockfile_path = dir.path().join("pnpm-lock.yaml");
    std::fs::write(
        &lockfile_path,
        r#"
lockfileVersion: '9.0'

importers:
  .:
    dependencies:
      '@s/node-core':
        specifier: 1.0.0
        version: 1.0.0(@o/core@2.0.0(@o/api@1.0.0))

packages:
  '@o/api@1.0.0':
    resolution: {integrity: sha512-api}

  '@o/core@2.0.0':
    resolution: {integrity: sha512-core}
    peerDependencies:
      '@o/api': '*'

  '@s/node-core@1.0.0':
    resolution: {integrity: sha512-nodecore}
    peerDependencies:
      '@o/core': ^2.0.0
      unrelated: '*'
    peerDependenciesMeta:
      '@o/core':
        optional: true
      unrelated:
        optional: true

snapshots:
  '@o/api@1.0.0': {}

  '@o/core@2.0.0(@o/api@1.0.0)':
    dependencies:
      '@o/api': 1.0.0

  '@s/node-core@1.0.0(@o/core@2.0.0(@o/api@1.0.0))': {}
"#,
    )
    .unwrap();

    let graph = parse(&lockfile_path).unwrap();
    let node_core = graph
        .packages
        .get("@s/node-core@1.0.0(@o/core@2.0.0(@o/api@1.0.0))")
        .unwrap();
    assert_eq!(
        node_core.dependencies.get("@o/core").map(String::as_str),
        Some("2.0.0(@o/api@1.0.0)")
    );
    assert!(
        !node_core.dependencies.contains_key("unrelated"),
        "a declared peer the key does not name stays unlinked"
    );
}

/// pnpm copies `os`, `cpu` and `libc` from a package as declared, so
/// `os: linux` stays a string and napi-rs's `libc: [null]` is kept; a
/// rewrite writes them back that way, while platform checks read the string
/// entries.
#[test]
fn package_platform_fields_keep_their_declared_shape_through_a_rewrite() {
    let dir = tempfile::tempdir().unwrap();
    let lockfile_path = dir.path().join("pnpm-lock.yaml");
    std::fs::write(
        &lockfile_path,
        r#"
lockfileVersion: '9.0'

importers:
  .:
    dependencies:
      binding-win32:
        specifier: 1.0.0
        version: 1.0.0
      sass-embedded-linux-arm64:
        specifier: 1.99.0
        version: 1.99.0

packages:
  binding-win32@1.0.0:
    resolution: {integrity: sha512-binding}
    cpu: [x64]
    os: [win32]
    libc: [null]

  sass-embedded-linux-arm64@1.99.0:
    resolution: {integrity: sha512-native}
    engines: {node: '>=14.0.0'}
    cpu: arm64
    os: linux
    libc: glibc

snapshots:
  binding-win32@1.0.0: {}
  sass-embedded-linux-arm64@1.99.0: {}
"#,
    )
    .unwrap();

    let graph = parse(&lockfile_path).unwrap();
    let sass = &graph.packages["sass-embedded-linux-arm64@1.99.0"];
    assert_eq!(sass.os.as_slice(), ["linux"]);
    assert_eq!(sass.cpu.as_slice(), ["arm64"]);
    assert_eq!(sass.libc.as_slice(), ["glibc"]);
    let binding = &graph.packages["binding-win32@1.0.0"];
    assert!(binding.libc.is_empty(), "{:?}", binding.libc);

    let manifest = PackageJson {
        name: Some("root".to_string()),
        version: Some("0.0.0".to_string()),
        dependencies: [
            ("binding-win32".to_string(), "1.0.0".to_string()),
            (
                "sass-embedded-linux-arm64".to_string(),
                "1.99.0".to_string(),
            ),
        ]
        .into_iter()
        .collect(),
        ..PackageJson::default()
    };
    let out_path = dir.path().join("round-trip.yaml");
    write(&out_path, &graph, &manifest).unwrap();
    let written = std::fs::read_to_string(&out_path).unwrap();
    for expected in [
        "    cpu: arm64\n    os: linux\n    libc: glibc\n",
        "    cpu: [x64]\n    os: [win32]\n    libc: [null]\n",
    ] {
        assert!(
            written.contains(expected),
            "missing {expected:?} in:\n{written}"
        );
    }
}

#[test]
fn pnpm_engines_tolerates_nested_map_value() {
    // Legacy packages (cordova-plugin-inappbrowser, #417) write a nested
    // `cordovaDependencies` map under `engines`; a strict map<string,string>
    // deserializer trips on it and fails the whole install.
    let dir = tempfile::tempdir().unwrap();
    let lockfile_path = dir.path().join("pnpm-lock.yaml");
    std::fs::write(
        &lockfile_path,
        r#"
lockfileVersion: '9.0'

importers:
  .:
    dependencies:
      cordova-plugin-inappbrowser:
        specifier: 6.0.0
        version: 6.0.0
      lodash:
        specifier: 4.17.21
        version: 4.17.21

packages:
  cordova-plugin-inappbrowser@6.0.0:
    resolution: {integrity: sha512-nested}
    engines: {cordovaDependencies: {0.2.3: {cordova: '>=3.1.0'}, 6.0.0: {cordova: '>=9.0.0'}}}
  lodash@4.17.21:
    resolution: {integrity: sha512-ordinary}
    engines: {node: '>=8'}

snapshots:
  cordova-plugin-inappbrowser@6.0.0: {}
  lodash@4.17.21: {}
"#,
    )
    .unwrap();

    let graph = parse(&lockfile_path).unwrap();
    // Nested-map entry is dropped (not an engine range), so the package
    // parses with no engine constraints...
    assert!(
        graph.packages["cordova-plugin-inappbrowser@6.0.0"]
            .engines
            .iter()
            .next()
            .is_none(),
        "nested cordovaDependencies map must be dropped from engines"
    );
    // ...while an ordinary string-valued engines map is preserved intact.
    assert_eq!(
        graph.packages["lodash@4.17.21"].engines.get("node"),
        Some(">=8"),
    );
}

#[test]
fn parse_local_snapshot_optional_dependencies_as_edges() {
    let dir = tempfile::tempdir().unwrap();
    let lockfile_path = dir.path().join("pnpm-lock.yaml");
    std::fs::write(
        &lockfile_path,
        r#"
lockfileVersion: '9.0'

importers:
  .:
    dependencies:
      local-host:
        specifier: file:./local-host
        version: file:./local-host

packages:
  local-host@file:./local-host:
    resolution: {directory: ./local-host, type: directory}

  native@1.0.0:
    resolution: {integrity: sha512-native}
    cpu: [arm64]
    os: [darwin]

snapshots:
  local-host@file:./local-host:
    optionalDependencies:
      native: 1.0.0

  native@1.0.0: {}
"#,
    )
    .unwrap();

    let graph = parse(&lockfile_path).unwrap();
    let local = graph
        .packages
        .values()
        .find(|pkg| pkg.name == "local-host")
        .unwrap();
    assert_eq!(local.dependencies.get("native").unwrap(), "1.0.0");
    assert_eq!(local.optional_dependencies.get("native").unwrap(), "1.0.0");
}

#[test]
fn a_snapshot_edge_to_a_root_declared_local_package_resolves_and_round_trips() {
    // `dual` is declared by the root, which re-keys it to the hashed
    // `dual@file+<hash>`, and is also a dependency of `parent`. `parent`'s
    // edge must follow it there: the linker, the graph hasher and optional
    // marking all walk edges through `resolve_dep_edge`.
    let dir = tempfile::tempdir().unwrap();
    let lockfile_path = dir.path().join("pnpm-lock.yaml");
    std::fs::write(
        &lockfile_path,
        r#"
lockfileVersion: '9.0'

importers:
  .:
    dependencies:
      parent:
        specifier: file:./parent
        version: file:./parent
    optionalDependencies:
      dual:
        specifier: file:./dual
        version: file:./dual

packages:
  dual@file:./dual:
    resolution: {directory: ./dual, type: directory}

  parent@file:./parent:
    resolution: {directory: ./parent, type: directory}

snapshots:
  dual@file:./dual: {}

  parent@file:./parent:
    dependencies:
      dual: file:./dual
"#,
    )
    .unwrap();

    let graph = parse(&lockfile_path).unwrap();
    let dual_key = &graph.importers["."]
        .iter()
        .find(|dep| dep.name == "dual")
        .unwrap()
        .dep_path;
    let parent = graph
        .packages
        .values()
        .find(|pkg| pkg.name == "parent")
        .unwrap();
    let edge = &parent.dependencies["dual"];
    assert_eq!(
        crate::resolve_dep_edge("dual", edge, |k| graph.packages.contains_key(k)).as_ref(),
        Some(dual_key),
        "parent's edge `dual: {edge}` must resolve to the root's `{dual_key}`",
    );

    let manifest = PackageJson {
        name: Some("root".to_string()),
        version: Some("0.0.0".to_string()),
        dependencies: [("parent".to_string(), "file:./parent".to_string())].into(),
        optional_dependencies: [("dual".to_string(), "file:./dual".to_string())].into(),
        ..PackageJson::default()
    };
    let out_path = dir.path().join("round-trip.yaml");
    write(&out_path, &graph, &manifest).unwrap();
    let written = std::fs::read_to_string(&out_path).unwrap();
    assert!(
        written.contains("    dependencies:\n      dual: file:dual\n"),
        "parent's edge must be written back as `file:dual`: {written}"
    );
}

#[test]
fn a_transitive_local_package_gets_the_key_a_fresh_resolve_gives_it() {
    let dir = tempfile::tempdir().unwrap();
    let lockfile_path = dir.path().join("pnpm-lock.yaml");
    std::fs::write(
        &lockfile_path,
        r#"
lockfileVersion: '9.0'

importers:
  .:
    dependencies:
      parent:
        specifier: 1.0.0
        version: 1.0.0

packages:
  child@file:./child:
    resolution: {directory: ./child, type: directory}

  parent@1.0.0:
    resolution: {integrity: sha512-parent}

snapshots:
  child@file:./child: {}

  parent@1.0.0:
    dependencies:
      child: file:./child
"#,
    )
    .unwrap();

    let graph = parse(&lockfile_path).unwrap();
    let key = LocalSource::Directory("./child".into()).dep_path("child");
    assert_eq!(graph.packages[&key].dep_path, key);
    assert_eq!(
        crate::resolve_dep_edge(
            "child",
            &graph.packages["parent@1.0.0"].dependencies["child"],
            |k| { graph.packages.contains_key(k) }
        )
        .as_ref(),
        Some(&key),
    );

    let manifest = PackageJson {
        name: Some("root".to_string()),
        version: Some("0.0.0".to_string()),
        dependencies: [("parent".to_string(), "1.0.0".to_string())].into(),
        ..PackageJson::default()
    };
    let out_path = dir.path().join("round-trip.yaml");
    write(&out_path, &graph, &manifest).unwrap();
    let written = std::fs::read_to_string(&out_path).unwrap();
    assert!(
        written.contains("child@file:child:") && written.contains("child: file:child\n"),
        "the key and the edge agree: {written}"
    );
}

#[test]
fn a_link_edge_reaches_a_package_and_is_written_back_as_pnpm_spells_it() {
    // pnpm keeps `link:` targets out of `packages:`, so these edges are their only
    // record. Each is relative to the lockfile directory, whichever package holds it:
    // pnpm 10 and 12 link a directory parent's own `link:./x` to `<root>/x`.
    let dir = tempfile::tempdir().unwrap();
    let lockfile_path = dir.path().join("pnpm-lock.yaml");
    std::fs::write(
        &lockfile_path,
        r#"
lockfileVersion: '9.0'

importers:
  .:
    dependencies:
      local-parent:
        specifier: file:./a
        version: file:a
      peer-consumer:
        specifier: file:./c
        version: file:c(member@packages+member)
      registry-parent:
        specifier: 1.0.0
        version: 1.0.0
      tarball-parent:
        specifier: file:./t.tgz
        version: file:t.tgz

packages:
  local-parent@file:a:
    resolution: {directory: a, type: directory}

  peer-consumer@file:c:
    resolution: {directory: c, type: directory}
    peerDependencies:
      member: ^1.0.0

  registry-parent@1.0.0:
    resolution: {integrity: sha512-parent}

  tarball-parent@file:t.tgz:
    resolution: {tarball: file:t.tgz}

snapshots:
  local-parent@file:a:
    dependencies:
      inside: link:a/inside
      own: link:vendor/own
      sibling: link:../b

  peer-consumer@file:c(member@packages+member):
    dependencies:
      member: link:packages/member

  tarball-parent@file:t.tgz:
    dependencies:
      tarball-peer: link:packages/tarball-peer

  registry-parent@1.0.0:
    dependencies:
      overridden: link:vendor/overridden
"#,
    )
    .unwrap();

    let graph = parse(&lockfile_path).unwrap();
    let reaches = |parent: &LockedPackage, name: &str, target: &str| {
        let key = crate::resolve_dep_edge(name, &parent.dependencies[name], |k| {
            graph.packages.contains_key(k)
        })
        .unwrap_or_else(|| panic!("{name}'s edge must reach a package"));
        assert_eq!(
            graph.packages[&key].local_source,
            Some(LocalSource::Link(target.into())),
        );
    };
    reaches(
        &graph.packages["registry-parent@1.0.0"],
        "overridden",
        "vendor/overridden",
    );
    let named = |name: &str| {
        graph
            .packages
            .values()
            .find(|pkg| pkg.name == name)
            .unwrap()
    };
    reaches(named("local-parent"), "sibling", "../b");
    reaches(named("local-parent"), "own", "vendor/own");
    reaches(named("local-parent"), "inside", "a/inside");
    reaches(named("peer-consumer"), "member", "packages/member");
    reaches(
        named("tarball-parent"),
        "tarball-peer",
        "packages/tarball-peer",
    );

    let manifest = PackageJson {
        name: Some("root".to_string()),
        version: Some("0.0.0".to_string()),
        dependencies: [
            ("local-parent".to_string(), "file:./a".to_string()),
            ("peer-consumer".to_string(), "file:./c".to_string()),
            ("registry-parent".to_string(), "1.0.0".to_string()),
            ("tarball-parent".to_string(), "file:./t.tgz".to_string()),
        ]
        .into(),
        ..PackageJson::default()
    };
    let out_path = dir.path().join("round-trip.yaml");
    write(&out_path, &graph, &manifest).unwrap();
    let written = std::fs::read_to_string(&out_path).unwrap();
    assert!(
        written.contains("overridden: link:vendor/overridden\n")
            && written.contains("sibling: link:../b\n")
            && written.contains("own: link:vendor/own\n")
            && written.contains("inside: link:a/inside\n")
            && written.contains("member: link:packages/member\n")
            && written.contains("tarball-peer: link:packages/tarball-peer\n"),
        "each edge keeps pnpm's spelling and anchor: {written}"
    );
}

#[test]
fn a_local_package_keeps_one_entry_per_set_of_peers() {
    // A package with its own source, consumed with two sets of peers, is two
    // entries, as pnpm writes it. Read as one, every consumer loads whichever peer
    // was read last.
    let dir = tempfile::tempdir().unwrap();
    let lockfile_path = dir.path().join("pnpm-lock.yaml");
    std::fs::write(
        &lockfile_path,
        r#"
lockfileVersion: '9.0'

importers:
  packages/a:
    dependencies:
      is-number:
        specifier: 6.0.0
        version: 6.0.0
      peer-dir:
        specifier: file:../../vendor/pd
        version: file:vendor/pd(is-number@6.0.0)
  packages/b:
    dependencies:
      is-number:
        specifier: 7.0.0
        version: 7.0.0
      peer-dir:
        specifier: file:../../vendor/pd
        version: file:vendor/pd(is-number@7.0.0)
      uses-peer-dir:
        specifier: 1.0.0
        version: 1.0.0(is-number@8.0.0)
  packages/c:
    dependencies:
      is-number:
        specifier: 6.0.0
        version: 6.0.0
      peer-url:
        specifier: https://example.com/peer-url.tgz
        version: https://example.com/peer-url.tgz(is-number@6.0.0)
  packages/d:
    dependencies:
      is-number:
        specifier: 7.0.0
        version: 7.0.0
      peer-url:
        specifier: https://example.com/peer-url.tgz
        version: https://example.com/peer-url.tgz(is-number@7.0.0)

packages:
  is-number@6.0.0:
    resolution: {integrity: sha512-six}
  is-number@7.0.0:
    resolution: {integrity: sha512-seven}
  is-number@8.0.0:
    resolution: {integrity: sha512-eight}
  peer-dir@file:vendor/pd:
    resolution: {directory: vendor/pd, type: directory}
    peerDependencies:
      is-number: '*'
  peer-url@https://example.com/peer-url.tgz:
    resolution: {integrity: sha512-url, tarball: https://example.com/peer-url.tgz}
    version: 1.0.0
    peerDependencies:
      is-number: '*'
  uses-peer-dir@1.0.0:
    resolution: {integrity: sha512-parent}

snapshots:
  is-number@6.0.0: {}
  is-number@7.0.0: {}
  is-number@8.0.0: {}
  peer-dir@file:vendor/pd(is-number@6.0.0):
    dependencies:
      is-number: 6.0.0
  peer-dir@file:vendor/pd(is-number@7.0.0):
    dependencies:
      is-number: 7.0.0
  peer-dir@file:vendor/pd(is-number@8.0.0):
    dependencies:
      is-number: 8.0.0
  peer-url@https://example.com/peer-url.tgz(is-number@6.0.0):
    dependencies:
      is-number: 6.0.0
  peer-url@https://example.com/peer-url.tgz(is-number@7.0.0):
    dependencies:
      is-number: 7.0.0
  peer-url@https://example.com/peer-url.tgz(is-number@8.0.0):
    dependencies:
      is-number: 8.0.0
  uses-peer-dir@1.0.0(is-number@8.0.0):
    dependencies:
      peer-dir: file:vendor/pd(is-number@8.0.0)
      peer-url: https://example.com/peer-url.tgz(is-number@8.0.0)
"#,
    )
    .unwrap();

    let graph = parse(&lockfile_path).unwrap();
    let dir_key = LocalSource::Directory("vendor/pd".into()).dep_path("peer-dir");
    let url_key = crate::shared_local_dep_path("peer-url", "https://example.com/peer-url.tgz")
        .expect("a URL has a shared key");
    for (importer, name, key, peer) in [
        ("packages/a", "peer-dir", &dir_key, "6.0.0"),
        ("packages/b", "peer-dir", &dir_key, "7.0.0"),
        ("packages/c", "peer-url", &url_key, "6.0.0"),
        ("packages/d", "peer-url", &url_key, "7.0.0"),
    ] {
        let dep = graph.importers[importer]
            .iter()
            .find(|dep| dep.name == name)
            .unwrap();
        assert_eq!(dep.dep_path, format!("{key}(is-number@{peer})"));
        let pkg = &graph.packages[&dep.dep_path];
        assert_eq!(pkg.dependencies["is-number"], peer);
        assert!(pkg.local_source.is_some());
    }
    // A set of peers only another package reaches is read the same way.
    let parent = &graph.packages["uses-peer-dir@1.0.0(is-number@8.0.0)"];
    for (name, key) in [("peer-dir", &dir_key), ("peer-url", &url_key)] {
        let edge = crate::resolve_dep_edge(name, &parent.dependencies[name], |k| {
            graph.packages.contains_key(k)
        })
        .expect("the edge reaches its own set of peers");
        assert_eq!(edge, format!("{key}(is-number@8.0.0)"));
        assert_eq!(graph.packages[&edge].dependencies["is-number"], "8.0.0");
    }

    let manifest = PackageJson {
        name: Some("root".to_string()),
        version: Some("0.0.0".to_string()),
        ..PackageJson::default()
    };
    let out_path = dir.path().join("round-trip.yaml");
    write(&out_path, &graph, &manifest).unwrap();
    let written = std::fs::read_to_string(&out_path).unwrap();
    for spelling in [
        "version: file:vendor/pd(is-number@6.0.0)\n",
        "version: file:vendor/pd(is-number@7.0.0)\n",
        "peer-dir@file:vendor/pd(is-number@6.0.0):\n",
        "peer-dir@file:vendor/pd(is-number@7.0.0):\n",
        "peer-dir@file:vendor/pd(is-number@8.0.0):\n",
        "peer-dir: file:vendor/pd(is-number@8.0.0)\n",
        "version: https://example.com/peer-url.tgz(is-number@6.0.0)\n",
        "peer-url@https://example.com/peer-url.tgz(is-number@8.0.0):\n",
        "peer-url: https://example.com/peer-url.tgz(is-number@8.0.0)\n",
    ] {
        assert!(written.contains(spelling), "missing {spelling}: {written}");
    }
    assert_eq!(
        written.matches("resolution: {directory: vendor/pd").count(),
        1,
        "one `packages:` entry for the source: {written}"
    );
    assert_eq!(
        written
            .matches("tarball: https://example.com/peer-url.tgz")
            .count(),
        1,
        "one `packages:` entry for the URL: {written}"
    );
}

#[test]
fn a_snapshot_edge_to_a_root_declared_remote_tarball_keeps_its_url() {
    // Lockfile reuse enqueues a registry parent's stored edge as a resolve
    // range, so a hashed `url+<hash>` tail would be looked up on the registry.
    // `resolve_dep_edge` reaches the hashed key from the URL.
    let dir = tempfile::tempdir().unwrap();
    let lockfile_path = dir.path().join("pnpm-lock.yaml");
    std::fs::write(
        &lockfile_path,
        r#"
lockfileVersion: '9.0'

importers:
  .:
    dependencies:
      child:
        specifier: https://example.com/child.tgz
        version: https://example.com/child.tgz
      parent:
        specifier: 1.0.0
        version: 1.0.0

packages:
  child@https://example.com/child.tgz:
    resolution: {tarball: https://example.com/child.tgz}
    version: 1.0.0

  parent@1.0.0:
    resolution: {integrity: sha512-parent}

snapshots:
  child@https://example.com/child.tgz: {}

  parent@1.0.0:
    dependencies:
      child: https://example.com/child.tgz
"#,
    )
    .unwrap();

    let graph = parse(&lockfile_path).unwrap();
    let edge = &graph.packages["parent@1.0.0"].dependencies["child"];
    assert_eq!(edge, "https://example.com/child.tgz");
    let child_key = &graph.importers["."]
        .iter()
        .find(|dep| dep.name == "child")
        .unwrap()
        .dep_path;
    assert_eq!(
        crate::resolve_dep_edge("child", edge, |k| graph.packages.contains_key(k)).as_ref(),
        Some(child_key),
    );
}

#[test]
fn parse_workspace_local_snapshot_keys_do_not_duplicate_rebased_packages() {
    let dir = tempfile::tempdir().unwrap();
    let lockfile_path = dir.path().join("pnpm-lock.yaml");
    std::fs::write(
        &lockfile_path,
        r#"
lockfileVersion: '9.0'

importers:
  .: {}

  pkg-a:
    dependencies:
      pkg-b:
        specifier: link:../gems/pkg-b-parent/pkg-b
        version: link:../gems/pkg-b-parent/pkg-b

packages:
  pkg-b@link:../gems/pkg-b-parent/pkg-b:
    resolution: {directory: ../gems/pkg-b-parent/pkg-b, type: directory}

snapshots:
  pkg-b@link:../gems/pkg-b-parent/pkg-b: {}
"#,
    )
    .unwrap();

    let graph = parse(&lockfile_path).unwrap();
    let pkg_b_entries: Vec<_> = graph
        .packages
        .values()
        .filter(|pkg| pkg.name == "pkg-b")
        .collect();
    assert_eq!(pkg_b_entries.len(), 1);
    assert_eq!(
        pkg_b_entries[0].local_source,
        Some(LocalSource::Link("gems/pkg-b-parent/pkg-b".into()))
    );
    assert_eq!(
        graph.importers["pkg-a"][0].dep_path,
        pkg_b_entries[0].dep_path
    );
}

#[test]
fn parse_multi_importer_local_snapshot_keys_do_not_create_orphans() {
    let dir = tempfile::tempdir().unwrap();
    let lockfile_path = dir.path().join("pnpm-lock.yaml");
    std::fs::write(
        &lockfile_path,
        r#"
lockfileVersion: '9.0'

importers:
  .: {}

  pkg-a:
    dependencies:
      pkg-b:
        specifier: link:../gems/pkg-b-parent/pkg-b
        version: link:../gems/pkg-b-parent/pkg-b

  packages/deep-app:
    dependencies:
      pkg-b:
        specifier: link:../../gems/pkg-b-parent/pkg-b
        version: link:../../gems/pkg-b-parent/pkg-b

snapshots:
  pkg-b@link:../gems/pkg-b-parent/pkg-b: {}
  pkg-b@link:../../gems/pkg-b-parent/pkg-b: {}
"#,
    )
    .unwrap();

    let graph = parse(&lockfile_path).unwrap();
    let pkg_b_entries: Vec<_> = graph
        .packages
        .values()
        .filter(|pkg| pkg.name == "pkg-b")
        .collect();
    assert_eq!(pkg_b_entries.len(), 1);
    assert_eq!(
        pkg_b_entries[0].local_source,
        Some(LocalSource::Link("gems/pkg-b-parent/pkg-b".into()))
    );
    assert_eq!(
        graph.importers["pkg-a"][0].dep_path,
        pkg_b_entries[0].dep_path
    );
    assert_eq!(
        graph.importers["packages/deep-app"][0].dep_path,
        pkg_b_entries[0].dep_path
    );
}

#[test]
fn parse_workspace_protocol_link_versions_are_rebased_from_importer() {
    let dir = tempfile::tempdir().unwrap();
    let lockfile_path = dir.path().join("pnpm-lock.yaml");
    std::fs::write(
        &lockfile_path,
        r#"
lockfileVersion: '9.0'

importers:
  .: {}

  pkg-a:
    dependencies:
      pkg-b:
        specifier: workspace:*
        version: link:../pkg-b

  pkg-b: {}
"#,
    )
    .unwrap();

    let graph = parse(&lockfile_path).unwrap();
    let pkg_b = graph
        .packages
        .values()
        .find(|pkg| pkg.name == "pkg-b")
        .expect("pkg-b");
    assert_eq!(pkg_b.local_source, Some(LocalSource::Link("pkg-b".into())));
    assert_eq!(graph.importers["pkg-a"][0].dep_path, pkg_b.dep_path);
    assert_eq!(
        graph.importers["pkg-a"][0].specifier.as_deref(),
        Some("workspace:*")
    );
}

#[test]
fn parse_semver_range_resolved_to_workspace_link_is_rebased_from_importer() {
    // pnpm resolves a plain semver-range dep to a local workspace sibling
    // when the range satisfies the sibling's version (default
    // link-workspace-packages). The lockfile then records the importer-relative
    // `version: link:../pkg-b` under a NON-`workspace:` specifier (`^1.0.0`).
    // That importer-relative path must be rebased to root just like the
    // `workspace:*` case — otherwise the linker materializes a symlink with one
    // extra `..` per importer-depth segment and the package is unresolvable.
    // Real-world repro: dub's `@dub/embed-react` -> `@dub/embed-core: ^0.0.18`.
    let dir = tempfile::tempdir().unwrap();
    let lockfile_path = dir.path().join("pnpm-lock.yaml");
    std::fs::write(
        &lockfile_path,
        r#"
lockfileVersion: '9.0'

importers:
  .: {}

  packages/embeds/react:
    dependencies:
      embed-core:
        specifier: ^0.0.18
        version: link:../core

  packages/embeds/core: {}
"#,
    )
    .unwrap();

    let graph = parse(&lockfile_path).unwrap();
    let core = graph
        .packages
        .values()
        .find(|pkg| pkg.name == "embed-core")
        .expect("embed-core");
    assert_eq!(
        core.local_source,
        Some(LocalSource::Link("packages/embeds/core".into())),
        "a semver range resolving to a workspace link must rebase the importer-relative path to root"
    );
    assert_eq!(
        graph.importers["packages/embeds/react"][0].dep_path,
        core.dep_path
    );
}

#[test]
fn parse_aube_written_workspace_local_paths_are_not_rebased_twice() {
    let dir = tempfile::tempdir().unwrap();
    let lockfile_path = dir.path().join("pnpm-lock.yaml");
    std::fs::write(
        &lockfile_path,
        r#"
lockfileVersion: '9.0'

importers:
  .: {}

  pkg-a:
    dependencies:
      pkg-b:
        specifier: link:../gems/pkg-b-parent/pkg-b
        version: link:gems/pkg-b-parent/pkg-b

      pkg-c:
        specifier: file:../gems/pkg-c
        version: file:gems/pkg-c

packages:
  pkg-c@file:gems/pkg-c:
    resolution: {directory: gems/pkg-c, type: directory}

snapshots:
  pkg-c@file:gems/pkg-c: {}
"#,
    )
    .unwrap();

    let graph = parse(&lockfile_path).unwrap();
    let pkg_b = graph
        .packages
        .values()
        .find(|pkg| pkg.name == "pkg-b")
        .expect("pkg-b");
    assert_eq!(
        pkg_b.local_source,
        Some(LocalSource::Link("gems/pkg-b-parent/pkg-b".into()))
    );
    let pkg_c = graph
        .packages
        .values()
        .find(|pkg| pkg.name == "pkg-c")
        .expect("pkg-c");
    assert_eq!(
        pkg_c.local_source,
        Some(LocalSource::Directory("gems/pkg-c".into()))
    );
}

#[test]
fn parse_member_local_versions_use_pnpm_anchoring() {
    // pnpm 10/11 write a `file:` version relative to the lockfile directory and
    // a `link:` version relative to the importer. Neither anchoring is visible
    // from a leading `..`: a `file:` package outside the workspace root keeps
    // one, and a `link:` into the importer's own subtree has none.
    let dir = tempfile::tempdir().unwrap();
    let lockfile_path = dir.path().join("pnpm-lock.yaml");
    std::fs::write(
        &lockfile_path,
        r#"
lockfileVersion: '9.0'

importers:
  .: {}

  apps/app:
    dependencies:
      dep:
        specifier: file:../../../dep
        version: file:../dep
      ldep:
        specifier: link:./vendored
        version: link:vendored
      tdep:
        specifier: file:../../../tarballs/tdep-1.0.0.tgz
        version: file:../tarballs/tdep-1.0.0.tgz

packages:
  dep@file:../dep:
    resolution: {directory: ../dep, type: directory}
  tdep@file:../tarballs/tdep-1.0.0.tgz:
    resolution: {tarball: file:../tarballs/tdep-1.0.0.tgz}
    version: 1.0.0

snapshots:
  dep@file:../dep: {}
  tdep@file:../tarballs/tdep-1.0.0.tgz: {}
"#,
    )
    .unwrap();

    let graph = parse(&lockfile_path).unwrap();
    let source = |name: &str| {
        let dep = graph.importers["apps/app"]
            .iter()
            .find(|dep| dep.name == name)
            .unwrap_or_else(|| panic!("{name} missing from apps/app"));
        graph.packages[&dep.dep_path].local_source.clone()
    };
    assert_eq!(source("dep"), Some(LocalSource::Directory("../dep".into())));
    assert_eq!(
        source("tdep"),
        Some(LocalSource::Tarball("../tarballs/tdep-1.0.0.tgz".into()))
    );
    assert_eq!(
        source("ldep"),
        Some(LocalSource::Link("apps/app/vendored".into()))
    );
}

#[test]
fn parse_transitive_url_entry_uses_pnpm_version_field() {
    // Regression: pnpm writes non-registry transitive entries with
    // the tarball URL in the dep-path key and the real semver in a
    // `version:` field. Parsing used the URL as the `version`
    // itself, and the install path's store-content cross-check then
    // compared the URL against the tarball's declared `2.4.1` and
    // failed every override'd github dep.
    let dir = tempfile::tempdir().unwrap();
    let lockfile_path = dir.path().join("pnpm-lock.yaml");
    std::fs::write(
            &lockfile_path,
            r#"
lockfileVersion: '9.0'

importers:
  .:
    dependencies:
      xml2json:
        specifier: ^0.12.0
        version: 0.12.0

packages:
  xml2json@0.12.0:
    resolution: {integrity: sha512-xxx}

  node-expat@https://codeload.github.com/astro/node-expat/tar.gz/78e559baa908942097330f7967dfbf623ebc2529:
    resolution: {tarball: https://codeload.github.com/astro/node-expat/tar.gz/78e559baa908942097330f7967dfbf623ebc2529}
    version: 2.4.1

snapshots:
  xml2json@0.12.0:
    dependencies:
      node-expat: https://codeload.github.com/astro/node-expat/tar.gz/78e559baa908942097330f7967dfbf623ebc2529

  node-expat@https://codeload.github.com/astro/node-expat/tar.gz/78e559baa908942097330f7967dfbf623ebc2529: {}
"#,
        )
        .unwrap();

    let graph = parse(&lockfile_path).unwrap();
    let url = "https://codeload.github.com/astro/node-expat/tar.gz/78e559baa908942097330f7967dfbf623ebc2529";
    // Transitive remote-tarball deps are keyed under the canonical
    // `name@url+<hash>` form — the same form `push_direct` uses for
    // direct deps and a fresh resolve uses for all of them. The raw-URL
    // key must NOT survive: the linker derives the parent's sibling
    // symlink target via `shared_local_dep_path` (the canonical form),
    // so a URL-keyed package would leave that symlink dangling
    // (`Cannot find module 'node-expat'`).
    let canonical =
        crate::shared_local_dep_path("node-expat", url).expect("tarball url canonicalizes");
    assert!(
        canonical.starts_with("node-expat@url+"),
        "unexpected canonical key: {canonical}"
    );
    assert!(
        !graph.packages.contains_key(&format!("node-expat@{url}")),
        "raw-URL key must be canonicalized away, got keys: {:?}",
        graph.packages.keys().collect::<Vec<_>>()
    );
    let pkg = graph
        .packages
        .get(&canonical)
        .expect("transitive remote-tarball entry present under canonical key");
    assert_eq!(pkg.name, "node-expat");
    // pnpm's `version:` field, not the URL.
    assert_eq!(pkg.version, "2.4.1");
    // The URL drives the fetch path via `tarball_url`.
    assert_eq!(pkg.tarball_url.as_deref(), Some(url));
    // The parent records the dep by URL; that reference must canonicalize
    // to the child's key so the sibling symlink resolves.
    let parent = graph
        .packages
        .get("xml2json@0.12.0")
        .expect("xml2json present");
    let child_ref = parent
        .dependencies
        .get("node-expat")
        .expect("node-expat dep recorded");
    assert_eq!(
        crate::shared_local_dep_path("node-expat", child_ref).as_deref(),
        Some(canonical.as_str()),
        "parent reference must canonicalize to the child's key"
    );
}

#[test]
fn url_dep_path_round_trips_with_pnpm_version_field() {
    // Write-side companion: the URL has to stay in the canonical
    // key and the `version:` field has to reappear in the written
    // output so tooling reading the file back sees the same shape
    // pnpm wrote.
    let dir = tempfile::tempdir().unwrap();
    let lockfile_path = dir.path().join("pnpm-lock.yaml");
    let src = r#"lockfileVersion: '9.0'

settings:
  autoInstallPeers: true
  excludeLinksFromLockfile: false

importers:

  .:
    dependencies:
      xml2json:
        specifier: ^0.12.0
        version: 0.12.0

packages:

  node-expat@https://codeload.github.com/astro/node-expat/tar.gz/78e559baa908942097330f7967dfbf623ebc2529:
    resolution: {tarball: https://codeload.github.com/astro/node-expat/tar.gz/78e559baa908942097330f7967dfbf623ebc2529}
    version: 2.4.1

  xml2json@0.12.0:
    resolution: {integrity: sha512-xxx}

snapshots:

  node-expat@https://codeload.github.com/astro/node-expat/tar.gz/78e559baa908942097330f7967dfbf623ebc2529: {}

  xml2json@0.12.0:
    dependencies:
      node-expat: https://codeload.github.com/astro/node-expat/tar.gz/78e559baa908942097330f7967dfbf623ebc2529
"#;
    std::fs::write(&lockfile_path, src).unwrap();
    let graph = parse(&lockfile_path).unwrap();

    let manifest = PackageJson {
        name: Some("root".to_string()),
        version: Some("0.0.0".to_string()),
        dependencies: [("xml2json".to_string(), "^0.12.0".to_string())]
            .into_iter()
            .collect(),
        ..PackageJson::default()
    };
    let out_path = dir.path().join("round-trip.yaml");
    write(&out_path, &graph, &manifest).unwrap();
    let written = std::fs::read_to_string(&out_path).unwrap();
    assert!(
            written.contains("node-expat@https://codeload.github.com/astro/node-expat/tar.gz/78e559baa908942097330f7967dfbf623ebc2529:"),
            "URL canonical key missing from output: {written}"
        );
    assert!(
        written.contains("    version: 2.4.1"),
        "`version:` field missing from output: {written}"
    );
    // Round-trip must preserve the `resolution: {tarball: …}` block.
    // URL-keyed transitives typically have no integrity, so gating
    // the block on `pkg.integrity` would silently drop the tarball
    // URL and a re-parse would have no way to fetch the package.
    // Hosted git tarballs also carry pnpm's `gitHosted` marker.
    assert!(
            written.contains("resolution: {gitHosted: true, tarball: https://codeload.github.com/astro/node-expat/tar.gz/78e559baa908942097330f7967dfbf623ebc2529}"),
            "`resolution: {{tarball: …}}` missing from output: {written}"
        );
    // Re-parse the written lockfile and assert the tarball URL
    // makes it all the way back onto `LockedPackage.tarball_url`.
    let reparsed = parse(&out_path).unwrap();
    let url = "https://codeload.github.com/astro/node-expat/tar.gz/78e559baa908942097330f7967dfbf623ebc2529";
    // The written lockfile carries the URL key (pnpm parity, asserted
    // above), but on re-parse it canonicalizes back to `name@url+<hash>`.
    let canonical =
        crate::shared_local_dep_path("node-expat", url).expect("tarball url canonicalizes");
    let pkg = reparsed
        .packages
        .get(&canonical)
        .expect("URL-keyed entry survives round-trip under canonical key");
    assert_eq!(pkg.version, "2.4.1");
    assert_eq!(pkg.tarball_url.as_deref(), Some(url));
}

/// pnpm records a directory of a hosted repository as the repository's archive
/// plus a path, which some versions leave out of the resolution but never out of
/// the key. A package declared under another name is recorded under its own
/// (`version: ui@<archive>`).
#[test]
fn a_git_directory_is_read_from_the_key_that_names_it() {
    const SHA: &str = "78e559baa908942097330f7967dfbf623ebc2529";
    let dir = tempfile::tempdir().unwrap();
    let lockfile_path = dir.path().join("pnpm-lock.yaml");
    std::fs::write(
        &lockfile_path,
        r#"lockfileVersion: '9.0'

importers:

  .:
    dependencies:
      aliased:
        specifier: github:org/mono#path:/nested
        version: nested@https://codeload.github.com/org/mono/tar.gz/SHA#path:nested
      cloned:
        specifier: git+ssh://git@git.example.com/org/tools.git#path:/cli
        version: cli@git+ssh://git@git.example.com/org/tools.git#SHA&path:/cli
      host:
        specifier: ^1.0.0
        version: 1.0.0
      renamed:
        specifier: https://gitlab.com/api/v4/projects/org%2Fsvgs/repository/archive.tar.gz?sha=SHA
        version: '@org/svgs@https://gitlab.com/api/v4/projects/org%2Fsvgs/repository/archive.tar.gz?sha=SHA'
      root:
        specifier: github:org/mono
        version: https://codeload.github.com/org/mono/tar.gz/SHA
      ui:
        specifier: github:org/mono#path:/packages/ui
        version: https://codeload.github.com/org/mono/tar.gz/SHA#path:/packages/ui(react@18.2.0)

packages:

  '@org/svgs@https://gitlab.com/api/v4/projects/org%2Fsvgs/repository/archive.tar.gz?sha=SHA':
    resolution: {tarball: https://gitlab.com/api/v4/projects/org%2Fsvgs/repository/archive.tar.gz?sha=SHA}
    version: 6.0.0

  cli@git+ssh://git@git.example.com/org/tools.git#SHA&path:/cli:
    resolution: {commit: SHA, repo: ssh://git@git.example.com/org/tools.git, type: git}
    version: 5.0.0

  host@1.0.0:
    resolution: {integrity: sha512-host}

  lab@https://gitlab.com/api/v4/projects/org%2Fmono/repository/archive.tar.gz?sha=SHA#path:/packages/lab:
    resolution: {gitHosted: true, path: /packages/lab, tarball: https://gitlab.com/api/v4/projects/org%2Fmono/repository/archive.tar.gz?sha=SHA}
    version: 4.0.0

  nested@https://codeload.github.com/org/mono/tar.gz/SHA#path:nested:
    resolution: {gitHosted: true, tarball: https://codeload.github.com/org/mono/tar.gz/SHA}
    version: 3.0.0

  react@18.2.0:
    resolution: {integrity: sha512-react}

  root@https://codeload.github.com/org/mono/tar.gz/SHA:
    resolution: {gitHosted: true, tarball: https://codeload.github.com/org/mono/tar.gz/SHA}
    version: 0.0.1

  ui@https://codeload.github.com/org/mono/tar.gz/SHA#path:/packages/ui:
    resolution: {gitHosted: true, integrity: sha512-mono, path: /packages/ui, tarball: https://codeload.github.com/org/mono/tar.gz/SHA}
    version: 2.0.0
    peerDependencies:
      react: '*'

snapshots:

  '@org/svgs@https://gitlab.com/api/v4/projects/org%2Fsvgs/repository/archive.tar.gz?sha=SHA': {}

  cli@git+ssh://git@git.example.com/org/tools.git#SHA&path:/cli: {}

  host@1.0.0:
    dependencies:
      lab: https://gitlab.com/api/v4/projects/org%2Fmono/repository/archive.tar.gz?sha=SHA#path:/packages/lab
      nested: https://codeload.github.com/org/mono/tar.gz/SHA#path:nested

  lab@https://gitlab.com/api/v4/projects/org%2Fmono/repository/archive.tar.gz?sha=SHA#path:/packages/lab: {}

  nested@https://codeload.github.com/org/mono/tar.gz/SHA#path:nested: {}

  react@18.2.0: {}

  root@https://codeload.github.com/org/mono/tar.gz/SHA: {}

  ui@https://codeload.github.com/org/mono/tar.gz/SHA#path:/packages/ui(react@18.2.0):
    dependencies:
      react: 18.2.0
"#
        .replace("SHA", SHA),
    )
    .unwrap();
    let written_path = dir.path().join("written.yaml");
    write(
        &written_path,
        &parse(&lockfile_path).unwrap(),
        &PackageJson::default(),
    )
    .unwrap();

    for path in [&lockfile_path, &written_path] {
        let graph = parse(path).unwrap();
        let is_key = |key: &str| graph.packages.contains_key(key);
        let direct = |name: &str| {
            let dep = graph.importers["."]
                .iter()
                .find(|d| d.name == name)
                .unwrap();
            &graph.packages[&dep.dep_path]
        };
        let ui = direct("ui");
        assert_eq!(ui.dependencies["react"], "18.2.0", "{path:?}");
        let host = direct("host");
        let transitive = |name: &str| {
            &graph.packages[&crate::resolve_dep_edge(name, &host.dependencies[name], is_key)
                .unwrap_or_else(|| panic!("host's {name} edge must land on a package: {path:?}"))]
        };
        for (pkg, repo, subpath) in [
            (
                direct("aliased"),
                "https://github.com/org/mono.git",
                "nested",
            ),
            (
                direct("cloned"),
                "ssh://git@git.example.com/org/tools.git",
                "cli",
            ),
            (ui, "https://github.com/org/mono.git", "packages/ui"),
            (
                transitive("nested"),
                "https://github.com/org/mono.git",
                "nested",
            ),
            (
                transitive("lab"),
                "https://gitlab.com/org/mono.git",
                "packages/lab",
            ),
        ] {
            let Some(LocalSource::Git(git)) = &pkg.local_source else {
                panic!("{} must be a git source: {:?}", pkg.name, pkg.local_source);
            };
            assert_eq!(
                (
                    git.url.as_str(),
                    git.resolved.as_str(),
                    git.subpath.as_deref()
                ),
                (repo, SHA, Some(subpath)),
                "{path:?}"
            );
        }
        for name in ["renamed", "root"] {
            assert!(
                matches!(
                    direct(name).local_source,
                    Some(LocalSource::RemoteTarball(_))
                ),
                "an archive with no path stays an archive: {name} in {path:?}"
            );
        }
    }
}

/// A directory's name can hold the parentheses that hold a key's peers, and a
/// peer can be a directory itself.
#[test]
fn a_git_directory_is_told_from_the_peers_after_it() {
    let dir = tempfile::tempdir().unwrap();
    let lockfile_path = dir.path().join("pnpm-lock.yaml");
    std::fs::write(
        &lockfile_path,
        r#"lockfileVersion: '9.0'

importers:

  .:
    dependencies:
      cli:
        specifier: git+ssh://git@git.example.com/org/tools.git#path:/(dev)/cli
        version: CLI
      host:
        specifier: ^1.0.0
        version: 1.0.0(cli@CLI)(kit@KIT(react@18.2.0))
      kit:
        specifier: github:org/mono#78e559b&path:/apps/(web)/kit
        version: KIT(react@18.2.0)
      react:
        specifier: ^18.0.0
        version: 18.2.0

packages:

  cli@CLI:
    resolution: {commit: 78e559baa908942097330f7967dfbf623ebc2529, path: /(dev)/cli, repo: ssh://git@git.example.com/org/tools.git, type: git}
    version: 5.0.0

  host@1.0.0:
    resolution: {integrity: sha512-host}
    peerDependencies:
      cli: '*'
      kit: '*'

  kit@KIT:
    resolution: {path: /apps/(web)/kit, tarball: https://codeload.github.com/org/mono/tar.gz/78e559b}
    version: 2.0.0
    peerDependencies:
      react: '*'

  react@18.2.0:
    resolution: {integrity: sha512-react}

snapshots:

  cli@CLI: {}

  host@1.0.0(cli@CLI)(kit@KIT(react@18.2.0)):
    dependencies:
      cli: CLI
      kit: KIT(react@18.2.0)

  kit@KIT(react@18.2.0):
    dependencies:
      react: 18.2.0

  react@18.2.0: {}
"#
        .replace(
            "CLI",
            "git+ssh://git@git.example.com/org/tools.git#78e559baa908942097330f7967dfbf623ebc2529&path:/(dev)/cli",
        )
        .replace(
            "KIT",
            "https://codeload.github.com/org/mono/tar.gz/78e559b#path:/apps/(web)/kit",
        ),
    )
    .unwrap();
    let written_path = dir.path().join("written.yaml");
    let graph = parse(&lockfile_path).unwrap();
    write(&written_path, &graph, &PackageJson::default()).unwrap();

    for path in [&lockfile_path, &written_path] {
        let graph = parse(path).unwrap();
        let direct = |name: &str| {
            let dep = graph.importers["."]
                .iter()
                .find(|d| d.name == name)
                .unwrap();
            graph
                .packages
                .get(&dep.dep_path)
                .unwrap_or_else(|| panic!("{} is not a package: {path:?}", dep.dep_path))
        };
        let git = |name: &str| match &direct(name).local_source {
            Some(LocalSource::Git(git)) => (git.resolved.clone(), git.subpath.clone().unwrap()),
            other => panic!("{name} must be a git directory: {other:?}"),
        };
        assert_eq!(
            git("cli"),
            (
                "78e559baa908942097330f7967dfbf623ebc2529".to_string(),
                "(dev)/cli".to_string()
            )
        );
        assert_eq!(
            git("kit"),
            ("78e559b".to_string(), "apps/(web)/kit".to_string())
        );
        assert_eq!(direct("kit").dependencies["react"], "18.2.0", "{path:?}");
        let is_key = |key: &str| graph.packages.contains_key(key);
        for peer in ["cli", "kit"] {
            assert_eq!(
                crate::resolve_dep_edge(peer, &direct("host").dependencies[peer], is_key),
                Some(direct(peer).dep_path.clone()),
                "{path:?}"
            );
        }
    }
}

proptest::proptest! {
    /// pnpm writes the directory into the key as it is, so no character in it
    /// is read as an escape or as the start of another field. Only a group in
    /// parentheses at its end is taken for a peer, by pnpm as well.
    #[test]
    fn an_archive_directory_is_read_as_pnpm_writes_it(
        segments in proptest::collection::vec("[a-zA-Z0-9 _.&%#=+:@()-]{1,6}", 1..4)
    ) {
        proptest::prop_assume!(segments.iter().all(|s| s != "." && s != ".."));
        let subpath = segments.join("/");
        proptest::prop_assume!(!subpath.ends_with(')'));
        let archive = "https://codeload.github.com/org/mono/tar.gz/78e559baa908942097330f7967dfbf623ebc2529";
        let file = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(
            file.path(),
            format!(
                r#"lockfileVersion: '9.0'

importers:

  .:
    dependencies:
      ui:
        specifier: github:org/mono
        version: '{archive}#path:/{subpath}'

packages:

  'ui@{archive}#path:/{subpath}':
    resolution: {{gitHosted: true, tarball: {archive}}}
    version: 1.0.0

snapshots:

  'ui@{archive}#path:/{subpath}': {{}}
"#
            ),
        )
        .unwrap();
        let graph = parse(file.path()).unwrap();
        let ui = &graph.packages[&graph.importers["."][0].dep_path];
        proptest::prop_assert!(
            matches!(&ui.local_source, Some(LocalSource::Git(git)) if git.subpath.as_ref() == Some(&subpath)),
            "{subpath:?} read as {:?}",
            ui.local_source
        );
    }
}

/// Regression for the transitive remote-tarball "Cannot find module"
/// crash. A *transitive* remote-tarball dep is recorded in the pnpm
/// lockfile by its resolved URL — both as its own `packages:`/`snapshots:`
/// key and inside its parent's `dependencies:` map. The linker derives
/// each parent's sibling symlink target, and the graph hasher derives its
/// child lookups, by canonicalizing that URL via `shared_local_dep_path`
/// to the FS-safe `name@url+<hash>` form. The reader must therefore key
/// the package under that same canonical form (mirroring `push_direct`
/// and a fresh resolve). Before the fix it kept the raw URL key, so the
/// package materialized at the escaped `https+++…` dir while every
/// parent's symlink targeted `url+<hash>` — the link dangled and the
/// child's content/engine taint never reached the parent's GVS hash.
#[test]
fn transitive_tarball_child_keyed_canonically_so_parent_symlink_resolves() {
    let dir = tempfile::tempdir().unwrap();
    let lockfile_path = dir.path().join("pnpm-lock.yaml");
    let url =
        "https://codeload.github.com/acme/tardep/tar.gz/9504d1f8f3293df7bfa4de72bd52df615f9f399c";
    std::fs::write(
        &lockfile_path,
        format!(
            r#"lockfileVersion: '9.0'

importers:
  .:
    dependencies:
      app:
        specifier: ^1.0.0
        version: 1.0.0

packages:
  app@1.0.0:
    resolution: {{integrity: sha512-app==}}

  tardep@{url}:
    resolution: {{gitHosted: true, integrity: sha512-tardep==, tarball: {url}}}
    version: 2.42.0

snapshots:
  app@1.0.0:
    dependencies:
      tardep: {url}

  tardep@{url}: {{}}
"#
        ),
    )
    .unwrap();

    let graph = parse(&lockfile_path).unwrap();

    // 1. The transitive tarball is keyed under the canonical hashed form,
    //    and the raw-URL key is gone.
    let canonical = crate::shared_local_dep_path("tardep", url).expect("url canonicalizes");
    assert!(canonical.starts_with("tardep@url+"), "got {canonical}");
    assert!(
        !graph.packages.contains_key(&format!("tardep@{url}")),
        "raw-URL key leaked: {:?}",
        graph.packages.keys().collect::<Vec<_>>()
    );
    assert!(graph.packages.contains_key(&canonical));

    // 2. The structural invariant the linker + hasher rely on: every
    //    child reference that canonicalizes resolves to a real package
    //    key. Before the fix `app`'s `tardep: <url>` canonicalized to a
    //    key that didn't exist, so the sibling symlink dangled.
    for (key, pkg) in &graph.packages {
        for (alias, tail) in &pkg.dependencies {
            if let Some(child) = crate::shared_local_dep_path(alias, tail) {
                assert!(
                    graph.packages.contains_key(&child),
                    "{key}'s dep {alias}@{tail} -> {child} is missing from the graph"
                );
            }
        }
    }

    // 3. The hasher no longer skips the child: a change to the tarball's
    //    content fingerprint must cascade into the parent's hash. Before
    //    the fix the URL-keyed child was invisible to `app`'s deps-hash,
    //    so its fingerprint never moved `app`'s GVS path.
    let with_fp = crate::graph_hash::compute_graph_hashes_full(
        &graph,
        &|_| false,
        None,
        &|_, _| None,
        &|dp| (dp == canonical.as_str()).then(|| "fp".to_string()),
    );
    let without_fp = crate::graph_hash::compute_graph_hashes_full(
        &graph,
        &|_| false,
        None,
        &|_, _| None,
        &|_| None,
    );
    assert_ne!(
        with_fp.node_hash["app@1.0.0"], without_fp.node_hash["app@1.0.0"],
        "transitive tarball child fingerprint must cascade into the parent's graph hash"
    );
}

/// Fresh-resolve companion to `url_dep_path_round_trips_with_pnpm_version_field`.
///
/// When the resolver promotes a hosted-git dep to a codeload tarball it
/// stores the package under the *hashed* `name@url+<hash>` dep_path (not
/// the bare URL), so the writer's `url_keyed` heuristic is false. pnpm
/// still records these as `name@<codeload-url>` with a `version:` field
/// and `resolution: {gitHosted: true, integrity, tarball}`. This drives
/// a resolver-shaped graph through `write` and asserts that shape —
/// without it a fresh `aube install` emits the `<url>.git#<sha>` /
/// `type: git` form and drifts from pnpm.
#[test]
fn fresh_resolved_codeload_tarball_writes_pnpm_version_and_resolution() {
    let dir = tempfile::tempdir().unwrap();
    let lockfile_path = dir.path().join("pnpm-lock.yaml");

    let codeload = "https://codeload.github.com/xmppo/node-expat/tar.gz/78e559baa908942097330f7967dfbf623ebc2529".to_string();
    let remote = LocalSource::RemoteTarball(crate::RemoteTarballSource {
        url: codeload.clone(),
        integrity: "sha512-nodeexpat==".to_string(),
        git_hosted: true,
    });
    // The resolver keys the package by the hashed `name@url+<hash>` form.
    let node_expat_dp = remote.dep_path("node-expat");
    assert!(
        node_expat_dp.starts_with("node-expat@url+"),
        "sanity: resolver dep_path is the hashed url form, got {node_expat_dp}"
    );
    // The hashed tail is what the parent records as its dep value, and
    // what must NOT leak into the written lockfile.
    let node_expat_tail = node_expat_dp
        .strip_prefix("node-expat@")
        .unwrap()
        .to_string();

    let mut packages = BTreeMap::new();
    packages.insert(
        node_expat_dp.clone(),
        LockedPackage {
            name: "node-expat".to_string(),
            version: "2.4.3".to_string(),
            dep_path: node_expat_dp.clone(),
            local_source: Some(remote),
            ..Default::default()
        },
    );
    packages.insert(
        "xml2json@0.12.0".to_string(),
        LockedPackage {
            name: "xml2json".to_string(),
            version: "0.12.0".to_string(),
            integrity: Some("sha512-xml2json==".to_string()),
            dep_path: "xml2json@0.12.0".to_string(),
            dependencies: BTreeMap::from([("node-expat".to_string(), node_expat_tail.clone())]),
            ..Default::default()
        },
    );

    let mut importers = BTreeMap::new();
    importers.insert(
        ".".to_string(),
        vec![DirectDep {
            name: "xml2json".to_string(),
            dep_path: "xml2json@0.12.0".to_string(),
            dep_type: DepType::Production,
            specifier: Some("^0.12.0".to_string()),
        }],
    );

    let graph = LockfileGraph {
        importers,
        packages,
        ..Default::default()
    };
    let manifest = PackageJson {
        name: Some("root".to_string()),
        version: Some("0.0.0".to_string()),
        dependencies: BTreeMap::from([("xml2json".to_string(), "^0.12.0".to_string())]),
        ..PackageJson::default()
    };

    write(&lockfile_path, &graph, &manifest).unwrap();
    let written = std::fs::read_to_string(&lockfile_path).unwrap();

    // Keyed by the bare codeload URL (pnpm parity), never the hashed
    // form and never the `.git#<sha>` form.
    assert!(
        written.contains(&format!("node-expat@{codeload}:")),
        "expected codeload-keyed entry, got:\n{written}"
    );
    assert!(
        !written.contains(&node_expat_tail),
        "internal hashed dep_path leaked into the lockfile:\n{written}"
    );
    assert!(
        !written.contains(".git#"),
        "git-url form must be promoted to codeload tarball:\n{written}"
    );
    // pnpm records the real semver next to the tarball resolution.
    assert!(
        written.contains("    version: 2.4.3"),
        "missing `version:` on the codeload entry:\n{written}"
    );
    assert!(
        written.contains(&format!(
            "resolution: {{gitHosted: true, integrity: sha512-nodeexpat==, tarball: {codeload}}}"
        )),
        "missing/incorrect codeload resolution block:\n{written}"
    );
    // The parent references it by the bare codeload URL.
    assert!(
        written.contains(&format!("node-expat: {codeload}")),
        "parent must reference the codeload URL:\n{written}"
    );

    // And it survives a re-parse onto `tarball_url` (drift-free). The
    // written lockfile carries the codeload URL key (asserted above), but
    // re-parse canonicalizes it back to the hashed `name@url+<hash>` form
    // the resolver originally produced — so the round-trip graph matches a
    // fresh resolve and the parent's sibling symlink resolves.
    let reparsed = parse(&lockfile_path).unwrap();
    let canonical =
        crate::shared_local_dep_path("node-expat", &codeload).expect("codeload url canonicalizes");
    assert_eq!(
        canonical, node_expat_dp,
        "re-parse must reproduce the resolver's hashed dep_path"
    );
    let pkg = reparsed
        .packages
        .get(&canonical)
        .expect("codeload entry survives round-trip under canonical key");
    assert_eq!(pkg.version, "2.4.3");
    assert_eq!(pkg.tarball_url.as_deref(), Some(codeload.as_str()));
}

/// A git / remote-tarball dep that is *also* used as a peer must render
/// its peer suffix as the resolved spec, never aube's internal FS-safe
/// hashed dep_path. pnpm writes
/// `request-promise-core@1.1.4(request@https://codeload.…/tar.gz/<sha>)`,
/// not `(request@url+<hash>)` — the latter is only an in-memory key. The
/// writer translates hashed→spec and the reader re-derives spec→hashed so
/// a round-trip is a fixed point (a divergence would re-key every install
/// and churn the lockfile).
#[test]
fn git_tarball_peer_suffix_renders_as_spec_and_round_trips() {
    let dir = tempfile::tempdir().unwrap();
    let lockfile_path = dir.path().join("pnpm-lock.yaml");

    let codeload =
        "https://codeload.github.com/owner/request/tar.gz/abcdef1234567890abcdef1234567890abcdef12"
            .to_string();
    let remote = LocalSource::RemoteTarball(crate::RemoteTarballSource {
        url: codeload.clone(),
        integrity: "sha512-request==".to_string(),
        git_hosted: true,
    });
    // Resolver-internal keys: the tarball is hashed, registry packages that
    // peer with it carry the hashed suffix.
    let request_dp = remote.dep_path("request");
    let request_tail = request_dp.strip_prefix("request@").unwrap().to_string();
    assert!(
        request_tail.starts_with("url+"),
        "sanity: hashed tarball tail, got {request_tail}"
    );
    let core_key = format!("request-promise-core@1.1.4({request_dp})");
    let rp_key = format!("request-promise@4.2.6({request_dp})");

    let mut packages = BTreeMap::new();
    packages.insert(
        request_dp.clone(),
        LockedPackage {
            name: "request".to_string(),
            version: "2.88.2".to_string(),
            dep_path: request_dp.clone(),
            local_source: Some(remote),
            ..Default::default()
        },
    );
    packages.insert(
        core_key.clone(),
        LockedPackage {
            name: "request-promise-core".to_string(),
            version: "1.1.4".to_string(),
            integrity: Some("sha512-core==".to_string()),
            dep_path: core_key.clone(),
            peer_dependencies: BTreeMap::from([("request".to_string(), "^2.34".to_string())]),
            dependencies: BTreeMap::from([("request".to_string(), request_tail.clone())]),
            ..Default::default()
        },
    );
    packages.insert(
        rp_key.clone(),
        LockedPackage {
            name: "request-promise".to_string(),
            version: "4.2.6".to_string(),
            integrity: Some("sha512-rp==".to_string()),
            dep_path: rp_key.clone(),
            peer_dependencies: BTreeMap::from([("request".to_string(), "^2.34".to_string())]),
            dependencies: BTreeMap::from([
                ("request".to_string(), request_tail.clone()),
                // pnpm references the peer-bearing sibling by its
                // contextualized (hashed, in-memory) tail.
                (
                    "request-promise-core".to_string(),
                    format!("1.1.4({request_dp})"),
                ),
            ]),
            ..Default::default()
        },
    );

    let graph = LockfileGraph {
        packages,
        ..Default::default()
    };
    let manifest = PackageJson {
        name: Some("root".to_string()),
        version: Some("0.0.0".to_string()),
        ..PackageJson::default()
    };

    write(&lockfile_path, &graph, &manifest).unwrap();
    let written = std::fs::read_to_string(&lockfile_path).unwrap();

    // Snapshot keys + embedded dep values render the suffix as the spec.
    assert!(
        written.contains(&format!("request-promise-core@1.1.4(request@{codeload}):")),
        "core snapshot key suffix not rendered as spec:\n{written}"
    );
    assert!(
        written.contains(&format!("request-promise@4.2.6(request@{codeload}):")),
        "request-promise snapshot key suffix not rendered as spec:\n{written}"
    );
    assert!(
        written.contains(&format!("request-promise-core: 1.1.4(request@{codeload})")),
        "embedded dep-value suffix not rendered as spec:\n{written}"
    );
    // The internal hashed form must never leak into the file.
    assert!(
        !written.contains(&request_tail),
        "internal hashed dep_path leaked into the lockfile:\n{written}"
    );

    // Reader re-derives the hashed suffix: keys match a fresh resolve, so a
    // re-install reads its own (or pnpm's) lockfile as a fixed point.
    let reparsed = parse(&lockfile_path).unwrap();
    assert!(
        reparsed.packages.contains_key(&core_key),
        "reader must normalize the spec suffix back to the hashed key; got keys: {:?}",
        reparsed.packages.keys().collect::<Vec<_>>()
    );
    assert!(
        reparsed.packages.contains_key(&rp_key),
        "reader must normalize request-promise's hashed key"
    );
    let rp = reparsed.packages.get(&rp_key).unwrap();
    assert_eq!(
        rp.dependencies
            .get("request-promise-core")
            .map(String::as_str),
        Some(format!("1.1.4({request_dp})").as_str()),
        "reader must normalize the embedded dep-value suffix: {:?}",
        rp.dependencies
    );
}

#[test]
fn direct_url_importer_strips_peer_suffix_from_fetch_url() {
    // Regression: when a direct dep's importer `version:` is a
    // tarball URL *with* a pnpm peer-context suffix
    // (`(peer@ver)`), the parser used to bake the whole string
    // into `RemoteTarballSource.url`, so the install path fetched
    // `…/tar.gz/SHA(peer@ver)` and hit a 404.
    let dir = tempfile::tempdir().unwrap();
    let lockfile_path = dir.path().join("pnpm-lock.yaml");
    std::fs::write(
            &lockfile_path,
            r#"
lockfileVersion: '9.0'

importers:
  .:
    dependencies:
      dep-a:
        specifier: github:owner/dep-a#abcdef1234567890abcdef1234567890abcdef12
        version: https://codeload.github.com/owner/dep-a/tar.gz/abcdef1234567890abcdef1234567890abcdef12(encoding@0.1.13)

packages:
  dep-a@https://codeload.github.com/owner/dep-a/tar.gz/abcdef1234567890abcdef1234567890abcdef12:
    resolution: {tarball: https://codeload.github.com/owner/dep-a/tar.gz/abcdef1234567890abcdef1234567890abcdef12}
    version: 1.0.0

  encoding@0.1.13:
    resolution: {integrity: sha512-enc}

snapshots:
  dep-a@https://codeload.github.com/owner/dep-a/tar.gz/abcdef1234567890abcdef1234567890abcdef12(encoding@0.1.13):
    dependencies:
      encoding: 0.1.13

  encoding@0.1.13: {}
"#,
        )
        .unwrap();

    let graph = parse(&lockfile_path).unwrap();
    let clean_url =
        "https://codeload.github.com/owner/dep-a/tar.gz/abcdef1234567890abcdef1234567890abcdef12";

    let dep_a = graph
        .packages
        .values()
        .find(|pkg| pkg.name == "dep-a")
        .expect("dep-a present after parse");
    match dep_a.local_source.as_ref() {
        Some(LocalSource::RemoteTarball(t)) => {
            assert_eq!(
                t.url, clean_url,
                "peer suffix leaked into RemoteTarballSource.url — fetch would 404"
            );
        }
        other => panic!("expected RemoteTarball, got {other:?}"),
    }
    // The snapshot carrying the peer suffix shouldn't produce a
    // second entry — that would round-trip as a stray packages
    // block.
    let dep_a_entries: Vec<_> = graph
        .packages
        .values()
        .filter(|p| p.name == "dep-a")
        .collect();
    assert_eq!(
        dep_a_entries.len(),
        1,
        "exactly one dep-a entry expected (suffix'd snapshot should fold into the local)"
    );
    // Transitive deps declared on the peer-context'd snapshot flow
    // onto the local package.
    assert_eq!(
        dep_a.dependencies.get("encoding"),
        Some(&"0.1.13".to_string())
    );
}

#[test]
fn test_write_and_reparse_roundtrip() {
    let dir = tempfile::tempdir().unwrap();
    let lockfile_path = dir.path().join("pnpm-lock.yaml");

    // Build a graph
    let mut packages = BTreeMap::new();
    let mut foo_deps = BTreeMap::new();
    foo_deps.insert("bar".to_string(), "2.0.0".to_string());
    packages.insert(
        "foo@1.0.0".to_string(),
        LockedPackage {
            name: "foo".to_string(),
            version: "1.0.0".to_string(),
            integrity: Some("sha512-abc123==".to_string()),
            dependencies: foo_deps,
            dep_path: "foo@1.0.0".to_string(),
            ..Default::default()
        },
    );
    packages.insert(
        "bar@2.0.0".to_string(),
        LockedPackage {
            name: "bar".to_string(),
            version: "2.0.0".to_string(),
            integrity: Some("sha512-def456==".to_string()),
            dependencies: BTreeMap::new(),
            dep_path: "bar@2.0.0".to_string(),
            ..Default::default()
        },
    );

    let mut importers = BTreeMap::new();
    importers.insert(
        ".".to_string(),
        vec![DirectDep {
            name: "foo".to_string(),
            dep_path: "foo@1.0.0".to_string(),
            dep_type: DepType::Production,
            specifier: Some("^1.0.0".to_string()),
        }],
    );

    let graph = LockfileGraph {
        importers,
        packages,
        ..Default::default()
    };

    let mut deps = BTreeMap::new();
    deps.insert("foo".to_string(), "^1.0.0".to_string());
    let manifest = PackageJson {
        name: Some("test".to_string()),
        version: Some("0.0.0".to_string()),
        dependencies: deps,
        dev_dependencies: BTreeMap::new(),
        peer_dependencies: BTreeMap::new(),
        optional_dependencies: BTreeMap::new(),
        update_config: None,
        scripts: BTreeMap::new(),
        engines: Default::default(),
        dev_engines: None,
        workspaces: None,
        bundled_dependencies: None,
        extra: BTreeMap::new(),
    };

    write(&lockfile_path, &graph, &manifest).unwrap();

    // Re-parse and verify
    let reparsed = parse(&lockfile_path).unwrap();
    assert_eq!(reparsed.packages.len(), 2);
    assert_eq!(
        reparsed.packages.get("foo@1.0.0").unwrap().integrity,
        Some("sha512-abc123==".to_string())
    );
    assert_eq!(
        reparsed
            .packages
            .get("foo@1.0.0")
            .unwrap()
            .dependencies
            .get("bar")
            .unwrap(),
        "2.0.0"
    );

    let root_deps = reparsed.importers.get(".").unwrap();
    assert_eq!(root_deps.len(), 1);
    assert_eq!(root_deps[0].name, "foo");
    assert_eq!(root_deps[0].dep_type, DepType::Production);
}

/// pnpm 9 to 11 record `Object.entries` of a package's declared `engines`,
/// minus the entries whose value is exactly `*`, each value as declared: a
/// legacy array by index, a string one character per entry, a number or a
/// nested map as is. pnpm 12 records the string ranges of the object form.
/// Either way the lockfile reads back to what was written.
#[test]
fn engines_are_recorded_as_the_pnpm_major_records_each_declared_shape() {
    use serde_json::json;
    // (package, declared, what pnpm 9 to 11 write, what pnpm 12 writes),
    // measured against pnpm 9.15.9, 10.34.10, 11.29.1 and 12.30.1.
    let shapes = [
        (
            "array",
            json!(["node >= 0.8", "npm >= 1"]),
            Some("{'0': node >= 0.8, '1': npm >= 1}"),
            None,
        ),
        (
            "indexed",
            json!({"0": "node >= 0.8.0"}),
            Some("{'0': node >= 0.8.0}"),
            Some("{'0': node >= 0.8.0}"),
        ),
        (
            "object",
            json!({"npm": ">=6", "node": ">=14"}),
            Some("{node: '>=14', npm: '>=6'}"),
            Some("{node: '>=14', npm: '>=6'}"),
        ),
        (
            "star",
            json!({"node": "*", "npm": ">=6"}),
            Some("{npm: '>=6'}"),
            Some("{npm: '>=6'}"),
        ),
        ("all-star", json!({"node": "*"}), None, None),
        (
            "mixed",
            json!({"node": ">=4", "npm": 3, "strict": true, "yarn": null}),
            Some("{node: '>=4', npm: 3, strict: true, yarn: null}"),
            Some("{node: '>=4'}"),
        ),
        (
            "nested",
            json!({"node": ">=4", "cordovaDependencies": {"1.0.0": {"cordova": ">=3.1.0"}, "0.2.3": {"cordova": ">=2"}}}),
            Some(
                "{cordovaDependencies: {0.2.3: {cordova: '>=2'}, 1.0.0: {cordova: '>=3.1.0'}}, node: '>=4'}",
            ),
            Some("{node: '>=4'}"),
        ),
        (
            "string",
            json!("node >= 0.10"),
            Some(
                "{'0': n, '1': o, '2': d, '3': e, '4': ' ', '5': '>', '6': '=', '7': ' ', '8': '0', '9': ., '10': '1', '11': '0'}",
            ),
            None,
        ),
    ];
    let packages: BTreeMap<_, _> = shapes
        .iter()
        .map(|(name, declared, _, _)| {
            (
                format!("{name}@1.0.0"),
                LockedPackage {
                    name: name.to_string(),
                    version: "1.0.0".to_string(),
                    integrity: Some(format!("sha512-{name}")),
                    dep_path: format!("{name}@1.0.0"),
                    engines: serde_json::from_value(declared.clone()).unwrap(),
                    ..Default::default()
                },
            )
        })
        .collect();
    let graph = LockfileGraph {
        packages,
        ..Default::default()
    };
    let manifest = PackageJson {
        name: Some("eng".to_string()),
        version: Some("0.0.0".to_string()),
        ..Default::default()
    };
    let written = |graph: &LockfileGraph, dir: &Path| {
        let out = dir.join("pnpm-lock.yaml");
        write(&out, graph, &manifest).unwrap();
        std::fs::read_to_string(out).unwrap()
    };
    // The writer reads the pnpm major from the engine context; put it back
    // whatever happens.
    struct Restore(bool);
    impl Drop for Restore {
        fn drop(&mut self) {
            let verbatim = self.0;
            aube_util::update_engine_context(|c| c.pnpm_engines_verbatim = verbatim);
        }
    }
    let _restore = Restore(aube_util::engine_context().pnpm_engines_verbatim);
    for (verbatim, pnpm) in [(true, "pnpm 9 to 11"), (false, "pnpm 12")] {
        aube_util::update_engine_context(|c| c.pnpm_engines_verbatim = verbatim);
        let dir = tempfile::tempdir().unwrap();
        let yaml = written(&graph, dir.path());
        let engines_of = |name: &str| {
            let entry = format!("  {name}@1.0.0:\n");
            let at = yaml
                .find(&entry)
                .unwrap_or_else(|| panic!("{entry}in:\n{yaml}"));
            yaml[at..]
                .lines()
                .skip(1)
                .take_while(|line| line.starts_with("    "))
                .find_map(|line| line.strip_prefix("    engines: "))
        };
        assert_eq!(
            shapes
                .iter()
                .map(|(name, ..)| (*name, engines_of(name)))
                .collect::<Vec<_>>(),
            shapes
                .iter()
                .map(|(name, _, old, new)| (*name, if verbatim { *old } else { *new }))
                .collect::<Vec<_>>(),
            "{pnpm}: (package, `engines:` written) in:\n{yaml}"
        );
        let reparsed = parse(&dir.path().join("pnpm-lock.yaml")).unwrap();
        assert_eq!(
            written(&reparsed, tempfile::tempdir().unwrap().path()),
            yaml,
            "{pnpm}: rewriting the parsed lockfile changed it"
        );
    }
}

/// pnpm 9 puts what a project depends on first, by kind. Later pnpm sorts by name.
#[test]
fn a_projects_sections_are_in_the_order_of_its_pnpm() {
    let dependencies =
        "    dependencies:\n      a:\n        specifier: 1.0.0\n        version: 1.0.0\n";
    let meta = "    dependenciesMeta:\n      a:\n        injected: true\n";
    let dev = "    devDependencies:\n      b:\n        specifier: 1.0.0\n        version: 1.0.0\n";
    let optional =
        "    optionalDependencies:\n      c:\n        specifier: 1.0.0\n        version: 1.0.0\n";
    let publish = "    publishDirectory: dist\n";
    let lock = |sections: [&str; 5]| {
        format!(
            r"lockfileVersion: '9.0'

settings:
  autoInstallPeers: true
  excludeLinksFromLockfile: false

importers:

  .:
{}
packages:

  a@1.0.0:
    resolution: {{integrity: sha512-a}}

  b@1.0.0:
    resolution: {{integrity: sha512-b}}

  c@1.0.0:
    resolution: {{integrity: sha512-c}}

snapshots:

  a@1.0.0: {{}}

  b@1.0.0: {{}}

  c@1.0.0:
    optional: true
",
            sections.concat()
        )
    };
    let manifest: PackageJson = serde_json::from_str(
        r#"{
            "name": "root",
            "dependencies": { "a": "1.0.0" },
            "devDependencies": { "b": "1.0.0" },
            "optionalDependencies": { "c": "1.0.0" },
            "dependenciesMeta": { "a": { "injected": true } }
        }"#,
    )
    .unwrap();
    struct Restore;
    impl Drop for Restore {
        fn drop(&mut self) {
            aube_util::update_engine_context(|c| c.pnpm_puts_dependencies_first = false);
        }
    }
    let _restore = Restore;
    let by_name = lock([dependencies, meta, dev, optional, publish]);
    let by_kind = lock([dependencies, optional, dev, meta, publish]);
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("pnpm-lock.yaml");
    for (first, expected) in [(true, &by_kind), (false, &by_name)] {
        aube_util::update_engine_context(|c| c.pnpm_puts_dependencies_first = first);
        for read in [&by_kind, &by_name] {
            std::fs::write(&path, read).unwrap();
            write(&path, &parse(&path).unwrap(), &manifest).unwrap();
            let written = std::fs::read_to_string(&path).unwrap();
            assert_eq!(&written, expected, "dependencies first: {first}");
        }
    }
}

/// pnpm records the declared `bundledDependencies` on the `packages:` entry,
/// after `peerDependencies`: the names, or `true`, and a declared empty list
/// only before pnpm 11.19.0. The snapshot never carries it. A lockfile an older
/// Nub wrote, with the names on the snapshot, still reads.
#[test]
fn bundled_dependencies_are_recorded_on_the_package_entry_as_declared() {
    use crate::BundledDeclaration::{All, Empty, Names};
    let shapes = [
        ("listed", vec!["inner".to_string()], Names),
        ("all", Vec::new(), All),
        ("empty", Vec::new(), Empty),
        ("none", Vec::new(), Names),
    ];
    let packages: BTreeMap<_, _> = shapes
        .iter()
        .map(|(name, names, declared)| {
            (
                format!("{name}@1.0.0"),
                LockedPackage {
                    name: name.to_string(),
                    version: "1.0.0".to_string(),
                    integrity: Some(format!("sha512-{name}")),
                    dep_path: format!("{name}@1.0.0"),
                    peer_dependencies: BTreeMap::from([("peer".to_string(), "*".to_string())]),
                    bundled_dependencies: names.clone(),
                    bundled_dependencies_declared: *declared,
                    ..Default::default()
                },
            )
        })
        .collect();
    let graph = LockfileGraph {
        packages,
        ..Default::default()
    };
    let manifest = PackageJson {
        name: Some("root".to_string()),
        ..Default::default()
    };
    struct Restore;
    impl Drop for Restore {
        fn drop(&mut self) {
            aube_util::update_engine_context(|c| c.pnpm_records_empty_bundled_dependencies = false);
        }
    }
    let _restore = Restore;
    for (pnpm, records_empty) in [("pnpm before 11.19.0", true), ("pnpm 11.19.0", false)] {
        aube_util::update_engine_context(|c| {
            c.pnpm_records_empty_bundled_dependencies = records_empty
        });
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("pnpm-lock.yaml");
        write(&out, &graph, &manifest).unwrap();
        let yaml = std::fs::read_to_string(&out).unwrap();
        let entry = |name: &str, bundled: &str| {
            format!(
                "  {name}@1.0.0:\n    resolution: {{integrity: sha512-{name}}}\n    peerDependencies:\n      peer: '*'\n{bundled}\n"
            )
        };
        let empty = if records_empty {
            "    bundledDependencies: []\n"
        } else {
            ""
        };
        for expected in [
            entry("listed", "    bundledDependencies:\n      - inner\n"),
            entry("all", "    bundledDependencies: true\n"),
            entry("empty", empty),
            entry("none", ""),
        ] {
            assert!(
                yaml.contains(&expected),
                "{pnpm}: want\n{expected}in\n{yaml}"
            );
        }
        let snapshots = &yaml[yaml.find("\nsnapshots:").unwrap()..];
        assert!(
            !snapshots.contains("bundledDependencies"),
            "{pnpm}: a snapshot carries `bundledDependencies`:\n{yaml}"
        );
        let reparsed = parse(&out).unwrap();
        let read: Vec<_> = shapes
            .iter()
            .map(|(name, _, _)| {
                let pkg = &reparsed.packages[&format!("{name}@1.0.0")];
                (
                    pkg.bundled_dependencies.clone(),
                    pkg.bundled_dependencies_declared,
                )
            })
            .collect();
        let empty_read = if records_empty { Empty } else { Names };
        assert_eq!(
            read,
            [
                (vec!["inner".to_string()], Names),
                (Vec::new(), All),
                (Vec::new(), empty_read),
                (Vec::new(), Names),
            ],
            "{pnpm}: (names, declaration) read back"
        );
        let again = dir.path().join("again").join("pnpm-lock.yaml");
        std::fs::create_dir_all(again.parent().unwrap()).unwrap();
        write(&again, &reparsed, &manifest).unwrap();
        assert_eq!(
            std::fs::read_to_string(&again).unwrap(),
            yaml,
            "{pnpm}: rewriting the parsed lockfile changed it"
        );
    }

    let dir = tempfile::tempdir().unwrap();
    let older = dir.path().join("pnpm-lock.yaml");
    std::fs::write(
        &older,
        "lockfileVersion: '9.0'\n\nimporters:\n\n  .: {}\n\npackages:\n\n  listed@1.0.0:\n    resolution: {integrity: sha512-listed}\n\nsnapshots:\n\n  listed@1.0.0:\n    bundledDependencies:\n      - inner\n",
    )
    .unwrap();
    assert_eq!(
        parse(&older).unwrap().packages["listed@1.0.0"].bundled_dependencies,
        ["inner"],
        "the names an older Nub recorded on the snapshot"
    );
}

/// pnpm writes every map under the key `resolution` or `engines` in flow
/// form, so a dependency of either name is a flow map in `importers:` too
/// (measured, pnpm 9 to 12).
#[test]
fn a_dependency_named_engines_or_resolution_is_a_flow_map_as_pnpm_writes_it() {
    let names = ["engines", "resolution"];
    let packages = names
        .iter()
        .map(|name| {
            (
                format!("{name}@1.0.0"),
                LockedPackage {
                    name: name.to_string(),
                    version: "1.0.0".to_string(),
                    integrity: Some(format!("sha512-{name}")),
                    dep_path: format!("{name}@1.0.0"),
                    engines: [("node", ">=4")].into_iter().collect(),
                    ..Default::default()
                },
            )
        })
        .collect();
    let deps = names.iter().map(|name| DirectDep {
        name: name.to_string(),
        dep_path: format!("{name}@1.0.0"),
        dep_type: DepType::Production,
        specifier: Some("^1.0.0".to_string()),
    });
    let graph = LockfileGraph {
        importers: BTreeMap::from([(".".to_string(), deps.collect())]),
        packages,
        ..Default::default()
    };
    let manifest = PackageJson {
        name: Some("root".to_string()),
        dependencies: names
            .iter()
            .map(|name| (name.to_string(), "^1.0.0".to_string()))
            .collect(),
        ..Default::default()
    };
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("pnpm-lock.yaml");
    write(&out, &graph, &manifest).unwrap();
    let yaml = std::fs::read_to_string(&out).unwrap();
    for name in names {
        assert!(
            yaml.contains(&format!(
                "      {name}: {{specifier: ^1.0.0, version: 1.0.0}}\n"
            )),
            "importer dependency `{name}` is a flow map, as pnpm writes it:\n{yaml}"
        );
        assert!(
            yaml.contains(&format!(
                "  {name}@1.0.0:\n    resolution: {{integrity: sha512-{name}}}\n    engines: {{node: '>=4'}}\n"
            )),
            "the `{name}` package entry keeps flow `resolution` and `engines`:\n{yaml}"
        );
    }
    let reparsed = parse(&out).unwrap();
    assert_eq!(reparsed.importers["."].len(), 2, "{yaml}");
}

/// A version range with a comma is one value in a block map and several inside
/// `{…}`, and a deprecation notice can hold lines that look like YAML. Either
/// one used to produce a lockfile that no tool could read again (terser@5.3.6).
#[test]
fn text_that_looks_like_yaml_survives_a_write() {
    let deprecated = "Please use:\n- foo\n\nengines:\n  node: 1";
    let dep_path = "terser@5.3.6".to_string();
    let pkg = LockedPackage {
        name: "terser".to_string(),
        version: "5.3.6".to_string(),
        integrity: Some("sha512-terser".to_string()),
        dep_path: dep_path.clone(),
        engines: [
            ("node", "^10.0.0,^11.0.0,>=14.0.0"),
            ("npm", "6.x, 7.x || [8]"),
        ]
        .into_iter()
        .collect(),
        os: ["linux, darwin".to_string()].into_iter().collect(),
        extra_meta: BTreeMap::from([("deprecated".to_string(), deprecated.into())]),
        ..Default::default()
    };
    let graph = LockfileGraph {
        packages: BTreeMap::from([(dep_path.clone(), pkg.clone())]),
        ..Default::default()
    };
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("pnpm-lock.yaml");
    write(&out, &graph, &PackageJson::default()).unwrap();

    let yaml = std::fs::read_to_string(&out).unwrap();
    let read = parse(&out).unwrap_or_else(|e| panic!("{e}\n{yaml}"));
    let read = &read.packages[&dep_path];
    assert_eq!(read.engines, pkg.engines, "{yaml}");
    assert_eq!(read.os, pkg.os, "{yaml}");
    assert_eq!(read.extra_meta["deprecated"], deprecated, "{yaml}");
}

/// pnpm records the registry `deprecated:` reason on `packages:`
/// entries, placed after `engines`/`cpu`/`os`/`libc` and before
/// `hasBin` (verified against pnpm v11 output for `coffee-script` /
/// `fsevents` / `request`). aube carries the reason on
/// `LockedPackage::extra_meta["deprecated"]` so the reader and writer
/// round-trip it instead of dropping the field on a parse/write cycle.
#[test]
fn deprecated_message_round_trips_in_pnpm_field_order() {
    let yaml = r#"lockfileVersion: '9.0'

settings:
  autoInstallPeers: true
  excludeLinksFromLockfile: false

importers:

  .:
    dependencies:
      coffee-script:
        specifier: 1.12.7
        version: 1.12.7

packages:

  coffee-script@1.12.7:
    resolution: {integrity: sha512-coffee}
    engines: {node: '>=0.8.0'}
    deprecated: CoffeeScript on NPM has moved to "coffeescript" (no hyphen)
    hasBin: true

snapshots:

  coffee-script@1.12.7: {}
"#;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("pnpm-lock.yaml");
    std::fs::write(&path, yaml).unwrap();

    // Reader: the deprecation reason lands on extra_meta verbatim.
    let graph = parse(&path).unwrap();
    let pkg = graph.packages.get("coffee-script@1.12.7").unwrap();
    assert_eq!(
        pkg.extra_meta.get("deprecated").and_then(|v| v.as_str()),
        Some(r#"CoffeeScript on NPM has moved to "coffeescript" (no hyphen)"#),
        "reader must capture deprecated into extra_meta"
    );

    // Writer: re-emit it as a plain scalar (embedded quotes and all,
    // matching pnpm), positioned after engines and before hasBin.
    let manifest = PackageJson {
        name: Some("dep-test".to_string()),
        version: Some("0.0.0".to_string()),
        dependencies: [("coffee-script".to_string(), "1.12.7".to_string())]
            .into_iter()
            .collect(),
        ..Default::default()
    };
    let out = dir.path().join("out.yaml");
    write(&out, &graph, &manifest).unwrap();
    let written = std::fs::read_to_string(&out).unwrap();

    assert!(
        written.contains(
            "    deprecated: CoffeeScript on NPM has moved to \"coffeescript\" (no hyphen)\n"
        ),
        "writer must emit the deprecated line verbatim:\n{written}"
    );
    let engines_at = written.find("engines:").expect("engines:");
    let deprecated_at = written.find("deprecated:").expect("deprecated:");
    let has_bin_at = written.find("hasBin:").expect("hasBin:");
    assert!(
        engines_at < deprecated_at && deprecated_at < has_bin_at,
        "deprecated must sit after engines and before hasBin:\n{written}"
    );

    // Round-trip: the field survives a parse → write → parse cycle.
    let reparsed = parse(&out).unwrap();
    assert_eq!(
        reparsed
            .packages
            .get("coffee-script@1.12.7")
            .unwrap()
            .extra_meta
            .get("deprecated")
            .and_then(|v| v.as_str()),
        Some(r#"CoffeeScript on NPM has moved to "coffeescript" (no hyphen)"#),
        "deprecated reason must survive a full round-trip"
    );
}

#[test]
fn test_write_prunes_time_to_direct_importer_deps() {
    let dir = tempfile::tempdir().unwrap();
    let lockfile_path = dir.path().join("pnpm-lock.yaml");

    let mut packages = BTreeMap::new();
    packages.insert(
        "foo@1.0.0".to_string(),
        LockedPackage {
            name: "foo".to_string(),
            version: "1.0.0".to_string(),
            integrity: Some("sha512-foo==".to_string()),
            dependencies: [("bar".to_string(), "2.0.0".to_string())]
                .into_iter()
                .collect(),
            dep_path: "foo@1.0.0".to_string(),
            ..Default::default()
        },
    );
    packages.insert(
        "bar@2.0.0".to_string(),
        LockedPackage {
            name: "bar".to_string(),
            version: "2.0.0".to_string(),
            integrity: Some("sha512-bar==".to_string()),
            dep_path: "bar@2.0.0".to_string(),
            ..Default::default()
        },
    );

    let graph = LockfileGraph {
        importers: [(
            ".".to_string(),
            vec![DirectDep {
                name: "foo".to_string(),
                dep_path: "foo@1.0.0".to_string(),
                dep_type: DepType::Production,
                specifier: Some("^1.0.0".to_string()),
            }],
        )]
        .into_iter()
        .collect(),
        packages,
        times: [
            (
                "foo@1.0.0".to_string(),
                "2026-01-01T00:00:00.000Z".to_string(),
            ),
            (
                "bar@2.0.0".to_string(),
                "2026-01-02T00:00:00.000Z".to_string(),
            ),
        ]
        .into_iter()
        .collect(),
        ..Default::default()
    };

    write(&lockfile_path, &graph, &PackageJson::default()).unwrap();
    let written = std::fs::read_to_string(&lockfile_path).unwrap();

    assert!(written.contains("\n  foo@1.0.0: '2026-01-01T00:00:00.000Z'\n"));
    assert!(!written.contains("'2026-01-02T00:00:00.000Z'"));
}

#[test]
fn test_write_preserves_real_name_time_for_aube_aliases() {
    let dir = tempfile::tempdir().unwrap();
    let lockfile_path = dir.path().join("aube-lock.yaml");

    let graph = LockfileGraph {
        importers: [(
            ".".to_string(),
            vec![DirectDep {
                name: "alias-pkg".to_string(),
                dep_path: "alias-pkg@1.0.0".to_string(),
                dep_type: DepType::Production,
                specifier: Some("npm:real-pkg@^1.0.0".to_string()),
            }],
        )]
        .into_iter()
        .collect(),
        packages: [(
            "alias-pkg@1.0.0".to_string(),
            LockedPackage {
                name: "alias-pkg".to_string(),
                version: "1.0.0".to_string(),
                integrity: Some("sha512-alias==".to_string()),
                dep_path: "alias-pkg@1.0.0".to_string(),
                alias_of: Some("real-pkg".to_string()),
                ..Default::default()
            },
        )]
        .into_iter()
        .collect(),
        times: [(
            "real-pkg@1.0.0".to_string(),
            "2026-01-01T00:00:00.000Z".to_string(),
        )]
        .into_iter()
        .collect(),
        ..Default::default()
    };

    write(&lockfile_path, &graph, &PackageJson::default()).unwrap();
    let written = std::fs::read_to_string(&lockfile_path).unwrap();

    assert!(written.contains("\n  alias-pkg@1.0.0: '2026-01-01T00:00:00.000Z'\n"));
    assert!(!written.contains("\n  real-pkg@1.0.0: '2026"));
}

#[test]
fn writer_preserves_workspace_importer_specifiers() {
    let dir = tempfile::tempdir().unwrap();
    let lockfile_path = dir.path().join("pnpm-lock.yaml");

    let mut packages = BTreeMap::new();
    packages.insert(
        "@dev/build-tools@1.0.0".to_string(),
        LockedPackage {
            name: "@dev/build-tools".to_string(),
            version: "1.0.0".to_string(),
            dep_path: "@dev/build-tools@1.0.0".to_string(),
            ..Default::default()
        },
    );

    let mut importers = BTreeMap::new();
    importers.insert(
        ".".to_string(),
        vec![DirectDep {
            name: "@dev/build-tools".to_string(),
            dep_path: "@dev/build-tools@1.0.0".to_string(),
            dep_type: DepType::Dev,
            specifier: Some("^1.0.0".to_string()),
        }],
    );
    importers.insert(
        "packages/public/umd/babylonjs".to_string(),
        vec![DirectDep {
            name: "@dev/build-tools".to_string(),
            dep_path: "@dev/build-tools@1.0.0".to_string(),
            dep_type: DepType::Dev,
            specifier: Some("1.0.0".to_string()),
        }],
    );

    let graph = LockfileGraph {
        importers,
        packages,
        ..Default::default()
    };

    let mut root_dev_dependencies = BTreeMap::new();
    root_dev_dependencies.insert("@dev/build-tools".to_string(), "^1.0.0".to_string());
    let manifest = PackageJson {
        name: Some("root".to_string()),
        version: Some("0.0.0".to_string()),
        dependencies: BTreeMap::new(),
        dev_dependencies: root_dev_dependencies,
        peer_dependencies: BTreeMap::new(),
        optional_dependencies: BTreeMap::new(),
        update_config: None,
        scripts: BTreeMap::new(),
        engines: Default::default(),
        dev_engines: None,
        workspaces: None,
        bundled_dependencies: None,
        extra: BTreeMap::new(),
    };

    write(&lockfile_path, &graph, &manifest).unwrap();

    let reparsed = parse(&lockfile_path).unwrap();
    let workspace_deps = reparsed
        .importers
        .get("packages/public/umd/babylonjs")
        .unwrap();
    assert_eq!(workspace_deps[0].specifier.as_deref(), Some("1.0.0"));
}

#[test]
fn overrides_round_trip_through_pnpm_lock_yaml() {
    let dir = tempfile::tempdir().unwrap();
    let lockfile_path = dir.path().join("pnpm-lock.yaml");

    let mut overrides = OverrideMap::new();
    overrides.insert("lodash".to_string(), "4.17.21".to_string());
    overrides.insert("foo".to_string(), "npm:bar@^2".to_string());

    let graph = LockfileGraph {
        importers: BTreeMap::new(),
        packages: BTreeMap::new(),
        overrides,
        ..Default::default()
    };

    let manifest = PackageJson {
        name: Some("test".to_string()),
        version: Some("0.0.0".to_string()),
        dependencies: BTreeMap::new(),
        dev_dependencies: BTreeMap::new(),
        peer_dependencies: BTreeMap::new(),
        optional_dependencies: BTreeMap::new(),
        update_config: None,
        scripts: BTreeMap::new(),
        engines: Default::default(),
        dev_engines: None,
        workspaces: None,
        bundled_dependencies: None,
        extra: BTreeMap::new(),
    };

    write(&lockfile_path, &graph, &manifest).unwrap();

    // The serialized YAML must contain an `overrides:` block — guard
    // against a future serde change silently dropping the field.
    let yaml = std::fs::read_to_string(&lockfile_path).unwrap();
    assert!(
        yaml.contains("overrides:"),
        "expected `overrides:` block in:\n{yaml}"
    );

    // In declaration order, as pnpm writes them and picks among them.
    let reparsed = parse(&lockfile_path).unwrap();
    let entries: Vec<_> = reparsed
        .overrides
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();
    assert_eq!(entries, [("lodash", "4.17.21"), ("foo", "npm:bar@^2")]);
}

/// pnpm lists a package's bundled dependencies on its `packages:` entry. Nub
/// links their commands from that list, and used to look for it only on the
/// snapshot, where its own lockfiles had it.
#[test]
fn bundled_dependencies_stay_where_pnpm_puts_them() {
    let list = "    bundledDependencies:\n      - node-pre-gyp\n      - '@s/a'\n";
    let lockfile = |package: &str, snapshot: &str| {
        format!(
            "lockfileVersion: '9.0'\n\nsettings:\n  autoInstallPeers: true\n  \
             excludeLinksFromLockfile: false\n\nimporters:\n\n  .:\n    dependencies:\n      \
             grpc:\n        specifier: 1.24.11\n        version: 1.24.11\n\npackages:\n\n  \
             grpc@1.24.11:\n    resolution: {{integrity: sha512-grpc}}\n{package}\nsnapshots:\n\n  \
             grpc@1.24.11:{snapshot}\n"
        )
    };
    let current = lockfile(list, " {}");
    let from_older_nub = lockfile("", &format!("\n{}", list.trim_end()));
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("pnpm-lock.yaml");
    for source in [&current, &from_older_nub] {
        std::fs::write(&path, source).unwrap();
        let graph = parse(&path).unwrap();
        assert_eq!(
            graph.packages["grpc@1.24.11"].bundled_dependencies,
            ["node-pre-gyp", "@s/a"],
            "{source}"
        );
        write(&path, &graph, &PackageJson::default()).unwrap();
        let written = std::fs::read_to_string(&path).unwrap();
        assert!(written == current, "from:\n{source}\nwrote:\n{written}");
    }

    let everything = current.replace(list, "    bundledDependencies: true\n");
    std::fs::write(&path, everything).unwrap();
    parse(&path).expect("pnpm also records `true`");
}

/// Top-level blocks must follow pnpm's `sortLockfileKeys` ROOT_KEYS
/// order: `catalogs:` → `overrides:` → … → `patchedDependencies:`.
/// pnpm writes `catalogs:` right after `settings:` (before `overrides:`)
/// and `patchedDependencies:` after the checksums; any other position
/// produces a gratuitous diff against pnpm's output on every install.
#[test]
fn catalogs_overrides_patched_dependencies_match_pnpm_order() {
    let dir = tempfile::tempdir().unwrap();
    let lockfile_path = dir.path().join("pnpm-lock.yaml");
    std::fs::create_dir(dir.path().join("patches")).unwrap();
    std::fs::write(
        dir.path().join("patches/lodash@4.17.21.patch"),
        "patch contents\n",
    )
    .unwrap();

    let mut overrides = OverrideMap::new();
    overrides.insert("lodash".to_string(), "4.17.21".to_string());
    let mut patched_dependencies = BTreeMap::new();
    patched_dependencies.insert(
        "lodash@4.17.21".to_string(),
        "patches/lodash@4.17.21.patch".to_string(),
    );
    let mut default_catalog = BTreeMap::new();
    default_catalog.insert(
        "react".to_string(),
        CatalogEntry {
            specifier: "^18.2.0".to_string(),
            version: "18.2.0".to_string(),
        },
    );
    let mut catalogs = BTreeMap::new();
    catalogs.insert("default".to_string(), default_catalog);

    let graph = LockfileGraph {
        overrides,
        patched_dependencies,
        catalogs,
        ..Default::default()
    };

    let manifest = PackageJson {
        name: Some("test".to_string()),
        ..Default::default()
    };

    write(&lockfile_path, &graph, &manifest).unwrap();
    let yaml = std::fs::read_to_string(&lockfile_path).unwrap();

    let catalogs_at = yaml.find("catalogs:").expect("catalogs:");
    let overrides_at = yaml.find("overrides:").expect("overrides:");
    let patched_at = yaml
        .find("patchedDependencies:")
        .expect("patchedDependencies:");
    assert!(
        catalogs_at < overrides_at && overrides_at < patched_at,
        "expected order: catalogs < overrides < patchedDependencies, got\n{yaml}"
    );
}

/// A patched dependency must serialize the way pnpm 9+ writes it
/// (ground-truthed against a pnpm@10.15.1 lockfile: a `{ hash, path }`
/// object, e.g. `is-odd@3.0.1:\n    hash: dcac…\n    path:
/// patches/is-odd@3.0.1.patch`). The importer's resolved version and
/// the `snapshots:` key carry a `(patch_hash=<hash>)` suffix, and the
/// `packages:` key stays the clean `name@version`. pnpm rejects a
/// lockfile that records the patch as a bare hash scalar or a hash-only
/// object with `ERR_PNPM_LOCKFILE_CONFIG_MISMATCH` (see
/// `patched_dependency_roundtrips_through_real_pnpm` for the captured
/// real-pnpm byte-for-byte form).
#[test]
fn patched_dependency_writes_pnpm10_hash_and_suffix_shape() {
    const HASH: &str = "82ff0b4d1c20272cdb11684045f28947472d5b8a10a04c0d972102d14815e536";
    let dir = tempfile::tempdir().unwrap();
    let lockfile_path = dir.path().join("pnpm-lock.yaml");

    let mut packages = BTreeMap::new();
    packages.insert(
        "ms@2.1.3".to_string(),
        LockedPackage {
            name: "ms".to_string(),
            version: "2.1.3".to_string(),
            integrity: Some("sha512-6FlzubTLZG3J2a/NVCAleEhjzq5oxgHyaCU9yYXvcLsvoVaHJq/s5xXI6/XXP6tz7R9xAOtHnSO/tXtF3WRTlA==".to_string()),
            dep_path: "ms@2.1.3".to_string(),
            ..Default::default()
        },
    );
    let mut importers = BTreeMap::new();
    importers.insert(
        ".".to_string(),
        vec![DirectDep {
            name: "ms".to_string(),
            dep_path: "ms@2.1.3".to_string(),
            dep_type: DepType::Production,
            specifier: Some("2.1.3".to_string()),
        }],
    );
    let mut patched_dependencies = BTreeMap::new();
    patched_dependencies.insert("ms@2.1.3".to_string(), "patches/ms@2.1.3.patch".to_string());
    let mut patched_dependency_hashes = BTreeMap::new();
    patched_dependency_hashes.insert("ms@2.1.3".to_string(), HASH.to_string());

    let graph = LockfileGraph {
        importers,
        packages,
        patched_dependencies,
        patched_dependency_hashes,
        ..Default::default()
    };
    let mut deps = BTreeMap::new();
    deps.insert("ms".to_string(), "2.1.3".to_string());
    let manifest = PackageJson {
        name: Some("test".to_string()),
        dependencies: deps,
        ..Default::default()
    };

    write(&lockfile_path, &graph, &manifest).unwrap();
    let yaml = std::fs::read_to_string(&lockfile_path).unwrap();

    // pnpm 9+ writes a `{ hash, path }` object as the
    // `patchedDependencies` value; a frozen install rejects anything
    // else (a bare hash scalar or a hash-only object) with
    // `ERR_PNPM_LOCKFILE_CONFIG_MISMATCH`.
    assert!(
        yaml.contains(&format!(
            "patchedDependencies:\n  ms@2.1.3:\n    hash: {HASH}\n    path: patches/ms@2.1.3.patch"
        )),
        "expected a {{ hash, path }} patchedDependencies entry in:\n{yaml}"
    );
    assert!(
        yaml.contains(&format!("version: 2.1.3(patch_hash={HASH})")),
        "expected importer version to carry the patch_hash suffix in:\n{yaml}"
    );
    assert!(
        yaml.contains(&format!("  ms@2.1.3(patch_hash={HASH}): {{}}")),
        "expected the snapshots key to carry the patch_hash suffix in:\n{yaml}"
    );
    assert!(
        yaml.contains("\n  ms@2.1.3:\n    resolution:"),
        "expected the packages key to stay the clean name@version in:\n{yaml}"
    );

    // Round-trip: the hash survives a re-parse. The path map is empty
    // for pnpm — the value on disk is a hash, not a path.
    let reparsed = parse(&lockfile_path).unwrap();
    assert!(
        reparsed.patched_dependencies.is_empty(),
        "pnpm reparse should leave the path map empty (the value is a hash): {:?}",
        reparsed.patched_dependencies
    );
    assert_eq!(
        reparsed.patched_dependency_hashes.get("ms@2.1.3").unwrap(),
        HASH
    );
}

/// Byte-for-byte parity with real pnpm@10.15.1's `patchedDependencies:`
/// block. The expected text was captured by running
/// `corepack pnpm@10.15.1 install` on the `patched-deps` conformance
/// fixture (`is-odd@3.0.1` patched via `patches/is-odd@3.0.1.patch`,
/// declared in `pnpm-workspace.yaml`) and reading the resulting
/// `pnpm-lock.yaml`. A bare-hash scalar (the form aube emitted before
/// this fix) made `pnpm install --frozen-lockfile` reject the lockfile
/// with `ERR_PNPM_LOCKFILE_CONFIG_MISMATCH`; the `{ hash, path }` object
/// below is the only shape pnpm accepts. This closes the gap the prior
/// nub→nub unit test missed (it asserted the bare-hash form).
#[test]
fn patched_dependency_roundtrips_through_real_pnpm() {
    // Captured from `corepack pnpm@10.15.1 install` on the patched-deps
    // fixture — the exact bytes real pnpm wrote.
    const HASH: &str = "dcac38e61b21e4c1fbc036fbd04c2c57fc5aca4d595709258e1654cf8529c5c1";
    const EXPECTED_BLOCK: &str = "patchedDependencies:\n  is-odd@3.0.1:\n    hash: dcac38e61b21e4c1fbc036fbd04c2c57fc5aca4d595709258e1654cf8529c5c1\n    path: patches/is-odd@3.0.1.patch";

    let dir = tempfile::tempdir().unwrap();
    let lockfile_path = dir.path().join("pnpm-lock.yaml");

    let mut packages = BTreeMap::new();
    packages.insert(
        "is-odd@3.0.1".to_string(),
        LockedPackage {
            name: "is-odd".to_string(),
            version: "3.0.1".to_string(),
            integrity: Some("sha512-CQpnWPrDwmP1+SMHXZhtLtJv90yiyVfluGsX5iNCVkrhQtU3TQHsUWPG9wkdk9Lgd5yNpAg9jQEo90CBaXgWMA==".to_string()),
            dep_path: "is-odd@3.0.1".to_string(),
            ..Default::default()
        },
    );
    let mut importers = BTreeMap::new();
    importers.insert(
        ".".to_string(),
        vec![DirectDep {
            name: "is-odd".to_string(),
            dep_path: "is-odd@3.0.1".to_string(),
            dep_type: DepType::Production,
            specifier: Some("3.0.1".to_string()),
        }],
    );
    let mut patched_dependencies = BTreeMap::new();
    patched_dependencies.insert(
        "is-odd@3.0.1".to_string(),
        "patches/is-odd@3.0.1.patch".to_string(),
    );
    let mut patched_dependency_hashes = BTreeMap::new();
    patched_dependency_hashes.insert("is-odd@3.0.1".to_string(), HASH.to_string());

    let graph = LockfileGraph {
        importers,
        packages,
        patched_dependencies,
        patched_dependency_hashes,
        ..Default::default()
    };
    let mut deps = BTreeMap::new();
    deps.insert("is-odd".to_string(), "3.0.1".to_string());
    let manifest = PackageJson {
        name: Some("conform-patched-deps".to_string()),
        dependencies: deps,
        ..Default::default()
    };

    write(&lockfile_path, &graph, &manifest).unwrap();
    let yaml = std::fs::read_to_string(&lockfile_path).unwrap();

    assert!(
        yaml.contains(EXPECTED_BLOCK),
        "emitted patchedDependencies block diverges from real pnpm@10.15.1; expected to find:\n{EXPECTED_BLOCK}\nin:\n{yaml}"
    );
}

/// Cross-tool (issue #15): a pnpm-authored v9 lockfile records the
/// `patchedDependencies` value as a *bare per-file hash string* (the
/// shape the current pnpm CLI writes, e.g.
/// `graceful-fs@4.2.11: 68ebc232…`). aube must read it as a hash —
/// landing in `patched_dependency_hashes`, leaving the path map empty
/// — so a `--frozen-lockfile` install does not false-drift. Modeled on
/// a real pnpm-lock.yaml block.
#[test]
fn pnpm_authored_bare_hash_patched_dependency_reads_as_hash() {
    const HASH: &str = "68ebc232025360cb3dcd3081f4067f4e9fc022ab6b6f71a3230e86c7a5b337d1";
    let yaml = format!(
        "lockfileVersion: '9.0'\n\
         \n\
         patchedDependencies:\n  \
         graceful-fs@4.2.11: {HASH}\n\
         \n\
         importers:\n\n  .:\n    dependencies:\n      \
         graceful-fs:\n        specifier: 4.2.11\n        version: 4.2.11\n\
         \n\
         packages:\n\n  \
         graceful-fs@4.2.11:\n    resolution: {{integrity: sha512-AA==}}\n\
         \n\
         snapshots:\n\n  graceful-fs@4.2.11: {{}}\n"
    );
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("pnpm-lock.yaml");
    std::fs::write(&path, &yaml).unwrap();

    let graph = parse(&path).unwrap();
    assert!(
        graph.patched_dependencies.is_empty(),
        "pnpm's value is a hash, not a path — path map must stay empty: {:?}",
        graph.patched_dependencies
    );
    assert_eq!(
        graph
            .patched_dependency_hashes
            .get("graceful-fs@4.2.11")
            .unwrap(),
        HASH
    );

    // Re-emitting a graph parsed straight from a lockfile (no install,
    // so the patch path was never resolved from disk) writes a
    // hash-only object — the honest output when the path is unknown. A
    // real install resolves the path first via `record_patches_on_graph`
    // and writes the full `{ hash, path }` object pnpm's frozen check
    // requires (see `patched_dependency_roundtrips_through_real_pnpm`);
    // this path-less re-emit is not the frozen-round-trip flow.
    let manifest = PackageJson {
        name: Some("t".into()),
        dependencies: [("graceful-fs".to_string(), "4.2.11".to_string())]
            .into_iter()
            .collect(),
        ..Default::default()
    };
    let out = dir.path().join("out.yaml");
    write(&out, &graph, &manifest).unwrap();
    let written = std::fs::read_to_string(&out).unwrap();
    assert!(
        written.contains(&format!(
            "patchedDependencies:\n  graceful-fs@4.2.11:\n    hash: {HASH}"
        )),
        "expected hash-only object re-emit:\n{written}"
    );
}

/// Cross-tool: the legacy pnpm 9.x `{ hash, path }` object form is read
/// for its hash (the authoritative field — pnpm's `migratePatchedDependencies`
/// keeps only `.hash`). The path is discarded; the path map stays empty.
#[test]
fn pnpm_legacy_object_patched_dependency_reads_hash_only() {
    let yaml = "lockfileVersion: '9.0'\n\
         \n\
         patchedDependencies:\n  \
         is-positive@3.1.0:\n    \
         hash: b27bbf2d83e68cac4491a38dd8b846aadd55d9c7bf8a4971139465c4de3566ce\n    \
         path: patches/is-positive@3.1.0.patch\n\
         \n\
         importers:\n\n  .:\n    dependencies:\n      \
         is-positive:\n        specifier: 3.1.0\n        version: 3.1.0\n\
         \n\
         packages:\n\n  \
         is-positive@3.1.0:\n    resolution: {integrity: sha512-AA==}\n\
         \n\
         snapshots:\n\n  is-positive@3.1.0: {}\n";
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("pnpm-lock.yaml");
    std::fs::write(&path, yaml).unwrap();

    let graph = parse(&path).unwrap();
    assert!(graph.patched_dependencies.is_empty());
    assert_eq!(
        graph
            .patched_dependency_hashes
            .get("is-positive@3.1.0")
            .unwrap(),
        "b27bbf2d83e68cac4491a38dd8b846aadd55d9c7bf8a4971139465c4de3566ce"
    );
}

#[test]
fn empty_overrides_block_omitted_from_yaml() {
    // Default-empty overrides should not introduce an `overrides:` key
    // in the lockfile — important for byte-identical parity with pnpm
    // on the no-overrides path.
    let dir = tempfile::tempdir().unwrap();
    let lockfile_path = dir.path().join("pnpm-lock.yaml");
    let graph = LockfileGraph::default();
    let manifest = PackageJson {
        name: Some("test".to_string()),
        version: Some("0.0.0".to_string()),
        dependencies: BTreeMap::new(),
        dev_dependencies: BTreeMap::new(),
        peer_dependencies: BTreeMap::new(),
        optional_dependencies: BTreeMap::new(),
        update_config: None,
        scripts: BTreeMap::new(),
        engines: Default::default(),
        dev_engines: None,
        workspaces: None,
        bundled_dependencies: None,
        extra: BTreeMap::new(),
    };
    write(&lockfile_path, &graph, &manifest).unwrap();
    let yaml = std::fs::read_to_string(&lockfile_path).unwrap();
    assert!(
        !yaml.contains("overrides:"),
        "unexpected overrides block:\n{yaml}"
    );
}

/// `packageExtensionsChecksum:` / `pnpmfileChecksum:` must round-trip
/// verbatim and land right after `overrides:` and before `importers:`,
/// each as its own blank-line-separated top-level scalar — exactly
/// where pnpm writes them. Any other shape produces a gratuitous diff
/// against pnpm's output (and a wrong/absent value makes pnpm re-resolve
/// or abort a frozen install).
#[test]
fn config_checksums_round_trip_in_pnpm_order() {
    let dir = tempfile::tempdir().unwrap();
    let lockfile_path = dir.path().join("pnpm-lock.yaml");

    let mut overrides = OverrideMap::new();
    overrides.insert("lodash".to_string(), "4.17.21".to_string());

    let graph = LockfileGraph {
        overrides,
        package_extensions_checksum: Some(
            "sha256-9yDK//Ix13a8CrWmJGIeVC0z1tCnQxNHOLTw47oh10s=".to_string(),
        ),
        pnpmfile_checksum: Some("sha256-EOT4Rq2KGdwdUwAI9FuL2HmoawSWgN2C+QLiGsRhY20=".to_string()),
        ..Default::default()
    };

    let manifest = PackageJson {
        name: Some("test".to_string()),
        version: Some("0.0.0".to_string()),
        ..Default::default()
    };

    write(&lockfile_path, &graph, &manifest).unwrap();
    let yaml = std::fs::read_to_string(&lockfile_path).unwrap();

    // Exact lines pnpm emits (unquoted scalars, `sha256-` prefix kept).
    assert!(
        yaml.contains(
            "packageExtensionsChecksum: sha256-9yDK//Ix13a8CrWmJGIeVC0z1tCnQxNHOLTw47oh10s="
        ),
        "missing packageExtensionsChecksum line:\n{yaml}"
    );
    assert!(
        yaml.contains("pnpmfileChecksum: sha256-EOT4Rq2KGdwdUwAI9FuL2HmoawSWgN2C+QLiGsRhY20="),
        "missing pnpmfileChecksum line:\n{yaml}"
    );

    // Order: overrides < packageExtensionsChecksum < pnpmfileChecksum < importers.
    let overrides_at = yaml.find("overrides:").expect("overrides:");
    let pe_at = yaml
        .find("packageExtensionsChecksum:")
        .expect("packageExtensionsChecksum:");
    let pf_at = yaml.find("pnpmfileChecksum:").expect("pnpmfileChecksum:");
    let importers_at = yaml.find("importers:").expect("importers:");
    assert!(
        overrides_at < pe_at && pe_at < pf_at && pf_at < importers_at,
        "expected order overrides < packageExtensionsChecksum < pnpmfileChecksum < importers, got:\n{yaml}"
    );

    // Each checksum is its own blank-line-separated top-level section,
    // matching pnpm's spacing.
    assert!(
        yaml.contains(
            "\n\npackageExtensionsChecksum: sha256-9yDK//Ix13a8CrWmJGIeVC0z1tCnQxNHOLTw47oh10s=\n\n"
        ),
        "packageExtensionsChecksum not blank-line separated:\n{yaml}"
    );
    assert!(
        yaml.contains(
            "\n\npnpmfileChecksum: sha256-EOT4Rq2KGdwdUwAI9FuL2HmoawSWgN2C+QLiGsRhY20=\n\n"
        ),
        "pnpmfileChecksum not blank-line separated:\n{yaml}"
    );

    let reparsed = parse(&lockfile_path).unwrap();
    assert_eq!(
        reparsed.package_extensions_checksum.as_deref(),
        Some("sha256-9yDK//Ix13a8CrWmJGIeVC0z1tCnQxNHOLTw47oh10s=")
    );
    assert_eq!(
        reparsed.pnpmfile_checksum.as_deref(),
        Some("sha256-EOT4Rq2KGdwdUwAI9FuL2HmoawSWgN2C+QLiGsRhY20=")
    );
}

/// A graph with no config checksums must not introduce either key —
/// byte-identical parity with pnpm on the no-extensions / no-pnpmfile
/// path.
#[test]
fn absent_config_checksums_are_omitted_from_yaml() {
    let dir = tempfile::tempdir().unwrap();
    let lockfile_path = dir.path().join("pnpm-lock.yaml");
    let graph = LockfileGraph::default();
    let manifest = PackageJson {
        name: Some("test".to_string()),
        version: Some("0.0.0".to_string()),
        ..Default::default()
    };
    write(&lockfile_path, &graph, &manifest).unwrap();
    let yaml = std::fs::read_to_string(&lockfile_path).unwrap();
    assert!(
        !yaml.contains("packageExtensionsChecksum:"),
        "unexpected packageExtensionsChecksum:\n{yaml}"
    );
    assert!(
        !yaml.contains("pnpmfileChecksum:"),
        "unexpected pnpmfileChecksum:\n{yaml}"
    );
}

#[test]
fn test_write_dev_and_optional_deps() {
    let dir = tempfile::tempdir().unwrap();
    let lockfile_path = dir.path().join("pnpm-lock.yaml");

    let mut packages = BTreeMap::new();
    for (name, ver) in [("foo", "1.0.0"), ("bar", "2.0.0"), ("baz", "3.0.0")] {
        packages.insert(
            format!("{name}@{ver}"),
            LockedPackage {
                name: name.to_string(),
                version: ver.to_string(),
                integrity: None,
                dependencies: BTreeMap::new(),
                dep_path: format!("{name}@{ver}"),
                ..Default::default()
            },
        );
    }

    let mut importers = BTreeMap::new();
    importers.insert(
        ".".to_string(),
        vec![
            DirectDep {
                name: "foo".to_string(),
                dep_path: "foo@1.0.0".to_string(),
                dep_type: DepType::Production,
                specifier: Some("^1.0.0".to_string()),
            },
            DirectDep {
                name: "bar".to_string(),
                dep_path: "bar@2.0.0".to_string(),
                dep_type: DepType::Dev,
                specifier: Some("^2.0.0".to_string()),
            },
            DirectDep {
                name: "baz".to_string(),
                dep_path: "baz@3.0.0".to_string(),
                dep_type: DepType::Optional,
                specifier: Some("^3.0.0".to_string()),
            },
        ],
    );

    let graph = LockfileGraph {
        importers,
        packages,
        ..Default::default()
    };

    let mut deps = BTreeMap::new();
    deps.insert("foo".to_string(), "^1.0.0".to_string());
    let mut dev_deps = BTreeMap::new();
    dev_deps.insert("bar".to_string(), "^2.0.0".to_string());
    let mut opt_deps = BTreeMap::new();
    opt_deps.insert("baz".to_string(), "^3.0.0".to_string());

    let manifest = PackageJson {
        name: Some("test".to_string()),
        version: Some("0.0.0".to_string()),
        dependencies: deps,
        dev_dependencies: dev_deps,
        peer_dependencies: BTreeMap::new(),
        optional_dependencies: opt_deps,
        update_config: None,
        scripts: BTreeMap::new(),
        engines: Default::default(),
        dev_engines: None,
        workspaces: None,
        bundled_dependencies: None,
        extra: BTreeMap::new(),
    };

    write(&lockfile_path, &graph, &manifest).unwrap();

    let reparsed = parse(&lockfile_path).unwrap();
    let root_deps = reparsed.importers.get(".").unwrap();
    assert_eq!(root_deps.len(), 3);

    let bar = root_deps.iter().find(|d| d.name == "bar").unwrap();
    assert_eq!(bar.dep_type, DepType::Dev);

    let baz = root_deps.iter().find(|d| d.name == "baz").unwrap();
    assert_eq!(baz.dep_type, DepType::Optional);
}

#[test]
fn test_catalogs_roundtrip() {
    let dir = tempfile::tempdir().unwrap();
    let lockfile_path = dir.path().join("pnpm-lock.yaml");

    let mut default_cat = BTreeMap::new();
    default_cat.insert(
        "react".to_string(),
        CatalogEntry {
            specifier: "^18.0.0".to_string(),
            version: "18.2.0".to_string(),
        },
    );
    let mut catalogs = BTreeMap::new();
    catalogs.insert("default".to_string(), default_cat);

    let graph = LockfileGraph {
        catalogs,
        ..Default::default()
    };
    let manifest = PackageJson {
        name: Some("test".to_string()),
        version: Some("0.0.0".to_string()),
        ..Default::default()
    };
    write(&lockfile_path, &graph, &manifest).unwrap();

    let yaml = std::fs::read_to_string(&lockfile_path).unwrap();
    assert!(
        yaml.contains("catalogs:"),
        "missing catalogs section: {yaml}"
    );
    assert!(yaml.contains("react"), "missing entry: {yaml}");

    let reparsed = parse(&lockfile_path).unwrap();
    let entry = reparsed
        .catalogs
        .get("default")
        .and_then(|c| c.get("react"))
        .expect("react catalog entry");
    assert_eq!(entry.specifier, "^18.0.0");
    assert_eq!(entry.version, "18.2.0");
}

/// pnpm 12 refuses a catalog version that isn't the one its project has.
#[test]
fn a_catalog_entry_has_the_version_of_the_project_that_uses_it() {
    let url =
        "https://codeload.github.com/acme/tool/tar.gz/2425af99d1cff2331ccf3aacfa892c314e99e18d";
    let text = |lib: &str, tool: &str| {
        format!(
            r#"lockfileVersion: '9.0'

settings:
  autoInstallPeers: true
  excludeLinksFromLockfile: false

catalogs:
  default:
    lib:
      specifier: ^1.0.0
      version: {lib}
  tools:
    renamed:
      specifier: npm:lib@^1.0.0
      version: 1.1.0
    tool:
      specifier: github:acme/tool#2425af99d1cff2331ccf3aacfa892c314e99e18d
      version: {tool}
    ui:
      specifier: workspace:*
      version: workspace:*

importers:

  .:
    dependencies:
      lib:
        specifier: 1.1.0
        version: 1.1.0

  app:
    dependencies:
      lib:
        specifier: 'catalog:'
        version: 1.0.0
      renamed:
        specifier: catalog:tools
        version: lib@1.1.0
      tool:
        specifier: catalog:tools
        version: {url}
      ui:
        specifier: catalog:tools
        version: link:../ui

  ui: {{}}

packages:

  lib@1.0.0:
    resolution: {{integrity: sha512-a}}

  lib@1.1.0:
    resolution: {{integrity: sha512-b}}

  tool@{url}:
    resolution: {{gitHosted: true, integrity: sha512-c, tarball: {url}}}
    version: 1.0.0

snapshots:

  lib@1.0.0: {{}}

  lib@1.1.0: {{}}

  tool@{url}: {{}}
"#
        )
    };
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("pnpm-lock.yaml");
    std::fs::write(
        &path,
        text(
            "1.1.0",
            "github:acme/tool#2425af99d1cff2331ccf3aacfa892c314e99e18d",
        ),
    )
    .unwrap();
    let graph = parse(&path).unwrap();
    write(&path, &graph, &PackageJson::default()).unwrap();
    assert_eq!(std::fs::read_to_string(&path).unwrap(), text("1.0.0", url));
}

#[test]
fn ignored_optional_dependencies_section_matches_pnpm_order() {
    let dir = tempfile::tempdir().unwrap();
    let lockfile_path = dir.path().join("pnpm-lock.yaml");

    let mut ignored_optional_dependencies = std::collections::BTreeSet::new();
    ignored_optional_dependencies.insert("fsevents".to_string());

    let mut default_cat = BTreeMap::new();
    default_cat.insert(
        "react".to_string(),
        CatalogEntry {
            specifier: "^18.0.0".to_string(),
            version: "18.2.0".to_string(),
        },
    );
    let mut catalogs = BTreeMap::new();
    catalogs.insert("default".to_string(), default_cat);

    let graph = LockfileGraph {
        ignored_optional_dependencies,
        catalogs,
        importers: BTreeMap::from([(
            ".".to_string(),
            vec![DirectDep {
                name: "react".to_string(),
                dep_path: "react@18.2.0".to_string(),
                dep_type: DepType::Production,
                specifier: Some("catalog:".to_string()),
            }],
        )]),
        packages: BTreeMap::from([(
            "react@18.2.0".to_string(),
            LockedPackage {
                name: "react".to_string(),
                version: "18.2.0".to_string(),
                integrity: Some("sha512-react".to_string()),
                dep_path: "react@18.2.0".to_string(),
                ..Default::default()
            },
        )]),
        ..Default::default()
    };
    let manifest = PackageJson {
        name: Some("test".to_string()),
        version: Some("0.0.0".to_string()),
        ..Default::default()
    };
    write(&lockfile_path, &graph, &manifest).unwrap();

    let yaml = std::fs::read_to_string(&lockfile_path).unwrap();
    let catalogs = yaml.find("\ncatalogs:").expect("missing catalogs");
    let importers = yaml.find("\nimporters:").expect("missing importers");
    let packages = yaml.find("\npackages:").expect("missing packages");
    let ignored = yaml
        .find("\nignoredOptionalDependencies:")
        .expect("missing ignoredOptionalDependencies");
    let snapshots = yaml.find("\nsnapshots:").expect("missing snapshots");

    assert!(
        catalogs < importers && importers < packages && packages < ignored && ignored < snapshots,
        "unexpected pnpm section order:\n{yaml}"
    );
}

// Build a graph with one `link:` dep and one registry dep, write it
// with `excludeLinksFromLockfile: true`, and confirm the `link:`
// entry vanishes from the importer's `dependencies:` map while the
// registry dep survives. Guards the filter in the importer loop.
#[test]
fn exclude_links_from_lockfile_drops_link_deps_from_importer() {
    use crate::{LocalSource, LockfileSettings};
    use std::path::PathBuf;

    let dir = tempfile::tempdir().unwrap();
    let lockfile_path = dir.path().join("pnpm-lock.yaml");

    let mut packages = BTreeMap::new();
    packages.insert(
        "foo@1.0.0".to_string(),
        LockedPackage {
            name: "foo".to_string(),
            version: "1.0.0".to_string(),
            integrity: Some("sha512-abc==".to_string()),
            dep_path: "foo@1.0.0".to_string(),
            ..Default::default()
        },
    );
    packages.insert(
        "sibling@link:../sibling".to_string(),
        LockedPackage {
            name: "sibling".to_string(),
            version: "0.0.0".to_string(),
            dep_path: "sibling@link:../sibling".to_string(),
            local_source: Some(LocalSource::Link(PathBuf::from("../sibling"))),
            ..Default::default()
        },
    );

    let mut importers = BTreeMap::new();
    importers.insert(
        ".".to_string(),
        vec![
            DirectDep {
                name: "foo".to_string(),
                dep_path: "foo@1.0.0".to_string(),
                dep_type: DepType::Production,
                specifier: Some("^1.0.0".to_string()),
            },
            DirectDep {
                name: "sibling".to_string(),
                dep_path: "sibling@link:../sibling".to_string(),
                dep_type: DepType::Production,
                specifier: Some("link:../sibling".to_string()),
            },
        ],
    );

    let graph = LockfileGraph {
        importers,
        packages,
        settings: LockfileSettings {
            exclude_links_from_lockfile: true,
            ..Default::default()
        },
        ..Default::default()
    };

    let mut deps = BTreeMap::new();
    deps.insert("foo".to_string(), "^1.0.0".to_string());
    deps.insert("sibling".to_string(), "link:../sibling".to_string());
    let manifest = PackageJson {
        name: Some("root".to_string()),
        version: Some("0.0.0".to_string()),
        dependencies: deps,
        dev_dependencies: BTreeMap::new(),
        peer_dependencies: BTreeMap::new(),
        optional_dependencies: BTreeMap::new(),
        update_config: None,
        scripts: BTreeMap::new(),
        engines: Default::default(),
        dev_engines: None,
        workspaces: None,
        bundled_dependencies: None,
        extra: BTreeMap::new(),
    };

    write(&lockfile_path, &graph, &manifest).unwrap();

    let yaml = std::fs::read_to_string(&lockfile_path).unwrap();
    assert!(
        yaml.contains("excludeLinksFromLockfile: true"),
        "settings header must record the flag: {yaml}"
    );
    assert!(
        !yaml.contains("sibling:"),
        "sibling link dep should be filtered out of importers: {yaml}"
    );
    assert!(
        yaml.contains("foo:"),
        "registry dep foo must still appear: {yaml}"
    );

    // Sanity: with the flag off, the same graph keeps the link dep.
    let graph_off = LockfileGraph {
        settings: LockfileSettings::default(),
        ..graph
    };
    write(&lockfile_path, &graph_off, &manifest).unwrap();
    let yaml_off = std::fs::read_to_string(&lockfile_path).unwrap();
    assert!(
        yaml_off.contains("sibling:"),
        "with flag off, sibling must reappear: {yaml_off}"
    );
}

// The importers as pnpm 10, 11 and 12 write them. `linked` is `^1.0.0` in the
// manifest and `link:../linked` in `overrides`, as `pnpm link` leaves it.
#[test]
fn excluded_links_come_from_the_manifests() {
    let lockfile = r#"lockfileVersion: '9.0'

settings:
  autoInstallPeers: true
  excludeLinksFromLockfile: true

overrides:
  linked: link:../linked

importers:

  .:
    dependencies:
      foo:
        specifier: ^1.0.0
        version: 1.0.0

  packages/a:
    dependencies:
      b:
        specifier: workspace:*
        version: link:../b

  packages/b: {}

  packages/c: {}

packages:

  foo@1.0.0:
    resolution: {integrity: sha512-abc==}

snapshots:

  foo@1.0.0: {}
"#;
    let dir = tempfile::tempdir().unwrap();
    let write_file = |file: &str, text: &str| {
        let path = dir.path().join(file);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    };
    write_file("pnpm-lock.yaml", lockfile);
    write_file(
        "package.json",
        r#"{ "name": "root", "dependencies": { "foo": "^1.0.0", "linked": "^1.0.0" },
            "optionalDependencies": { "own": "link:./own" } }"#,
    );
    write_file(
        "packages/a/package.json",
        r#"{ "name": "a", "dependencies": { "b": "workspace:*", "linked": "^1.0.0" },
            "devDependencies": { "c": "^2.0.0", "own": "link:../../own", "new": "^1.0.0" } }"#,
    );
    write_file(
        "packages/b/package.json",
        r#"{ "name": "b", "version": "1.0.0" }"#,
    );
    write_file(
        "packages/c/package.json",
        r#"{ "name": "c", "version": "2.1.0" }"#,
    );
    let path = dir.path().join("pnpm-lock.yaml");
    let graph = parse(&path).unwrap();
    let mut links = Vec::new();
    for (importer, deps) in &graph.importers {
        for dep in deps {
            let pkg = &graph.packages[&dep.dep_path];
            if let Some(target) = &pkg.local_source {
                assert_eq!(pkg.recorded_version(), None, "{}", dep.name);
                let (specifier, target) = (dep.specifier.as_deref().unwrap(), target.path_posix());
                links.push(format!("{importer} {} {specifier} -> {target}", dep.name));
            }
        }
    }
    links.sort();
    // `c` is a project whose version `^2.0.0` admits. `new` is none.
    let expected = [
        ". linked link:../linked -> ../linked",
        ". own link:./own -> own",
        "packages/a b workspace:* -> packages/b",
        "packages/a c ^2.0.0 -> packages/c",
        "packages/a linked link:../../../linked -> ../linked",
        "packages/a own link:../../own -> own",
    ];
    assert_eq!(links, expected);
    let manifest = PackageJson::from_path(&dir.path().join("package.json")).unwrap();
    write(&path, &graph, &manifest).unwrap();
    assert_eq!(std::fs::read_to_string(&path).unwrap(), lockfile);
}

#[test]
fn writer_uses_pnpm_resolution_types_for_portal_and_exec() {
    let dir = tempfile::tempdir().unwrap();
    let lockfile_path = dir.path().join("pnpm-lock.yaml");

    let portal_source = LocalSource::Portal(std::path::PathBuf::from("./packages/portal"));
    let exec_source = LocalSource::Exec(std::path::PathBuf::from("./scripts/generate-exec.js"));
    let portal_dep_path = portal_source.dep_path("portal-pkg");
    let exec_dep_path = exec_source.dep_path("exec-pkg");

    let mut packages = BTreeMap::new();
    packages.insert(
        portal_dep_path.clone(),
        LockedPackage {
            name: "portal-pkg".to_string(),
            version: "1.0.0".to_string(),
            dep_path: portal_dep_path.clone(),
            local_source: Some(portal_source),
            ..Default::default()
        },
    );
    packages.insert(
        exec_dep_path.clone(),
        LockedPackage {
            name: "exec-pkg".to_string(),
            version: "2.0.0".to_string(),
            dep_path: exec_dep_path.clone(),
            local_source: Some(exec_source),
            ..Default::default()
        },
    );

    let mut importers = BTreeMap::new();
    importers.insert(
        ".".to_string(),
        vec![
            DirectDep {
                name: "portal-pkg".to_string(),
                dep_path: portal_dep_path,
                dep_type: DepType::Production,
                specifier: Some("portal:./packages/portal".to_string()),
            },
            DirectDep {
                name: "exec-pkg".to_string(),
                dep_path: exec_dep_path,
                dep_type: DepType::Production,
                specifier: Some("exec:./scripts/generate-exec.js".to_string()),
            },
        ],
    );

    let graph = LockfileGraph {
        importers,
        packages,
        ..Default::default()
    };
    let manifest = PackageJson {
        name: Some("root".to_string()),
        version: Some("0.0.0".to_string()),
        ..Default::default()
    };

    write(&lockfile_path, &graph, &manifest).unwrap();
    let yaml = std::fs::read_to_string(&lockfile_path).unwrap();

    assert!(
        yaml.contains("portal-pkg@portal:./packages/portal:"),
        "portal package should be written:\n{yaml}"
    );
    assert!(
        yaml.contains("resolution: {directory: ./packages/portal, type: directory}"),
        "portal should use pnpm's directory resolution type:\n{yaml}"
    );
    assert!(
        !yaml.contains("exec-pkg@exec:./scripts/generate-exec.js:"),
        "exec packages should be omitted from pnpm packages entries:\n{yaml}"
    );
    assert!(
        !yaml.contains("type: portal") && !yaml.contains("type: exec"),
        "pnpm lockfiles must not contain non-standard local source types:\n{yaml}"
    );
}

#[test]
fn test_parse_invalid_yaml() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("pnpm-lock.yaml");
    std::fs::write(&path, "{{{{not yaml").unwrap();
    assert!(parse(&path).is_err());
}

/// pnpm 8's v6 format (top-level `dependencies:`, `/name@version`
/// package keys) is valid YAML that yields zero importers. Before the
/// version guard it parsed "successfully" into an empty graph and the
/// install linked nothing while exiting 0.
#[test]
fn parse_rejects_pnpm_v6_lockfile() {
    const V6: &str = include_str!("../../tests/fixtures/pnpm-v6.yaml");
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("pnpm-lock.yaml");
    std::fs::write(&path, V6).unwrap();

    let err = parse(&path).expect_err("v6 lockfile must be rejected");
    assert!(
        matches!(
            &err,
            crate::Error::UnsupportedPnpmLockfileVersion { version, .. } if version == "6.0"
        ),
        "unexpected error: {err:?}"
    );
    assert_eq!(
        miette::Diagnostic::code(&err)
            .map(|c| c.to_string())
            .as_deref(),
        Some(aube_codes::errors::ERR_AUBE_LOCKFILE_UNSUPPORTED_FORMAT)
    );
}

/// pnpm 6/7 wrote `lockfileVersion` as a bare YAML float rather than a
/// quoted string, so the guard has to read both encodings.
#[test]
fn parse_rejects_pnpm_v5_lockfile_with_numeric_version() {
    const V5_4: &str = include_str!("../../tests/fixtures/pnpm-v5_4-plain.yaml");
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("pnpm-lock.yaml");
    std::fs::write(&path, V5_4).unwrap();

    let err = parse(&path).expect_err("v5.4 lockfile must be rejected");
    assert!(
        matches!(
            &err,
            crate::Error::UnsupportedPnpmLockfileVersion { version, .. } if version == "5.4"
        ),
        "unexpected error: {err:?}"
    );
}

/// Looking only at the version says what parsing the whole file does, for every way that
/// pnpm has written one.
#[test]
fn a_version_is_refused_in_the_same_words_with_and_without_the_rest() {
    let path = Path::new("pnpm-lock.yaml");
    let led = "---\nlockfileVersion: '9.0'\n\n---\n";
    let v9 = "lockfileVersion: '9.0'\n\nimporters:\n\n  .: {}\n";
    for (content, expected) in [
        (v9.to_string(), None),
        (format!("{led}{v9}"), None),
        (
            "lockfileVersion: '6.0'\n".to_string(),
            Some(("6.0 (pnpm 8)", "Re-lock under pnpm 9+")),
        ),
        (
            "lockfileVersion: 5.4\n".to_string(),
            Some(("5.4 (pnpm 7)", "Re-lock under pnpm 9+")),
        ),
        (
            "lockfileVersion: '4.0'\n".to_string(),
            Some(("4.0", "Re-lock under pnpm 9+")),
        ),
        (
            format!("{led}{{\n\t\"lockfileVersion\": \"13.0\"\n}}\n"),
            Some(("13.0", "Remove `format: v13`")),
        ),
    ] {
        let said = |error: Error| {
            let help = miette::Diagnostic::help(&error).unwrap().to_string();
            (error.to_string(), help)
        };
        let checked = check_version(path, &content).err().map(said);
        let parsed = parse_str(path, content.clone(), ParseOptions::default());
        assert_eq!(checked, parsed.err().map(said), "{content}");
        match (checked, expected) {
            (None, None) => {}
            (Some((message, help)), Some((version, remedy))) => {
                let start = format!("pnpm-lock.yaml is lockfileVersion {version}; ");
                assert!(message.starts_with(&start), "{message}");
                assert!(help.starts_with(remedy), "{help}");
            }
            (checked, _) => panic!("{content}: {checked:?}"),
        }
    }
    // Whatever says nothing about its version is for the parser to judge.
    assert!(check_version(path, "importers:\n  .: {}\n").is_ok());
}

/// A `lockfileVersion` aube cannot read as a number is rejected too —
/// guessing at the shape is what produced the silent empty install.
#[test]
fn parse_rejects_unreadable_lockfile_version() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("pnpm-lock.yaml");
    std::fs::write(
        &path,
        "lockfileVersion: nine
",
    )
    .unwrap();
    let err = parse(&path).expect_err("non-numeric lockfileVersion must be rejected");
    assert!(
        matches!(&err, crate::Error::UnsupportedPnpmLockfileVersion { .. }),
        "unexpected error: {err:?}"
    );
}

/// A `lockfileVersion` whose components aren't all numeric is not a
/// version aube can reason about. Reading only the leading component
/// would accept `9.invalid` as v9 and hand a lockfile of unknown shape
/// to the passes below — the same silent-empty-install path this guard
/// exists to close.
#[test]
fn parse_rejects_malformed_lockfile_version_components() {
    for version in ["'9.invalid'", "'9.'", "'.9'", "'9.0.x'", "'v9'", "''"] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pnpm-lock.yaml");
        std::fs::write(
            &path,
            format!("lockfileVersion: {version}\n\nimporters:\n\n  .:\n    dependencies: {{}}\n"),
        )
        .unwrap();
        let err = parse(&path).unwrap_err();
        assert!(
            matches!(&err, crate::Error::UnsupportedPnpmLockfileVersion { .. }),
            "lockfileVersion {version} must be rejected, got {err:?}"
        );
    }
}

/// A pre-v9 body mislabeled with a v9 header passes the version check,
/// so the layout is checked too: packages exist only because an
/// importer needs them, so packages without importers is never a shape
/// pnpm or aube writes at v9.
#[test]
fn parse_rejects_v9_header_over_legacy_body() {
    const V6: &str = include_str!("../../tests/fixtures/pnpm-v6.yaml");
    let relabeled = V6.replacen("lockfileVersion: '6.0'", "lockfileVersion: '9.0'", 1);
    assert!(relabeled.starts_with("lockfileVersion: '9.0'"));

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("pnpm-lock.yaml");
    std::fs::write(&path, &relabeled).unwrap();

    let err = parse(&path).expect_err("mislabeled legacy body must be rejected");
    assert!(
        matches!(
            &err,
            crate::Error::PnpmLockfileLegacyLayout { version, .. } if version == "9.0"
        ),
        "unexpected error: {err:?}"
    );
    // Same stable code as a declared pre-v9 version: same cause for the
    // user, same remedy.
    assert_eq!(
        miette::Diagnostic::code(&err)
            .map(|c| c.to_string())
            .as_deref(),
        Some(aube_codes::errors::ERR_AUBE_LOCKFILE_UNSUPPORTED_FORMAT)
    );
}

/// A pre-v9 body whose deps are all `link:`/`file:` has no `packages:`
/// block at all, so no package key betrays it — the root-level
/// dependency block is the only signature left.
#[test]
fn parse_rejects_v9_header_over_legacy_local_only_body() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("pnpm-lock.yaml");
    std::fs::write(
        &path,
        "lockfileVersion: '9.0'\n\ndependencies:\n  a:\n    specifier: link:../a\n    version: link:../a\n",
    )
    .unwrap();

    let err = parse(&path).expect_err("legacy local-only body must be rejected");
    assert!(
        matches!(
            &err,
            crate::Error::PnpmLockfileLegacyLayout { marker, .. }
                if marker.contains("root-level `dependencies:`")
        ),
        "unexpected error: {err:?}"
    );
}

/// v5 kept the root importer's ranges in a `specifiers:` block, so that
/// key is a pre-v9 signature in its own right.
#[test]
fn parse_rejects_v9_header_over_legacy_specifiers_body() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("pnpm-lock.yaml");
    std::fs::write(
        &path,
        "lockfileVersion: '9.0'\n\nspecifiers:\n  is-odd: ^3.0.1\n",
    )
    .unwrap();
    let err = parse(&path).expect_err("legacy specifiers body must be rejected");
    assert!(
        matches!(
            &err,
            crate::Error::PnpmLockfileLegacyLayout { marker, .. }
                if marker == "root-level `specifiers:` block"
        ),
        "unexpected error: {err:?}"
    );
}

/// A pre-v9 *workspace* body already has a populated `importers:`
/// block, so an empty-importers check alone would let a mislabeled one
/// through — the slash-prefixed package keys are the signature that
/// does not depend on importer shape.
#[test]
fn parse_rejects_v9_header_over_legacy_workspace_body() {
    const V6_WORKSPACE: &str = include_str!("../../tests/fixtures/pnpm-v6-workspace.yaml");
    let relabeled = V6_WORKSPACE.replacen("lockfileVersion: '6.0'", "lockfileVersion: '9.0'", 1);
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("pnpm-lock.yaml");
    std::fs::write(&path, &relabeled).unwrap();

    let err = parse(&path).expect_err("mislabeled legacy workspace body must be rejected");
    // Assert the reported marker, not just the variant: this fixture
    // keeps its deps under `importers:`, so naming the package key
    // proves the slash-key signature is what fired here rather than the
    // root-block one. `/is-number@6.0.0` is the first slash-prefixed
    // key in `BTreeMap` order.
    assert!(
        matches!(
            &err,
            crate::Error::PnpmLockfileLegacyLayout { marker, .. }
                if marker == "package key `/is-number@6.0.0`"
        ),
        "unexpected error: {err:?}"
    );
}

/// An empty v9 lockfile has importers and no packages, which must stay
/// readable — the layout guard keys on packages *without* importers.
#[test]
fn parse_accepts_v9_lockfile_with_no_packages() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("pnpm-lock.yaml");
    std::fs::write(
        &path,
        "lockfileVersion: '9.0'\n\nimporters:\n\n  .:\n    dependencies: {}\n",
    )
    .unwrap();
    assert!(parse(&path).is_ok());
}

#[test]
fn parse_accepts_v9_as_text_and_as_a_number() {
    for version in ["'9.0'", "9"] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pnpm-lock.yaml");
        std::fs::write(
            &path,
            format!("lockfileVersion: {version}\n\nimporters:\n\n  .:\n    dependencies: {{}}\n"),
        )
        .unwrap();
        assert!(
            parse(&path).is_ok(),
            "lockfileVersion {version} must stay readable"
        );
    }
}

#[test]
fn test_parse_nonexistent_file() {
    let path = Path::new("/nonexistent/pnpm-lock.yaml");
    assert!(parse(path).is_err());
}

// Byte-parity with a real pnpm-lock.yaml. The fixture was produced by
// `pnpm install` against a `{ chalk, picocolors, semver }` manifest and
// lightly pinned — if pnpm's own output format drifts in a future
// release, regenerate the fixture rather than loosening the assertion.
// The test guards against silent regressions in the four churn sources
// we fixed: stray `time:`, block-form `resolution:`, missing blank
// lines, and dropped `engines:` / `hasBin:`.
#[test]
fn test_write_byte_identical_to_native_pnpm() {
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/pnpm-native.yaml");
    // Windows' `core.autocrlf=true` rewrites checked-out files to
    // CRLF even when `.gitattributes` asks for LF; normalize both
    // sides before comparing so a misconfigured checkout gets a
    // meaningful failure rather than a line-ending false positive.
    let original = std::fs::read_to_string(&fixture)
        .unwrap()
        .replace("\r\n", "\n");

    let graph = parse(&fixture).unwrap();
    let manifest = PackageJson {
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

    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("pnpm-lock.yaml");
    write(&out, &graph, &manifest).unwrap();
    let written = std::fs::read_to_string(&out).unwrap();

    if written != original {
        // pretty-print a short contextual diff so CI logs are actionable.
        let diff = similar_diff(&original, &written);
        panic!(
            "pnpm writer drifted from native pnpm output:\n{diff}\n\n--- full written output ---\n{written}"
        );
    }
}

// pnpm never records workspace members in `packages:`/`snapshots:` —
// the consuming importer carries `version: link:<dir>` with the path
// relative to *that importer* and the manifest's `workspace:` specifier
// preserved (verified against pnpm 10.15.1). The resolver's
// workspace-link path records such deps with a registry-style
// `name@version` dep_path and no package entry, so the writer has to
// recover the member's directory from the sibling importer's manifest.
#[test]
fn workspace_deps_write_importer_relative_link_versions() {
    let dir = tempfile::tempdir().unwrap();
    let lockfile_path = dir.path().join("pnpm-lock.yaml");
    for (rel, body) in [
        ("packages/app", r#"{"name": "@ws/app", "version": "1.0.0"}"#),
        (
            "packages/core",
            r#"{"name": "@ws/core", "version": "1.0.0"}"#,
        ),
    ] {
        let pkg_dir = dir.path().join(rel);
        std::fs::create_dir_all(&pkg_dir).unwrap();
        std::fs::write(pkg_dir.join("package.json"), body).unwrap();
    }

    let mut packages = BTreeMap::new();
    packages.insert(
        "ms@2.1.3".to_string(),
        LockedPackage {
            name: "ms".to_string(),
            version: "2.1.3".to_string(),
            integrity: Some("sha512-abc==".to_string()),
            dep_path: "ms@2.1.3".to_string(),
            ..Default::default()
        },
    );
    let mut importers = BTreeMap::new();
    importers.insert(".".to_string(), vec![]);
    importers.insert(
        "packages/app".to_string(),
        vec![
            DirectDep {
                name: "@ws/core".to_string(),
                dep_path: "@ws/core@1.0.0".to_string(),
                dep_type: DepType::Production,
                specifier: Some("workspace:^".to_string()),
            },
            DirectDep {
                name: "ms".to_string(),
                dep_path: "ms@2.1.3".to_string(),
                dep_type: DepType::Production,
                specifier: Some("^2.1.3".to_string()),
            },
        ],
    );
    importers.insert("packages/core".to_string(), vec![]);
    let graph = LockfileGraph {
        importers,
        packages,
        ..Default::default()
    };
    let manifest = PackageJson {
        name: Some("ws-root".to_string()),
        version: Some("1.0.0".to_string()),
        ..Default::default()
    };

    write(&lockfile_path, &graph, &manifest).unwrap();
    let yaml = std::fs::read_to_string(&lockfile_path).unwrap();

    assert!(
        yaml.contains("version: link:../core"),
        "workspace dep must render as link relative to the consuming importer: {yaml}"
    );
    assert!(
        !yaml.contains("version: 1.0.0"),
        "workspace dep must not be recorded as a registry version: {yaml}"
    );
    assert!(
        !yaml.contains("'@ws/core@1.0.0'") && !yaml.contains("@ws/core@1.0.0:"),
        "workspace member must not appear in packages/snapshots: {yaml}"
    );

    // The reader synthesizes the member back as a root-relative link,
    // and a re-write stays byte-stable.
    let reparsed = parse(&lockfile_path).unwrap();
    let member = reparsed
        .packages
        .values()
        .find(|p| p.name == "@ws/core")
        .expect("reparsed graph must carry the workspace member as a link");
    assert_eq!(
        member.local_source,
        Some(LocalSource::Link("packages/core".into()))
    );
    let rewrite_path = dir.path().join("pnpm-lock-2.yaml");
    write(&rewrite_path, &reparsed, &manifest).unwrap();
    assert_eq!(
        yaml,
        std::fs::read_to_string(&rewrite_path).unwrap(),
        "fresh-resolve and reparsed graphs must serialize identically"
    );
}

// A workspace member whose package.json omits `version` must still
// serialize the consuming importer's edge as `link:<dir>`, not the bare
// default version. The resolver defaults a missing version to "0.0.0"
// (install::workspace), so the dep_path is `name@0.0.0`; the writer must
// mirror that default when recovering member dirs or the lookup misses
// and pnpm rejects the lockfile under `--frozen-lockfile`
// (ERR_PNPM_LOCKFILE_MISSING_DEPENDENCY: no entry for `foo@0.0.0`).
#[test]
fn versionless_workspace_member_writes_link_not_bare_version() {
    let dir = tempfile::tempdir().unwrap();
    let lockfile_path = dir.path().join("pnpm-lock.yaml");
    // `foo` has a name but no version — the regression case.
    for (rel, body) in [
        ("apps/app", r#"{"name": "app", "version": "0.0.0"}"#),
        ("packages/foo", r#"{"name": "foo"}"#),
    ] {
        let pkg_dir = dir.path().join(rel);
        std::fs::create_dir_all(&pkg_dir).unwrap();
        std::fs::write(pkg_dir.join("package.json"), body).unwrap();
    }

    let mut importers = BTreeMap::new();
    importers.insert(".".to_string(), vec![]);
    importers.insert(
        "apps/app".to_string(),
        vec![DirectDep {
            name: "foo".to_string(),
            dep_path: "foo@0.0.0".to_string(),
            dep_type: DepType::Production,
            specifier: Some("workspace:*".to_string()),
        }],
    );
    importers.insert("packages/foo".to_string(), vec![]);
    let graph = LockfileGraph {
        importers,
        ..Default::default()
    };
    let manifest = PackageJson {
        name: Some("repro-root".to_string()),
        version: Some("0.0.0".to_string()),
        ..Default::default()
    };

    write(&lockfile_path, &graph, &manifest).unwrap();
    let yaml = std::fs::read_to_string(&lockfile_path).unwrap();

    assert!(
        yaml.contains("version: link:../../packages/foo"),
        "versionless workspace member must render as an importer-relative link: {yaml}"
    );
    assert!(
        !yaml.contains("version: 0.0.0"),
        "versionless member must not record the default 0.0.0 as a registry version: {yaml}"
    );
}

// Same property at the whole-file level: a workspace lockfile written
// by native pnpm 10.15.1 (fixture generated from a real install) must
// survive parse → write byte-identically — in particular the
// importer-relative `link:../<dir>` versions, which the graph stores
// root-relative internally.
#[test]
fn workspace_lockfile_round_trips_byte_identical_to_native_pnpm() {
    let fixture =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/pnpm-native-workspace.yaml");
    let original = std::fs::read_to_string(&fixture)
        .unwrap()
        .replace("\r\n", "\n");

    let graph = parse(&fixture).unwrap();
    let manifest = PackageJson {
        name: Some("workspace-fixture".to_string()),
        version: Some("1.0.0".to_string()),
        ..Default::default()
    };

    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("pnpm-lock.yaml");
    write(&out, &graph, &manifest).unwrap();
    let written = std::fs::read_to_string(&out).unwrap();

    if written != original {
        let diff = similar_diff(&original, &written);
        panic!("pnpm writer drifted from native pnpm workspace output:\n{diff}");
    }
}

// Minimal line diff for the byte-parity test failure message. We don't
// pull in a diff crate just for this — the lockfile is small enough
// that a line-by-line comparison is readable.
/// Line-aligned diff with a bounded lookahead so a single
/// insertion doesn't flag every following line as "modified".
/// When sides diverge at `(i, j)`, scan up to `LOOKAHEAD` steps in
/// both directions for the nearest `al[ii] == bl[jj]` and emit the
/// skipped-over ranges as `- …` / `+ …` runs; that keeps the
/// failure output readable for the ≤100-line fixtures this test
/// exercises without pulling in a full LCS dependency.
fn similar_diff(a: &str, b: &str) -> String {
    const LOOKAHEAD: usize = 8;
    let al: Vec<&str> = a.lines().collect();
    let bl: Vec<&str> = b.lines().collect();
    let mut out = String::new();
    let (mut i, mut j) = (0usize, 0usize);
    while i < al.len() || j < bl.len() {
        if i < al.len() && j < bl.len() && al[i] == bl[j] {
            i += 1;
            j += 1;
            continue;
        }
        // Find the nearest resync point within the lookahead
        // window. `k` is the combined distance from `(i, j)`;
        // smaller `k` wins, matching how a developer eyeballs
        // the diff.
        let mut sync: Option<(usize, usize)> = None;
        'outer: for k in 1..=LOOKAHEAD {
            for dx in 0..=k {
                let dy = k - dx;
                let ii = i + dx;
                let jj = j + dy;
                if ii < al.len() && jj < bl.len() && al[ii] == bl[jj] {
                    sync = Some((ii, jj));
                    break 'outer;
                }
            }
        }
        match sync {
            Some((ii, jj)) => {
                for line in &al[i..ii] {
                    out.push_str(&format!("  - {line:?}\n"));
                }
                for line in &bl[j..jj] {
                    out.push_str(&format!("  + {line:?}\n"));
                }
                i = ii;
                j = jj;
            }
            None => {
                // No sync in the window — dump the rest and stop.
                for line in &al[i..] {
                    out.push_str(&format!("  - {line:?}\n"));
                }
                for line in &bl[j..] {
                    out.push_str(&format!("  + {line:?}\n"));
                }
                break;
            }
        }
    }
    out
}

#[test]
fn parse_multi_document_lockfile_picks_project_doc() {
    // pnpm v11 emits two YAML documents in one file: a bootstrap
    // doc for `packageManagerDependencies` and the real project
    // lockfile. We want the latter.
    let yaml = r#"---
lockfileVersion: '9.0'

importers:

  .:
    packageManagerDependencies:
      pnpm:
        specifier: 11.0.0-rc.1
        version: 11.0.0-rc.1

packages:

  'pnpm@11.0.0-rc.1':
    resolution: {integrity: sha512-aaa}

snapshots:

  'pnpm@11.0.0-rc.1': {}

---
lockfileVersion: '9.0'

settings:
  autoInstallPeers: true

importers:

  .:
    dependencies:
      lodash:
        specifier: ^4.17.0
        version: 4.17.21

packages:

  'lodash@4.17.21':
    resolution: {integrity: sha512-bbb}

snapshots:

  'lodash@4.17.21': {}
"#;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("pnpm-lock.yaml");
    std::fs::write(&path, yaml).unwrap();
    let graph = parse(&path).expect("multi-doc lockfile should parse");
    let root = graph.importers.get(".").expect("root importer");
    let names: Vec<_> = root.iter().map(|d| d.name.as_str()).collect();
    assert!(
        names.contains(&"lodash"),
        "expected lodash from project doc, got {names:?}"
    );
    assert!(
        !names.contains(&"pnpm"),
        "bootstrap doc's packageManagerDependencies should not leak in, got {names:?}"
    );
}

/// pnpm 11+'s env document as pnpm 12 writes it: a config dependency and
/// the package-manager pin, each with its closure.
const PNPM12_ENV_DOC: &str = "lockfileVersion: '9.0'

importers:

  .:
    configDependencies:
      my-config:
        specifier: 1.0.0
        version: 1.0.0
    packageManagerDependencies:
      pnpm:
        specifier: ^12.16.0
        version: 12.16.0

packages:

  my-config@1.0.0:
    resolution: {integrity: sha512-ccc}

  pnpm@12.16.0:
    resolution: {integrity: sha512-old}
    engines: {node: '>=18'}
    hasBin: true

snapshots:

  my-config@1.0.0: {}

  pnpm@12.16.0: {}
";

#[test]
fn a_file_without_a_project_document_is_no_lockfile() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("pnpm-lock.yaml");
    let read = |text: &str| {
        std::fs::write(&path, text).unwrap();
        parse(&path)
    };
    let env_alone = super::compose_with_env_document(PNPM12_ENV_DOC, "");
    let project = "lockfileVersion: '9.0'\n\nimporters:\n\n  .:\n    dependencies:\n      a:\n        \
                   specifier: 1.0.0\n        version: 1.0.0\n\npackages:\n\n  a@1.0.0:\n    \
                   resolution: {integrity: sha512-aaa}\n\nsnapshots:\n\n  a@1.0.0: {}\n";
    for text in [
        String::new(),
        env_alone.clone(),
        format!("{env_alone}---\n"),
        format!("{env_alone}# nothing locked\n"),
        env_alone.replace('\n', "\r\n"),
        // pnpm trims the empty document off, with the line above it or without.
        env_alone.trim_end().to_string(),
        format!("---\n{PNPM12_ENV_DOC}"),
    ] {
        let parsed = read(&text);
        assert!(
            matches!(parsed, Err(crate::Error::NotFound(_))),
            "{text}\nis read as {parsed:?}"
        );
        // What is written next keeps the document about pnpm.
        write(&path, &LockfileGraph::default(), &PackageJson::default()).unwrap();
        let written = std::fs::read_to_string(&path).unwrap();
        let env = (!text.is_empty()).then_some(PNPM12_ENV_DOC.trim_end());
        assert_eq!(
            super::split_env_document(&written).0.map(str::trim_end),
            env
        );
        assert!(super::has_main_document(&written), "{written}");
    }

    // An empty document hides neither the project nor what is wrong with it.
    for text in [
        format!("{env_alone}{project}---\n"),
        format!("{env_alone}---\n{project}"),
        format!("---\n{project}"),
        format!("---\n{project}---\n"),
        format!("{project}---\n"),
    ] {
        let graph = read(&text).unwrap_or_else(|e| panic!("{e}:\n{text}"));
        assert!(graph.packages.contains_key("a@1.0.0"), "{text}");
    }
    for text in [
        format!("{env_alone}<<<<<<< HEAD\n{project}=======\n>>>>>>> theirs\n"),
        format!("{env_alone}---\n{project}broken: [\n"),
    ] {
        let parsed = read(&text);
        assert!(
            matches!(&parsed, Err(e) if !matches!(e, crate::Error::NotFound(_))),
            "{text}\nis read as {parsed:?}"
        );
    }
}

#[test]
fn rewriting_the_project_document_keeps_the_env_document_bytes() {
    let project = "lockfileVersion: '9.0'

settings:
  autoInstallPeers: true
  excludeLinksFromLockfile: false

importers:

  .:
    dependencies:
      lodash:
        specifier: ^4.17.0
        version: 4.17.21

packages:

  lodash@4.17.21:
    resolution: {integrity: sha512-bbb}

snapshots:

  lodash@4.17.21: {}
";
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("pnpm-lock.yaml");
    let original = super::compose_with_env_document(PNPM12_ENV_DOC, project);
    std::fs::write(&path, &original).unwrap();
    let graph = parse(&path).unwrap();
    let mut manifest = PackageJson::default();
    manifest
        .dependencies
        .insert("lodash".into(), "^4.17.0".into());
    write(&path, &graph, &manifest).unwrap();
    let written = std::fs::read_to_string(&path).unwrap();
    assert_eq!(
        super::split_env_document(&written).0,
        Some(PNPM12_ENV_DOC),
        "the env document must survive a project-document rewrite:\n{written}"
    );
    assert_eq!(written, original, "a no-op rewrite must be byte-identical");
}

#[test]
fn package_manager_env_keeps_config_dependencies_and_prunes_the_old_pin() {
    // The closure of `pnpm@12.16.1`, as the resolver hands it over.
    let closure_lock = "lockfileVersion: '9.0'

settings:
  autoInstallPeers: true
  excludeLinksFromLockfile: false

importers:

  .:
    dependencies:
      pnpm:
        specifier: 12.16.1
        version: 12.16.1

packages:

  '@pnpm/exe.darwin-arm64@12.16.1':
    resolution: {integrity: sha512-arm}
    cpu: [arm64]
    os: [darwin]

  pnpm@12.16.1:
    resolution: {integrity: sha512-new}
    engines: {node: '>=18'}
    hasBin: true

snapshots:

  '@pnpm/exe.darwin-arm64@12.16.1':
    optional: true

  pnpm@12.16.1:
    optionalDependencies:
      '@pnpm/exe.darwin-arm64': 12.16.1
";
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("pnpm-lock.yaml");
    std::fs::write(&path, closure_lock).unwrap();
    let closure = parse(&path).unwrap();
    let mut manifest = PackageJson::default();
    manifest
        .dependencies
        .insert("pnpm".into(), "12.16.1".into());

    let existing = super::EnvLockfile::from_lockfile_content(&super::compose_with_env_document(
        PNPM12_ENV_DOC,
        "",
    ))
    .unwrap();
    assert!(existing.pins("12.16.0", &["pnpm"], Some("^12.16.0")));
    assert!(!existing.pins("12.16.1", &["pnpm"], None));

    let pin = BTreeMap::from([(
        "pnpm".to_string(),
        super::EnvDependency {
            specifier: "^12.16.0".into(),
            version: "12.16.1".into(),
        },
    )]);
    let env = super::render_package_manager_env(Some(&existing), pin, &closure, &manifest).unwrap();
    assert_eq!(
        env,
        "lockfileVersion: '9.0'

importers:

  .:
    configDependencies:
      my-config:
        specifier: 1.0.0
        version: 1.0.0
    packageManagerDependencies:
      pnpm:
        specifier: ^12.16.0
        version: 12.16.1

packages:

  '@pnpm/exe.darwin-arm64@12.16.1':
    resolution: {integrity: sha512-arm}
    cpu: [arm64]
    os: [darwin]

  my-config@1.0.0:
    resolution: {integrity: sha512-ccc}

  pnpm@12.16.1:
    resolution: {integrity: sha512-new}
    engines: {node: '>=18'}
    hasBin: true

snapshots:

  '@pnpm/exe.darwin-arm64@12.16.1':
    optional: true

  my-config@1.0.0: {}

  pnpm@12.16.1:
    optionalDependencies:
      '@pnpm/exe.darwin-arm64': 12.16.1
"
    );
}

#[test]
fn snapshot_optional_and_transitive_peer_deps_roundtrip() {
    let yaml = r#"lockfileVersion: '9.0'
settings:
  autoInstallPeers: true
importers:
  .:
    dependencies:
      '@reflink/reflink':
        specifier: ^0.1.19
        version: 0.1.19
      '@babel/generator':
        specifier: ^7.29.1
        version: 7.29.1
packages:
  '@reflink/reflink-darwin-arm64@0.1.19':
    resolution: {integrity: sha512-darwin}
    cpu: [arm64]
    os: [darwin]
  '@reflink/reflink@0.1.19':
    resolution: {integrity: sha512-reflink}
  '@babel/generator@7.29.1':
    resolution: {integrity: sha512-gen}
  '@babel/parser@7.29.2':
    resolution: {integrity: sha512-parser}
snapshots:
  '@reflink/reflink-darwin-arm64@0.1.19':
    optional: true
  '@reflink/reflink@0.1.19':
    optionalDependencies:
      '@reflink/reflink-darwin-arm64': 0.1.19
  '@babel/generator@7.29.1':
    dependencies:
      '@babel/parser': 7.29.2
    transitivePeerDependencies:
      - supports-color
  '@babel/parser@7.29.2': {}
"#;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("pnpm-lock.yaml");
    std::fs::write(&path, yaml).unwrap();

    let graph = parse(&path).unwrap();
    let darwin = graph
        .packages
        .get("@reflink/reflink-darwin-arm64@0.1.19")
        .expect("darwin snapshot present");
    assert!(darwin.optional, "optional: true must round-trip");

    let generator = graph
        .packages
        .get("@babel/generator@7.29.1")
        .expect("generator snapshot present");
    assert_eq!(
        generator.transitive_peer_dependencies,
        vec!["supports-color".to_string()],
    );

    let parser_pkg = graph.packages.get("@babel/parser@7.29.2").unwrap();
    assert!(!parser_pkg.optional);
    assert!(parser_pkg.transitive_peer_dependencies.is_empty());

    let manifest = PackageJson {
        name: Some("rt".to_string()),
        version: Some("0.0.0".to_string()),
        dependencies: [
            ("@reflink/reflink".to_string(), "^0.1.19".to_string()),
            ("@babel/generator".to_string(), "^7.29.1".to_string()),
        ]
        .into_iter()
        .collect(),
        ..Default::default()
    };
    let out_path = dir.path().join("out.yaml");
    write(&out_path, &graph, &manifest).unwrap();
    let written = std::fs::read_to_string(&out_path).unwrap();

    assert!(
        written.contains("optional: true"),
        "writer must emit optional: true; got:\n{written}"
    );
    assert!(
        written.contains("transitivePeerDependencies:"),
        "writer must emit transitivePeerDependencies; got:\n{written}"
    );
    assert!(
        written.contains("- supports-color"),
        "writer must list bubbled peers; got:\n{written}"
    );

    // Field order within a snapshot must match pnpm's
    // `LockfilePackageSnapshot` emit order so a round-trip stays
    // diff-clean against pnpm's own output: dependencies →
    // optionalDependencies → transitivePeerDependencies → optional.
    // The `@babel/generator` snapshot has `dependencies` followed
    // by `transitivePeerDependencies`, which is the pair Greptile
    // flagged as ordered wrong.
    let deps_line = "\n    dependencies:\n";
    let tpd_line = "\n    transitivePeerDependencies:\n";
    let deps_at = written.find(deps_line).expect("dependencies line emitted");
    let tpd_at = written
        .find(tpd_line)
        .expect("transitivePeerDependencies line emitted");
    assert!(
        deps_at < tpd_at,
        "dependencies must precede transitivePeerDependencies; got:\n{written}"
    );

    let reparsed = parse(&out_path).unwrap();
    assert!(
        reparsed
            .packages
            .get("@reflink/reflink-darwin-arm64@0.1.19")
            .unwrap()
            .optional
    );
    assert_eq!(
        reparsed
            .packages
            .get("@babel/generator@7.29.1")
            .unwrap()
            .transitive_peer_dependencies,
        vec!["supports-color".to_string()]
    );
}

#[test]
fn adversarial_native_pnpm_features_roundtrip_together() {
    let yaml = r#"lockfileVersion: '9.0'

settings:
  autoInstallPeers: false
  excludeLinksFromLockfile: false
  lockfileIncludeTarballUrl: true

overrides:
  is-number: 6.0.0
  react: 'catalog:'

patchedDependencies:
  is-odd@3.0.1:
    path: patches/is-odd@3.0.1.patch
    hash: deadbeefdeadbeefdeadbeefdeadbeefdeadbeefdeadbeefdeadbeefdeadbeef

catalogs:
  default:
    react:
      specifier: ^18.2.0
      version: 18.2.0
  evens:
    is-even:
      specifier: ^1.0.0
      version: 1.0.0

importers:

  .:
    dependencies:
      odd-alias:
        specifier: npm:is-odd@3.0.1
        version: is-odd@3.0.1
      react:
        specifier: 'catalog:'
        version: 18.2.0
    devDependencies:
      peer-host:
        specifier: 1.0.0
        version: 1.0.0(@types/node@20.11.0)
    optionalDependencies:
      fsevents:
        specifier: ^2.3.3
        version: 2.3.3
    skippedOptionalDependencies:
      optional-native:
        specifier: ^1.0.0
        version: 1.0.0

packages:

  '@types/node@20.11.0':
    resolution: {integrity: sha512-types}

  fsevents@2.3.3:
    resolution: {integrity: sha512-fsevents, tarball: https://registry.npmjs.org/fsevents/-/fsevents-2.3.3.tgz}
    os: [darwin]
    cpu: [x64]

  is-number@6.0.0:
    resolution: {integrity: sha512-number}

  is-odd@3.0.1:
    resolution: {integrity: sha512-odd, tarball: https://registry.npmjs.org/is-odd/-/is-odd-3.0.1.tgz}

  peer-host@1.0.0(@types/node@20.11.0):
    resolution: {integrity: sha512-peer}
    peerDependencies:
      '@types/node': '>=20'
    peerDependenciesMeta:
      '@types/node':
        optional: true

  react@18.2.0:
    resolution: {integrity: sha512-react}

ignoredOptionalDependencies:
  - optional-native

snapshots:

  '@types/node@20.11.0': {}

  fsevents@2.3.3:
    optional: true

  is-number@6.0.0: {}

  is-odd@3.0.1:
    dependencies:
      is-number: 6.0.0
    transitivePeerDependencies:
      - '@types/node'

  peer-host@1.0.0(@types/node@20.11.0): {}

  react@18.2.0: {}
"#;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("pnpm-lock.yaml");
    std::fs::write(&path, yaml).unwrap();

    let graph = parse(&path).unwrap();

    assert!(!graph.settings.auto_install_peers);
    assert!(graph.settings.lockfile_include_tarball_url);
    assert_eq!(graph.overrides.get("react").unwrap(), "catalog:");
    // pnpm's patch value is a hash; the legacy `{ path, hash }` object
    // is read for its hash only, and the path map stays empty.
    assert!(graph.patched_dependencies.is_empty());
    assert_eq!(
        graph.patched_dependency_hashes.get("is-odd@3.0.1").unwrap(),
        "deadbeefdeadbeefdeadbeefdeadbeefdeadbeefdeadbeefdeadbeefdeadbeef"
    );
    assert_eq!(
        graph.catalogs["evens"]["is-even"].specifier, "^1.0.0",
        "named catalogs must survive parse"
    );
    assert!(
        graph
            .ignored_optional_dependencies
            .contains("optional-native")
    );
    assert_eq!(
        graph.skipped_optional_dependencies["."]["optional-native"],
        "^1.0.0"
    );

    let root = graph.importers.get(".").expect("root importer");
    let alias_dep = root.iter().find(|d| d.name == "odd-alias").unwrap();
    assert_eq!(alias_dep.dep_path, "odd-alias@3.0.1");
    assert_eq!(alias_dep.specifier.as_deref(), Some("npm:is-odd@3.0.1"));
    let peer_dep = root.iter().find(|d| d.name == "peer-host").unwrap();
    assert_eq!(peer_dep.dep_type, DepType::Dev);
    let optional_dep = root.iter().find(|d| d.name == "fsevents").unwrap();
    assert_eq!(optional_dep.dep_type, DepType::Optional);

    let alias_pkg = graph.packages.get("odd-alias@3.0.1").unwrap();
    assert_eq!(alias_pkg.alias_of.as_deref(), Some("is-odd"));
    assert_eq!(
        alias_pkg
            .transitive_peer_dependencies
            .iter()
            .map(String::as_str)
            .collect::<Vec<_>>(),
        vec!["@types/node"]
    );
    let fsevents = graph.packages.get("fsevents@2.3.3").unwrap();
    assert!(fsevents.optional);
    assert_eq!(fsevents.os.as_slice(), ["darwin"]);
    assert_eq!(fsevents.cpu.as_slice(), ["x64"]);
    assert_eq!(
        fsevents.tarball_url.as_deref(),
        Some("https://registry.npmjs.org/fsevents/-/fsevents-2.3.3.tgz")
    );
    let peer_host = graph
        .packages
        .get("peer-host@1.0.0(@types/node@20.11.0)")
        .unwrap();
    assert_eq!(peer_host.peer_dependencies["@types/node"], ">=20");
    assert!(peer_host.peer_dependencies_meta["@types/node"].optional);

    let manifest = PackageJson {
        name: Some("adversarial-native-pnpm".to_string()),
        version: Some("1.0.0".to_string()),
        dependencies: [
            ("odd-alias".to_string(), "npm:is-odd@3.0.1".to_string()),
            ("react".to_string(), "catalog:".to_string()),
        ]
        .into_iter()
        .collect(),
        dev_dependencies: [("peer-host".to_string(), "1.0.0".to_string())]
            .into_iter()
            .collect(),
        optional_dependencies: [("fsevents".to_string(), "^2.3.3".to_string())]
            .into_iter()
            .collect(),
        ..Default::default()
    };
    let out = dir.path().join("out.yaml");
    write(&out, &graph, &manifest).unwrap();
    let written = std::fs::read_to_string(&out).unwrap();

    for needle in [
        "lockfileIncludeTarballUrl: true",
        "overrides:",
        "patchedDependencies:",
        "catalogs:",
        "skippedOptionalDependencies:",
        "ignoredOptionalDependencies:",
        "aliasOf: is-odd",
        "peerDependencies:",
        "peerDependenciesMeta:",
        "transitivePeerDependencies:",
        "optional: true",
        "tarball: https://registry.npmjs.org/fsevents/-/fsevents-2.3.3.tgz",
    ] {
        assert!(
            written.contains(needle),
            "missing {needle:?} in:\n{written}"
        );
    }

    let catalogs_at = written.find("\ncatalogs:").expect("catalogs");
    let overrides_at = written.find("\noverrides:").expect("overrides");
    let patched_at = written
        .find("\npatchedDependencies:")
        .expect("patchedDependencies");
    let importers_at = written.find("\nimporters:").expect("importers");
    assert!(
        catalogs_at < overrides_at && overrides_at < patched_at && patched_at < importers_at,
        "pnpm top-level section order drifted:\n{written}"
    );
    let packages_at = written.find("\npackages:").expect("packages");
    let ignored_at = written
        .find("\nignoredOptionalDependencies:")
        .expect("ignored optional");
    let snapshots_at = written.find("\nsnapshots:").expect("snapshots");
    assert!(
        packages_at < ignored_at && ignored_at < snapshots_at,
        "ignoredOptionalDependencies must stay between packages and snapshots:\n{written}"
    );

    let reparsed = parse(&out).unwrap();
    assert_eq!(
        reparsed
            .patched_dependency_hashes
            .get("is-odd@3.0.1")
            .unwrap_or_else(|| panic!("patched dep hash lost after reparse:\n{written}")),
        "deadbeefdeadbeefdeadbeefdeadbeefdeadbeefdeadbeefdeadbeefdeadbeef"
    );
    assert_eq!(reparsed.catalogs["default"]["react"].version, "18.2.0");
    assert_eq!(
        reparsed
            .packages
            .get("odd-alias@3.0.1")
            .unwrap_or_else(|| panic!("alias package lost after reparse:\n{written}"))
            .alias_of
            .as_deref(),
        Some("is-odd")
    );
    assert!(reparsed.packages.get("fsevents@2.3.3").unwrap().optional);
    assert_eq!(
        reparsed.skipped_optional_dependencies["."]["optional-native"],
        "^1.0.0"
    );
}

/// Every dep-path-shaped reference to a patched package carries the
/// `(patch_hash=…)` marker — the importer's resolved version, the
/// `snapshots:` key, and a dependent's snapshot dependency tail — with
/// the marker seated before the peer-context suffix. The re-emit half
/// is the load-bearing one: a graph parsed straight back from a pnpm
/// lockfile carries hashes and *no* paths (the reader drops them), and
/// the writer must still decorate from the stored hash alone, or every
/// patched package silently changes identity on the next write.
#[test]
fn pnpm_patch_hash_decorates_direct_transitive_and_peer_context_refs() {
    let yaml = r#"lockfileVersion: '9.0'

settings:
  autoInstallPeers: true
  excludeLinksFromLockfile: false

importers:

  .:
    dependencies:
      consumer:
        specifier: 1.0.0
        version: 1.0.0
      is-odd:
        specifier: 3.0.1
        version: 3.0.1(react@19.0.0)

packages:

  consumer@1.0.0: {}

  is-odd@3.0.1:
    peerDependencies:
      react: '*'

  react@19.0.0: {}

snapshots:

  consumer@1.0.0:
    dependencies:
      is-odd: 3.0.1(react@19.0.0)

  is-odd@3.0.1(react@19.0.0):
    dependencies:
      react: 19.0.0

  react@19.0.0: {}
"#;
    let dir = tempfile::tempdir().unwrap();
    let lockfile_path = dir.path().join("pnpm-lock.yaml");
    std::fs::write(&lockfile_path, yaml).unwrap();
    // sha256 of the patch file's CRLF-normalized contents, as
    // `record_patches_on_graph` records it before any install writes.
    let hash = "2751a3a2f303ad21752038085e2b8c5f98ecff61a2e4ebbd43506a941725be80";

    let mut graph = parse(&lockfile_path).unwrap();
    graph.patched_dependencies.insert(
        "is-odd@3.0.1".to_string(),
        "patches/is-odd@3.0.1.patch".to_string(),
    );
    graph
        .patched_dependency_hashes
        .insert("is-odd@3.0.1".to_string(), hash.to_string());
    write(&lockfile_path, &graph, &PackageJson::default()).unwrap();
    let written = std::fs::read_to_string(&lockfile_path).unwrap();

    assert!(
        written.contains(&format!(
            "patchedDependencies:\n  is-odd@3.0.1:\n    hash: {hash}\n    path: patches/is-odd@3.0.1.patch"
        )),
        "top-level {{ hash, path }} patch entry missing:\n{written}"
    );
    let decorated = format!("3.0.1(patch_hash={hash})(react@19.0.0)");
    assert_eq!(
        written.matches(&decorated).count(),
        3,
        "direct, transitive, and snapshot refs must all be decorated:\n{written}"
    );

    // Re-emit from the parsed graph: the reader keeps the hash and drops
    // the path, so this is the path-less case the writer must still
    // decorate from.
    let reparsed = parse(&lockfile_path).unwrap();
    assert!(reparsed.patched_dependencies.is_empty());
    write(&lockfile_path, &reparsed, &PackageJson::default()).unwrap();
    let rewritten = std::fs::read_to_string(&lockfile_path).unwrap();
    assert!(
        rewritten.contains(&format!(
            "patchedDependencies:\n  is-odd@3.0.1:\n    hash: {hash}"
        )),
        "stored top-level patch hash was not preserved:\n{rewritten}"
    );
    assert_eq!(
        rewritten.matches(&decorated).count(),
        3,
        "a stored patch hash must decorate every reference with no path on the graph:\n{rewritten}"
    );
}

/// pnpm repeats a peer's whole dep path in the suffix of what it was resolved
/// with, the patch hash included, and refuses a frozen install without it. The same
/// goes for a package from an archive or a git repository. A peer that a cycle cut
/// down to `name@version` carries none.
#[test]
fn pnpm_patch_hash_decorates_every_peer_reference() {
    let hash = "2751a3a2f303ad21752038085e2b8c5f98ecff61a2e4ebbd43506a941725be80";
    let dom = format!("dom@1.0.0(patch_hash={hash})(react@19.0.0)");
    let git = "git-dom@https://codeload.github.com/acme/git-dom/tar.gz/4a6d2f1b7c3e8d905162738495a6b7c8d9e0f1a2";
    let git_dom = format!("{git}(patch_hash={hash})");
    let clone =
        "git+ssh://git@git.example.com/acme/repo.git#4a6d2f1b7c3e8d905162738495a6b7c8d9e0f1a2";
    let kit = format!("@acme/kit@file:packages/kit({dom})");
    let yaml = format!(
        r#"lockfileVersion: '9.0'

settings:
  autoInstallPeers: true
  excludeLinksFromLockfile: false

patchedDependencies:
  dom@1.0.0:
    hash: {hash}
  git-dom@1.0.0:
    hash: {hash}
  loop-a@1.0.0:
    hash: {hash}
  pack@1.0.0:
    hash: {hash}
  repo@1.0.0:
    hash: {hash}

importers:

  .:
    dependencies:
      '@acme/kit':
        specifier: file:packages/kit
        version: file:packages/kit({dom})
      dom:
        specifier: 1.0.0
        version: 1.0.0(patch_hash={hash})(react@19.0.0)
      form:
        specifier: 1.0.0
        version: 1.0.0({dom})({git_dom})
      loop-a:
        specifier: 1.0.0
        version: 1.0.0(patch_hash={hash})(loop-b@1.0.0)
      pack:
        specifier: file:vendor/pack-1.0.0.tgz
        version: file:vendor/pack-1.0.0.tgz(patch_hash={hash})
      page:
        specifier: 1.0.0
        version: 1.0.0(form@1.0.0({dom})({git_dom}))
      panel:
        specifier: 1.0.0
        version: 1.0.0({kit})
      repo:
        specifier: git+ssh://git@git.example.com/acme/repo.git
        version: {clone}(patch_hash={hash})

packages:

  '@acme/kit@file:packages/kit':
    resolution: {{directory: packages/kit, type: directory}}
    peerDependencies:
      dom: '*'

  dom@1.0.0:
    resolution: {{integrity: sha512-dom}}
    peerDependencies:
      react: '*'

  form@1.0.0:
    resolution: {{integrity: sha512-form}}
    version: 1.0.0
    peerDependencies:
      dom: '*'
      git-dom: '*'

  {git}:
    resolution: {{gitHosted: true, integrity: sha512-git, tarball: {tarball}}}
    version: 1.0.0

  loop-a@1.0.0:
    resolution: {{integrity: sha512-a}}
    peerDependencies:
      loop-b: '*'

  loop-b@1.0.0:
    resolution: {{integrity: sha512-b}}
    peerDependencies:
      loop-a: '*'

  pack@file:vendor/pack-1.0.0.tgz:
    resolution: {{integrity: sha512-pack, tarball: file:vendor/pack-1.0.0.tgz}}
    version: 1.0.0

  page@1.0.0:
    resolution: {{integrity: sha512-page}}
    version: 1.0.0
    peerDependencies:
      form: '*'

  panel@1.0.0:
    resolution: {{integrity: sha512-panel}}
    version: 1.0.0
    peerDependencies:
      '@acme/kit': '*'

  react@19.0.0:
    resolution: {{integrity: sha512-react}}

  repo@{clone}:
    resolution: {{commit: {commit}, repo: ssh://git@git.example.com/acme/repo.git, type: git}}
    version: 1.0.0

snapshots:

  '{kit}':
    dependencies:
      dom: 1.0.0(patch_hash={hash})(react@19.0.0)

  dom@1.0.0(patch_hash={hash})(react@19.0.0):
    dependencies:
      react: 19.0.0

  form@1.0.0({dom})({git_dom}):
    dependencies:
      dom: 1.0.0(patch_hash={hash})(react@19.0.0)
      git-dom: {tarball}(patch_hash={hash})

  {git_dom}: {{}}

  loop-a@1.0.0(patch_hash={hash})(loop-b@1.0.0):
    dependencies:
      loop-b: 1.0.0(loop-a@1.0.0)

  loop-b@1.0.0(loop-a@1.0.0):
    dependencies:
      loop-a: 1.0.0(patch_hash={hash})(loop-b@1.0.0)

  pack@file:vendor/pack-1.0.0.tgz(patch_hash={hash}): {{}}

  page@1.0.0(form@1.0.0({dom})({git_dom})):
    dependencies:
      form: 1.0.0({dom})({git_dom})

  panel@1.0.0({kit}):
    dependencies:
      '@acme/kit': file:packages/kit({dom})

  react@19.0.0: {{}}

  repo@{clone}(patch_hash={hash}): {{}}
"#,
        tarball = &git["git-dom@".len()..],
        commit = &clone[clone.len() - 40..],
    );
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("pnpm-lock.yaml");
    std::fs::write(&path, &yaml).unwrap();
    let graph = parse(&path).unwrap();
    assert!(graph.packages.keys().all(|key| !key.contains("patch_hash")));
    let manifest = PackageJson {
        dependencies: [
            ("@acme/kit", "file:packages/kit"),
            ("dom", "1.0.0"),
            ("form", "1.0.0"),
            ("loop-a", "1.0.0"),
            ("pack", "file:vendor/pack-1.0.0.tgz"),
            ("page", "1.0.0"),
            ("panel", "1.0.0"),
            ("repo", "git+ssh://git@git.example.com/acme/repo.git"),
        ]
        .map(|(name, spec)| (name.to_string(), spec.to_string()))
        .into(),
        ..Default::default()
    };
    write(&path, &graph, &manifest).unwrap();
    let written = std::fs::read_to_string(&path).unwrap();
    assert_eq!(written, yaml, "{written}");
}

#[test]
fn write_pnpm_lockfile_uses_native_alias_shape() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("pnpm-lock.yaml");
    let manifest = PackageJson {
        name: Some("alias-native-pnpm".to_string()),
        version: Some("1.0.0".to_string()),
        dependencies: [("odd-alias".to_string(), "npm:is-odd@3.0.1".to_string())]
            .into_iter()
            .collect(),
        ..Default::default()
    };
    let graph = LockfileGraph {
        importers: [(
            ".".to_string(),
            vec![DirectDep {
                name: "odd-alias".to_string(),
                dep_path: "odd-alias@3.0.1".to_string(),
                dep_type: DepType::Production,
                specifier: Some("npm:is-odd@3.0.1".to_string()),
            }],
        )]
        .into_iter()
        .collect(),
        packages: [
            (
                "odd-alias@3.0.1".to_string(),
                LockedPackage {
                    name: "odd-alias".to_string(),
                    version: "3.0.1".to_string(),
                    integrity: Some("sha512-odd".to_string()),
                    dep_path: "odd-alias@3.0.1".to_string(),
                    alias_of: Some("is-odd".to_string()),
                    ..Default::default()
                },
            ),
            (
                "consumer@1.0.0".to_string(),
                LockedPackage {
                    name: "consumer".to_string(),
                    version: "1.0.0".to_string(),
                    integrity: Some("sha512-consumer".to_string()),
                    dep_path: "consumer@1.0.0".to_string(),
                    dependencies: [(
                        "odd-alias".to_string(),
                        "3.0.1(peer-host@1.0.0)".to_string(),
                    )]
                    .into_iter()
                    .collect(),
                    ..Default::default()
                },
            ),
        ]
        .into_iter()
        .collect(),
        ..Default::default()
    };

    write(&path, &graph, &manifest).unwrap();
    let written = std::fs::read_to_string(&path).unwrap();
    assert!(written.contains("version: is-odd@3.0.1"), "{written}");
    assert!(written.contains("is-odd@3.0.1:"), "{written}");
    assert!(
        written.contains("odd-alias: is-odd@3.0.1(peer-host@1.0.0)"),
        "{written}"
    );
    assert!(!written.contains("aliasOf:"), "{written}");

    let reparsed = parse(&path).unwrap();
    let alias_pkg = reparsed.packages.get("odd-alias@3.0.1").unwrap();
    assert_eq!(alias_pkg.alias_of.as_deref(), Some("is-odd"));
}

/// The project's row spells the alias as pnpm does, and the package has it as its key.
#[test]
fn an_alias_is_found_under_its_own_key() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("pnpm-lock.yaml");
    std::fs::write(
        &path,
        r#"
lockfileVersion: '9.0'

importers:
  .:
    dependencies:
      express-fork:
        specifier: npm:express@^4.22.1
        version: express@4.22.1

packages:
  express-fork@4.22.1:
    resolution: {integrity: sha512-fake}
    aliasOf: express

snapshots:
  express-fork@4.22.1: {}
"#,
    )
    .unwrap();

    let graph = parse(&path).unwrap();

    let keys: Vec<_> = graph.packages.keys().collect();
    assert_eq!(keys, ["express-fork@4.22.1"]);
    assert_eq!(graph.importers["."][0].dep_path, *keys[0]);
    assert_eq!(graph.packages[keys[0]].registry_name(), "express");
}

#[test]
fn parse_synthesizes_npm_alias_from_pnpm_v9_lockfile() {
    // pnpm v9 encodes npm-aliases implicitly (importer key is the
    // alias, `version:` is `<real>@<resolved>`, no `aliasOf:`
    // field on the package entry). The reader must reconstruct
    // an alias-keyed LockedPackage with `alias_of=Some(real)` so
    // the linker creates `node_modules/<alias>` correctly.
    // Repro: https://github.com/rubnogueira/aube-exotic-bug
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("pnpm-lock.yaml");
    std::fs::write(
        &path,
        r#"
lockfileVersion: '9.0'

importers:
  .:
    dependencies:
      express-fork:
        specifier: npm:express@^4.22.1
        version: express@4.22.1

packages:
  express@4.22.1:
    resolution: {integrity: sha512-fake}
    engines: {node: '>= 0.10.0'}

snapshots:
  express@4.22.1: {}
"#,
    )
    .unwrap();

    let graph = parse(&path).unwrap();

    let root = graph.importers.get(".").expect("root importer");
    assert_eq!(root.len(), 1);
    let dep = &root[0];
    assert_eq!(dep.name, "express-fork", "DirectDep keeps the alias name");
    assert_eq!(
        dep.dep_path, "express-fork@4.22.1",
        "DirectDep dep_path is alias-keyed (not the malformed express-fork@express@4.22.1)"
    );
    assert_eq!(dep.specifier.as_deref(), Some("npm:express@^4.22.1"));

    let pkg = graph
        .packages
        .get("express-fork@4.22.1")
        .expect("synthesized alias-keyed package");
    assert_eq!(pkg.name, "express-fork");
    assert_eq!(pkg.alias_of.as_deref(), Some("express"));
    assert_eq!(pkg.dep_path, "express-fork@4.22.1");
    // The real-keyed entry is dropped: nothing else in this lockfile
    // reaches `express@4.22.1`, and the writer regenerates that key
    // from the alias clone via `alias_of`, so keeping it only made the
    // parsed graph disagree with a fresh resolve (#578). An entry that
    // IS still referenced survives — see
    // `parse_keeps_alias_target_shared_with_another_consumer`.
    assert!(
        !graph.packages.contains_key("express@4.22.1"),
        "unreferenced alias target must not linger as a parse-only artifact"
    );
    assert_eq!(graph.packages.len(), 1);
}

#[test]
fn parse_keeps_alias_target_shared_with_another_consumer() {
    // The counterpart to the drop above: `string-width@4.2.3` is reached
    // BOTH through the `string-width-cjs` alias and through
    // `wrap-ansi@7.0.0`'s own edge (the real `@isaacs/cliui` shape). The
    // canonical entry is load-bearing here and must survive.
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("pnpm-lock.yaml");
    std::fs::write(
        &path,
        r#"
lockfileVersion: '9.0'

importers:

  .:
    dependencies:
      string-width-cjs:
        specifier: npm:string-width@^4.2.0
        version: string-width@4.2.3
      wrap-ansi:
        specifier: ^7.0.0
        version: wrap-ansi@7.0.0

packages:

  string-width@4.2.3:
    resolution: {integrity: sha512-fake1}

  wrap-ansi@7.0.0:
    resolution: {integrity: sha512-fake2}

snapshots:

  string-width@4.2.3: {}

  wrap-ansi@7.0.0:
    dependencies:
      string-width: 4.2.3
"#,
    )
    .unwrap();

    let graph = parse(&path).unwrap();

    let aliased = graph
        .packages
        .get("string-width-cjs@4.2.3")
        .expect("synthesized alias-keyed package");
    assert_eq!(aliased.alias_of.as_deref(), Some("string-width"));

    let real = graph
        .packages
        .get("string-width@4.2.3")
        .expect("alias target reached by wrap-ansi must survive the sweep");
    assert_eq!(real.name, "string-width");
    assert!(real.alias_of.is_none());
}

#[test]
fn parse_synthesizes_npm_alias_from_pnpm_lockfile_catalog_specifier() {
    // pnpm-resolved catalog aliases keep `specifier: 'catalog:'`
    // in the importer block while the `version:` field already
    // carries the resolved alias (`<real>@<resolved>`). The
    // reader must detect the alias from the version shape alone
    // — gating on `specifier.starts_with("npm:")` would silently
    // drop the dep and leave node_modules empty.
    // Repro:
    //   https://github.com/aubepkg/aube/discussions/383#discussioncomment-16759640
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("pnpm-lock.yaml");
    std::fs::write(
        &path,
        r#"
lockfileVersion: '9.0'

catalogs:
  default:
    beamcoder:
      specifier: npm:beamcoder-prebuild@0.7.1-rc.18
      version: 0.7.1-rc.18

importers:
  packages/app:
    dependencies:
      beamcoder:
        specifier: 'catalog:'
        version: beamcoder-prebuild@0.7.1-rc.18

packages:
  beamcoder-prebuild@0.7.1-rc.18:
    resolution: {integrity: sha512-fake}

snapshots:
  beamcoder-prebuild@0.7.1-rc.18: {}
"#,
    )
    .unwrap();

    let graph = parse(&path).unwrap();
    let app = graph
        .importers
        .get("packages/app")
        .expect("packages/app importer");
    assert_eq!(app.len(), 1, "alias-resolved catalog dep must be parsed");
    let dep = &app[0];
    assert_eq!(dep.name, "beamcoder", "DirectDep keeps the alias name");
    assert_eq!(
        dep.dep_path, "beamcoder@0.7.1-rc.18",
        "DirectDep dep_path is alias-keyed"
    );
    assert_eq!(dep.specifier.as_deref(), Some("catalog:"));

    let pkg = graph
        .packages
        .get("beamcoder@0.7.1-rc.18")
        .expect("synthesized alias-keyed package");
    assert_eq!(pkg.name, "beamcoder");
    assert_eq!(pkg.alias_of.as_deref(), Some("beamcoder-prebuild"));
}

#[test]
fn parse_synthesizes_npm_alias_when_real_name_is_scoped() {
    // Scoped real package + non-scoped alias: `parse_dep_path` must
    // correctly split `@scope/pkg` from the version when the
    // version field is `@scope/pkg@1.0.0`.
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("pnpm-lock.yaml");
    std::fs::write(
        &path,
        r#"
lockfileVersion: '9.0'

importers:
  .:
    dependencies:
      types-alias:
        specifier: npm:@types/node@^20.0.0
        version: '@types/node@20.11.0'

packages:
  '@types/node@20.11.0':
    resolution: {integrity: sha512-fake}

snapshots:
  '@types/node@20.11.0': {}
"#,
    )
    .unwrap();

    let graph = parse(&path).unwrap();

    let root = graph.importers.get(".").expect("root importer");
    assert_eq!(root[0].name, "types-alias");
    assert_eq!(root[0].dep_path, "types-alias@20.11.0");

    let pkg = graph
        .packages
        .get("types-alias@20.11.0")
        .expect("synthesized alias-keyed package");
    assert_eq!(pkg.name, "types-alias");
    assert_eq!(pkg.alias_of.as_deref(), Some("@types/node"));
    // Nothing else reaches the scoped target, so it does not linger as a
    // parse-only artifact — the sweep keys off the full scoped spelling
    // rather than mis-splitting it (#578).
    assert!(!graph.packages.contains_key("@types/node@20.11.0"));
}

/// pnpm keys a local package by the name in its own `package.json` and spells
/// that name on an edge that has another. The graph holds it under the edge's
/// name alone, as a fresh resolve builds it, and is written back as it was.
#[test]
fn a_local_package_under_another_name_round_trips() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("pnpm-lock.yaml");
    let lockfile = r#"lockfileVersion: '9.0'

settings:
  autoInstallPeers: true
  excludeLinksFromLockfile: false

importers:

  .:
    dependencies:
      consumer:
        specifier: 1.0.0
        version: 1.0.0(@acme/database@file:packages/database)
      db:
        specifier: file:./packages/database
        version: '@acme/database@file:packages/database'
      holder:
        specifier: file:./holder
        version: file:holder
      packed:
        specifier: file:./real.tgz
        version: real@file:real.tgz

packages:

  '@acme/database@file:packages/database':
    resolution: {directory: packages/database, type: directory}

  consumer@1.0.0:
    resolution: {integrity: sha512-consumer}
    version: 1.0.0
    peerDependencies:
      db: '*'

  holder@file:holder:
    resolution: {directory: holder, type: directory}

  real@file:real.tgz:
    resolution: {integrity: sha512-fake, tarball: file:real.tgz}
    version: 1.0.0

snapshots:

  '@acme/database@file:packages/database': {}

  consumer@1.0.0(@acme/database@file:packages/database):
    dependencies:
      db: '@acme/database@file:packages/database'

  holder@file:holder:
    dependencies:
      inner: '@acme/database@file:packages/database'

  real@file:real.tgz: {}
"#;
    std::fs::write(&path, lockfile).unwrap();

    let graph = parse(&path).unwrap();
    let database = LocalSource::Directory("packages/database".into());
    let packed = LocalSource::Tarball("real.tgz".into());
    let keys: Vec<&String> = graph.packages.keys().collect();
    let mut expected = [
        database.dep_path("db"),
        LocalSource::Directory("holder".into()).dep_path("holder"),
        database.dep_path("inner"),
        packed.dep_path("packed"),
        format!("consumer@1.0.0({})", database.dep_path("@acme/database")),
    ];
    expected.sort();
    assert_eq!(keys, expected.iter().collect::<Vec<_>>());
    let direct = |name: &str| {
        let dep = graph.importers["."].iter().find(|dep| dep.name == name);
        &graph.packages[&dep.unwrap().dep_path]
    };
    assert_eq!(direct("db").alias_of.as_deref(), Some("@acme/database"));
    assert_eq!(direct("packed").alias_of.as_deref(), Some("real"));

    write(&path, &graph, &PackageJson::default()).unwrap();
    assert_eq!(std::fs::read_to_string(&path).unwrap(), lockfile);

    // A lockfile that isn't pnpm's keys it by the edge's name and has the own one
    // in a field, which a build rule may be written for.
    let path = dir.path().join("nub.lock");
    write(&path, &graph, &PackageJson::default()).unwrap();
    let reread = parse(&path).unwrap();
    for (key, pkg) in &graph.packages {
        assert_eq!(reread.packages[key].alias_of, pkg.alias_of, "{key}");
    }
}

/// The edge to a renamed tarball or git package was left at the URL while the
/// package moved to its hashed key, so an install skipped the dependency and
/// still succeeded.
#[test]
fn a_renamed_tarball_or_git_dependency_reaches_its_package() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("pnpm-lock.yaml");
    let lockfile = r#"lockfileVersion: '9.0'

settings:
  autoInstallPeers: true
  excludeLinksFromLockfile: false

importers:

  .:
    dependencies:
      cloned:
        specifier: git+ssh://git@example.com/acme/tool.git
        version: '@acme/tool@git+ssh://git@example.com/acme/tool.git#0123456789abcdef0123456789abcdef01234567(core@1.0.0)'
      consumer:
        specifier: 1.0.0
        version: 1.0.0(real@https://example.com/real.tgz(core@1.0.0))
      core:
        specifier: 1.0.0
        version: 1.0.0
      packed:
        specifier: https://example.com/real.tgz
        version: real@https://example.com/real.tgz(core@1.0.0)
      renamed:
        specifier: npm:consumer@1.0.0
        version: consumer@1.0.0(real@https://example.com/real.tgz(core@1.0.0))

packages:

  '@acme/tool@git+ssh://git@example.com/acme/tool.git#0123456789abcdef0123456789abcdef01234567':
    resolution: {commit: 0123456789abcdef0123456789abcdef01234567, repo: git+ssh://git@example.com/acme/tool.git, type: git}
    version: 1.2.3
    peerDependencies:
      core: '*'

  consumer@1.0.0:
    resolution: {integrity: sha512-consumer}
    version: 1.0.0
    peerDependencies:
      packed: '*'

  core@1.0.0:
    resolution: {integrity: sha512-core}

  plain@https://example.com/plain.tgz:
    resolution: {integrity: sha512-plain, tarball: https://example.com/plain.tgz}
    version: 1.2.3

  real@https://example.com/real.tgz:
    resolution: {integrity: sha512-real, tarball: https://example.com/real.tgz}
    version: 1.2.3
    peerDependencies:
      core: '*'

snapshots:

  '@acme/tool@git+ssh://git@example.com/acme/tool.git#0123456789abcdef0123456789abcdef01234567(core@1.0.0)':
    dependencies:
      core: 1.0.0

  consumer@1.0.0(real@https://example.com/real.tgz(core@1.0.0)):
    dependencies:
      inner: plain@https://example.com/plain.tgz
      packed: real@https://example.com/real.tgz(core@1.0.0)

  core@1.0.0: {}

  plain@https://example.com/plain.tgz: {}

  real@https://example.com/real.tgz(core@1.0.0):
    dependencies:
      core: 1.0.0
"#;
    std::fs::write(&path, lockfile).unwrap();

    let graph = parse(&path).unwrap();
    for (name, real) in [("cloned", "@acme/tool"), ("packed", "real")] {
        let dep = graph.importers["."].iter().find(|dep| dep.name == name);
        let dep_path = &dep.unwrap().dep_path;
        let pkg = graph.packages.get(dep_path);
        let pkg = pkg.unwrap_or_else(|| panic!("{dep_path} in {:?}", graph.packages.keys()));
        assert_eq!(pkg.alias_of.as_deref(), Some(real));
    }

    write(&path, &graph, &PackageJson::default()).unwrap();
    assert_eq!(std::fs::read_to_string(&path).unwrap(), lockfile);
}

/// pnpm 10 and 11 leave an archive's address out of its resolution where that is the one
/// that the package has on its own registry. Its key still has it.
#[test]
fn an_archive_is_at_the_address_in_its_key() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("pnpm-lock.yaml");
    let address = "https://npm.example.com/@acme/lib/-/lib-1.0.0.tgz";
    let lockfile = format!(
        r"lockfileVersion: '9.0'

settings:
  autoInstallPeers: true
  excludeLinksFromLockfile: false

importers:

  .:
    dependencies:
      lib:
        specifier: {address}
        version: '@acme/lib@{address}'

packages:

  '@acme/lib@{address}':
    resolution: {{integrity: sha512-lib}}
    version: 1.0.0

snapshots:

  '@acme/lib@{address}': {{}}
"
    );
    std::fs::write(&path, &lockfile).unwrap();
    let graph = parse(&path).unwrap();
    let package = graph.packages.values().next().unwrap();
    let Some(LocalSource::RemoteTarball(archive)) = &package.local_source else {
        panic!("{package:?}");
    };
    assert_eq!(
        (&archive.url[..], &archive.integrity[..]),
        (address, "sha512-lib")
    );
}

#[test]
fn parse_synthesizes_npm_alias_whose_target_is_a_file_package() {
    // A `file:` dep consumed under a different in-tree name gets the
    // same implicit alias encoding as a registry alias — the importer
    // key is the alias and `version:` is `<real_name>@file:<path>` —
    // but the target package lives in the lockfile's local-package
    // set, not in `packages:`/`snapshots:` keyed by name@version.
    // The alias synthesis must resolve against local packages too, or
    // the whole lockfile fails to parse (which takes down read-only
    // commands along with install). Shape taken verbatim from
    // vitejs/vite's committed pnpm-lock.yaml (playground/ssr-deps),
    // found by differential corpus testing against vite.
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("pnpm-lock.yaml");
    std::fs::write(
        &path,
        r#"
lockfileVersion: '9.0'

importers:
  playground/ssr-deps:
    dependencies:
      '@vitejs/test-optimized-cjs-with-nested-external':
        specifier: file:./optimized-with-nested-external
        version: '@vitejs/test-optimized-with-nested-external@file:playground/ssr-deps/optimized-with-nested-external'
      '@vitejs/test-optimized-with-nested-external':
        specifier: file:./optimized-with-nested-external
        version: file:playground/ssr-deps/optimized-with-nested-external

packages:
  '@vitejs/test-optimized-with-nested-external@file:playground/ssr-deps/optimized-with-nested-external':
    resolution: {directory: playground/ssr-deps/optimized-with-nested-external, type: directory}

snapshots:
  '@vitejs/test-optimized-with-nested-external@file:playground/ssr-deps/optimized-with-nested-external': {}
"#,
    )
    .unwrap();

    let graph = parse(&path).unwrap();

    let importer = graph
        .importers
        .get("playground/ssr-deps")
        .expect("playground/ssr-deps importer");
    assert_eq!(importer.len(), 2);

    // Local packages are keyed by the FS-safe hashed form
    // (`LocalSource::dep_path`), never the raw `name@file:<path>`
    // spelling — the graph key doubles as the `.aube/` subdir name,
    // and the linker resolves a dep by looking `<name>@<tail>` up in
    // `graph.packages` directly. The synthesized alias clone must
    // land on the same convention or the linker never finds it.
    let source =
        LocalSource::Directory("playground/ssr-deps/optimized-with-nested-external".into());
    let alias_key = source.dep_path("@vitejs/test-optimized-cjs-with-nested-external");
    let real_key = source.dep_path("@vitejs/test-optimized-with-nested-external");

    for (name, key) in [
        (
            "@vitejs/test-optimized-cjs-with-nested-external",
            &alias_key,
        ),
        ("@vitejs/test-optimized-with-nested-external", &real_key),
    ] {
        let dep = importer
            .iter()
            .find(|d| d.name == name)
            .unwrap_or_else(|| panic!("importer dep {name} missing"));
        assert_eq!(
            &dep.dep_path, key,
            "importer DirectDep for {name} must point at the hashed local key"
        );
    }

    let alias_pkg = graph
        .packages
        .get(&alias_key)
        .expect("synthesized alias-keyed package for the file: target");
    assert_eq!(
        alias_pkg.name,
        "@vitejs/test-optimized-cjs-with-nested-external"
    );
    assert_eq!(
        alias_pkg.alias_of.as_deref(),
        Some("@vitejs/test-optimized-with-nested-external")
    );
    assert!(
        alias_pkg.local_source.is_some(),
        "alias clone keeps the file: local_source so the linker links the directory, not the registry"
    );

    let real_pkg = graph.packages.get(&real_key).expect("real file: entry");
    assert_eq!(real_pkg.name, "@vitejs/test-optimized-with-nested-external");
    assert!(real_pkg.alias_of.is_none());
}

#[test]
fn parse_synthesizes_npm_alias_for_transitive_deps() {
    // pnpm encodes npm-aliased *transitive* deps as
    // `<alias>: <real>@<resolved>` inside a snapshot's
    // dependencies map (e.g. `@isaacs/cliui@8.0.2` declares
    // `"string-width-cjs": "npm:string-width@^4.2.0"` and
    // pnpm resolves it as `string-width-cjs: string-width@4.2.3`).
    // The reader must rewrite the dep value to the resolved
    // version and synthesize the alias-keyed package entry, or
    // the linker creates a broken symlink to a non-existent
    // `string-width-cjs@string-width@4.2.3` virtual store dir
    // and the resolver's lockfile-reuse path enqueues a
    // transitive task with a malformed `string-width@4.2.3`
    // range that no string-width-cjs version can satisfy.
    // Repro: https://github.com/stevelandeydescript/aube-bug-repros/tree/main/npm-alias-resolution-failure
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("pnpm-lock.yaml");
    std::fs::write(
        &path,
        r#"
lockfileVersion: '9.0'

importers:
  .:
    dependencies:
      jackspeak:
        specifier: 4.1.1
        version: 4.1.1

packages:
  '@isaacs/cliui@8.0.2':
    resolution: {integrity: sha512-fake}
  jackspeak@4.1.1:
    resolution: {integrity: sha512-fake}
  string-width@4.2.3:
    resolution: {integrity: sha512-fake}
  string-width@5.1.2:
    resolution: {integrity: sha512-fake}

snapshots:
  '@isaacs/cliui@8.0.2':
    dependencies:
      string-width: 5.1.2
      string-width-cjs: string-width@4.2.3
  jackspeak@4.1.1:
    dependencies:
      '@isaacs/cliui': 8.0.2
  string-width@4.2.3: {}
  string-width@5.1.2: {}
"#,
    )
    .unwrap();

    let graph = parse(&path).unwrap();

    let cliui = graph
        .packages
        .get("@isaacs/cliui@8.0.2")
        .expect("cliui entry");
    assert_eq!(
        cliui.dependencies.get("string-width-cjs").unwrap(),
        "4.2.3",
        "transitive alias dep value rewritten from `string-width@4.2.3` to bare `4.2.3`"
    );
    assert_eq!(cliui.dependencies.get("string-width").unwrap(), "5.1.2");

    let alias = graph
        .packages
        .get("string-width-cjs@4.2.3")
        .expect("synthesized alias-keyed package for transitive");
    assert_eq!(alias.name, "string-width-cjs");
    assert_eq!(alias.alias_of.as_deref(), Some("string-width"));
    assert_eq!(alias.dep_path, "string-width-cjs@4.2.3");

    // In THIS fixture the cjs copy is reached only through the alias, so
    // the canonical entry goes (#578). The real `@isaacs/cliui` tree also
    // has `wrap-ansi@7.0.0` depending on `string-width@4.2.3` directly, and
    // there the entry survives — `parse_keeps_alias_target_shared_with_another_consumer`.
    assert!(!graph.packages.contains_key("string-width@4.2.3"));
    assert!(
        graph.packages.contains_key("string-width@5.1.2"),
        "the non-aliased sibling version is untouched by the sweep"
    );
}

// What Nub 0.11.5 wrote for `"foo": "npm:foo@^1"`. Read as an alias, it named a
// `foo@foo@1.0.0` no package had, and an install left `foo` out in silence.
#[test]
fn parse_reads_a_dependency_aliased_to_its_own_name() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("pnpm-lock.yaml");
    std::fs::write(
        &path,
        r#"
lockfileVersion: '9.0'

importers:
  .:
    dependencies:
      '@acme/ui':
        specifier: npm:@acme/ui@^1.0.0
        version: '@acme/ui@1.0.0(react@18.2.0)'
      react:
        specifier: 18.2.0
        version: 18.2.0

packages:
  '@acme/ui@1.0.0':
    resolution: {integrity: sha512-fake}
  react@18.2.0:
    resolution: {integrity: sha512-fake}
  tiny@2.0.0:
    resolution: {integrity: sha512-fake}

snapshots:
  '@acme/ui@1.0.0(react@18.2.0)':
    dependencies:
      react: 18.2.0
      tiny: tiny@2.0.0
  react@18.2.0: {}
  tiny@2.0.0: {}
"#,
    )
    .unwrap();

    let graph = parse(&path).unwrap();

    let direct = &graph.importers["."][0];
    assert_eq!(direct.dep_path, "@acme/ui@1.0.0(react@18.2.0)");
    let ui = &graph.packages[&direct.dep_path];
    assert_eq!(ui.alias_of, None);
    assert_eq!(ui.dependencies["tiny"], "2.0.0");
    assert!(graph.packages.contains_key("tiny@2.0.0"));
}

#[test]
fn parse_handles_npm_alias_for_transitive_deps_with_peer_suffix() {
    // Aliased transitive whose alias target carries a peer
    // suffix: `<alias>: <real>@<resolved>(peer@ver)`. The
    // peer-context tail must follow through to the synthetic
    // alias dep_path so the linker keys the same context.
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("pnpm-lock.yaml");
    std::fs::write(
        &path,
        r#"
lockfileVersion: '9.0'

importers:
  .:
    dependencies:
      parent-pkg:
        specifier: 1.0.0
        version: 1.0.0

packages:
  parent-pkg@1.0.0:
    resolution: {integrity: sha512-fake}
  real-pkg@2.0.0:
    resolution: {integrity: sha512-fake}
  peer-pkg@3.0.0:
    resolution: {integrity: sha512-fake}

snapshots:
  parent-pkg@1.0.0:
    dependencies:
      alias-pkg: real-pkg@2.0.0(peer-pkg@3.0.0)
  real-pkg@2.0.0(peer-pkg@3.0.0):
    dependencies:
      peer-pkg: 3.0.0
  peer-pkg@3.0.0: {}
"#,
    )
    .unwrap();

    let graph = parse(&path).unwrap();
    let parent = graph.packages.get("parent-pkg@1.0.0").expect("parent");
    assert_eq!(
        parent.dependencies.get("alias-pkg").unwrap(),
        "2.0.0(peer-pkg@3.0.0)",
        "peer-context suffix preserved on the rewritten alias dep value"
    );
    let alias = graph
        .packages
        .get("alias-pkg@2.0.0(peer-pkg@3.0.0)")
        .expect("synthesized alias entry with peer suffix");
    assert_eq!(alias.name, "alias-pkg");
    assert_eq!(alias.alias_of.as_deref(), Some("real-pkg"));
}

#[test]
fn parse_synthesizes_npm_alias_for_transitive_deps_of_local_packages() {
    // The local-packages absorption loop runs before the main
    // snapshot loop and pulls a `file:` workspace package's
    // transitive deps directly out of `raw.snapshots`. Those
    // values must go through the same alias rewrite as the main
    // path, or a workspace package depending on
    // `"string-width-cjs": "npm:string-width@^4.2.0"` would still
    // produce the broken `string-width-cjs@string-width@4.2.3`
    // virtual store path on install.
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("pnpm-lock.yaml");
    std::fs::write(
        &path,
        r#"
lockfileVersion: '9.0'

importers:
  .:
    dependencies:
      local-pkg:
        specifier: file:./local-pkg
        version: file:./local-pkg

packages:
  local-pkg@file:./local-pkg:
    resolution: {directory: ./local-pkg, type: directory}
  string-width@4.2.3:
    resolution: {integrity: sha512-fake}

snapshots:
  local-pkg@file:./local-pkg:
    dependencies:
      string-width-cjs: string-width@4.2.3
  string-width@4.2.3: {}
"#,
    )
    .unwrap();

    let graph = parse(&path).unwrap();
    let local = graph
        .packages
        .values()
        .find(|p| p.name == "local-pkg")
        .expect("local-pkg entry");
    assert_eq!(
        local.dependencies.get("string-width-cjs").unwrap(),
        "4.2.3",
        "transitive alias on a local package gets rewritten too"
    );
    let alias = graph
        .packages
        .get("string-width-cjs@4.2.3")
        .expect("synthesized alias entry from local package's transitive");
    assert_eq!(alias.name, "string-width-cjs");
    assert_eq!(alias.alias_of.as_deref(), Some("string-width"));
}

#[test]
fn parse_restores_platform_and_peers_of_a_direct_url_tarball_dep() {
    // A direct local dep is synthesized in the importer loop and skipped by
    // the main package loop, so anything the writer put on its `packages:`
    // entry is restored there or lost. Losing `os`/`cpu` leaves a native
    // optional for another platform in the graph that `filter_graph` can no
    // longer drop, so a frozen install would fetch and link it.
    let url = "https://example.invalid/builds/abc/native-darwin-arm64";
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("pnpm-lock.yaml");
    std::fs::write(
        &path,
        format!(
            r#"
lockfileVersion: '9.0'

importers:
  .:
    optionalDependencies:
      native:
        specifier: {url}
        version: {url}

packages:
  native@{url}:
    resolution: {{integrity: sha512-fake, tarball: {url}}}
    version: 1.2.3
    cpu: [arm64]
    os: [darwin]
    peerDependencies:
      host-app: ^2.0.0
    peerDependenciesMeta:
      host-app:
        optional: true

snapshots:
  native@{url}: {{}}
"#
        ),
    )
    .unwrap();

    let graph = parse(&path).unwrap();
    let native = graph
        .packages
        .values()
        .find(|p| p.name == "native")
        .expect("native entry");
    assert_eq!(native.version, "1.2.3");
    assert_eq!(native.os.iter().collect::<Vec<_>>(), ["darwin"]);
    assert_eq!(native.cpu.iter().collect::<Vec<_>>(), ["arm64"]);
    assert_eq!(
        native.peer_dependencies.get("host-app").map(String::as_str),
        Some("^2.0.0")
    );
    assert!(native.peer_dependencies_meta["host-app"].optional);
}

#[test]
fn parse_keeps_scoped_url_tarball_dep_of_a_url_tarball_package() {
    // `next` from a preview-build URL depends on `@next/env` from a
    // sibling URL. The `@` of the scope inside the dep value is not an
    // npm-alias separator; reading it as one invented the alias
    // `@next/env@next/env` and failed the install with "npm-alias
    // references missing package".
    let base = "https://vercel-packages.vercel.app/next/commits/7b58e58";
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("pnpm-lock.yaml");
    std::fs::write(
        &path,
        format!(
            r#"
lockfileVersion: '9.0'

importers:
  .:
    dependencies:
      next:
        specifier: {base}/next
        version: {base}/next

packages:
  '@next/env@{base}/@next/env':
    resolution: {{integrity: sha512-env, tarball: {base}/@next/env}}
    version: 16.4.0-preview
  next@{base}/next:
    resolution: {{integrity: sha512-next, tarball: {base}/next}}
    version: 16.4.0-preview

snapshots:
  '@next/env@{base}/@next/env': {{}}
  next@{base}/next:
    dependencies:
      '@next/env': {base}/@next/env
"#
        ),
    )
    .unwrap();

    let graph = parse(&path).unwrap();
    let next = graph
        .packages
        .values()
        .find(|p| p.name == "next")
        .expect("next entry");
    let env_value = next.dependencies.get("@next/env").expect("@next/env edge");
    assert_eq!(env_value, &format!("{base}/@next/env"));
    // The linker maps a URL edge to the hashed package key this way.
    let env_key = crate::shared_local_dep_path("@next/env", env_value).unwrap();
    let env = graph.packages.get(&env_key).unwrap_or_else(|| {
        panic!(
            "edge {env_key} resolves to a package; keys: {:?}",
            graph.packages.keys().collect::<Vec<_>>()
        )
    });
    assert_eq!(env.name, "@next/env");
    assert_eq!(env.alias_of, None);
}

/// A hash beside a commit is kept where it is of an archive: for the first digits of a commit
/// from `bun.lock`, and for a directory. npm's is of what npm packed itself. It isn't
/// written, and not read from a lockfile that an earlier release wrote.
#[test]
fn a_git_resolution_keeps_only_the_hash_of_an_archive() {
    let sha = "abcdef0123456789abcdef0123456789abcdef01";
    let hash = "sha512-AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA==";
    for (commit, subpath, kept) in [
        (sha, None, false),
        (&sha[..7], None, true),
        (sha, Some("packages/sub"), true),
    ] {
        let case = format!("{commit} {subpath:?}");
        let local = LocalSource::Git(GitSource {
            url: "https://github.com/owner/repo.git".to_string(),
            committish: Some(commit.to_string()),
            resolved: commit.to_string(),
            integrity: None,
            subpath: subpath.map(str::to_string),
        });
        let dep_path = local.dep_path("gitdep");
        let package = LockedPackage {
            name: "gitdep".to_string(),
            version: "1.0.0".to_string(),
            integrity: Some(hash.to_string()),
            dep_path: dep_path.clone(),
            local_source: Some(local),
            ..Default::default()
        };
        let specifier = "github:owner/repo".to_string();
        let direct = DirectDep {
            name: "gitdep".to_string(),
            dep_path: dep_path.clone(),
            dep_type: DepType::Production,
            specifier: Some(specifier.clone()),
        };
        let graph = LockfileGraph {
            importers: [(".".to_string(), vec![direct])].into(),
            packages: [(dep_path.clone(), package)].into(),
            ..LockfileGraph::default()
        };
        let manifest = PackageJson {
            dependencies: [("gitdep".to_string(), specifier)].into(),
            ..PackageJson::default()
        };
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pnpm-lock.yaml");
        write(&path, &graph, &manifest).unwrap();
        let written = std::fs::read_to_string(&path).unwrap();
        assert!(written.contains("type: git"), "{case}:\n{written}");
        assert_eq!(written.contains(hash), kept, "{case}:\n{written}");

        if !kept {
            let earlier = written.replace("type: git", &format!("type: git, integrity: {hash}"));
            std::fs::write(&path, earlier).unwrap();
        }
        let read = parse(&path).unwrap();
        let package = &read.packages[&dep_path];
        let Some(LocalSource::Git(git)) = &package.local_source else {
            panic!("{case}: {:?}", package.local_source);
        };
        let expected = kept.then_some(hash);
        assert_eq!(package.integrity.as_deref(), expected, "{case}");
        assert_eq!(git.integrity.as_deref(), expected, "{case}");
    }
}

/// pnpm 10.34.10 on a private GitHub repository: `gitHosted` marks only a
/// host's archive, and `repo:` takes hosted-git-info's SSH spelling.
#[test]
fn a_cloned_hosted_repository_is_recorded_as_pnpm_records_it() {
    let sha = "fe067b148fe2a2f845895081e4bef082c7bc871f";
    for (url, repo) in [
        (
            "ssh://git@github.com/acme/demo.git",
            "git@github.com:acme/demo.git",
        ),
        (
            "https://gitlab.com/acme/demo.git",
            "https://gitlab.com/acme/demo.git",
        ),
        (
            "ssh://git@h.example/acme/demo.git",
            "ssh://git@h.example/acme/demo.git",
        ),
    ] {
        let source = LocalSource::Git(GitSource {
            url: url.to_string(),
            committish: Some("main".to_string()),
            resolved: sha.to_string(),
            integrity: None,
            subpath: None,
        });
        let dep_path = source.dep_path("demo");
        let graph = LockfileGraph {
            packages: BTreeMap::from([(
                dep_path.clone(),
                LockedPackage {
                    name: "demo".to_string(),
                    version: "1.0.0".to_string(),
                    dep_path: dep_path.clone(),
                    local_source: Some(source),
                    ..Default::default()
                },
            )]),
            importers: BTreeMap::from([(
                ".".to_string(),
                vec![DirectDep {
                    name: "demo".to_string(),
                    dep_path,
                    dep_type: DepType::Production,
                    specifier: Some(format!("git+{url}#main")),
                }],
            )]),
            ..Default::default()
        };
        let mut manifest = PackageJson::default();
        manifest
            .dependencies
            .insert("demo".to_string(), format!("git+{url}#main"));

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pnpm-lock.yaml");
        write(&path, &graph, &manifest).unwrap();
        let entry = format!(
            "  demo@git+{url}#{sha}:\n    resolution: {{commit: {sha}, repo: {repo}, type: git}}\n    version: 1.0.0\n"
        );
        let fresh = std::fs::read_to_string(&path).unwrap();
        assert!(fresh.contains(&entry), "{fresh}");

        write(&path, &parse(&path).unwrap(), &manifest).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), fresh);
    }
}

#[test]
fn parser_preserves_direct_git_resolution_integrity() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("pnpm-lock.yaml");
    std::fs::write(
        &path,
        r#"lockfileVersion: '9.0'

settings:
  autoInstallPeers: true
  excludeLinksFromLockfile: false

importers:
  .:
    dependencies:
      demo:
        specifier: github:acme/demo
        version: git+ssh://git@github.com/acme/demo.git#abcdef0123456789abcdef0123456789abcdef01

packages:
  other@git+ssh://git@github.com/acme/other.git#abcdef0123456789abcdef0123456789abcdef01:
    resolution: {commit: abcdef0, repo: git+ssh://git@github.com/acme/other.git, type: git, integrity: sha512-other, gitHosted: true}
    version: 1.0.0
  demo@git+ssh://git@github.com/acme/demo.git#abcdef0123456789abcdef0123456789abcdef01:
    resolution: {commit: abcdef0, repo: git+ssh://git@github.com/acme/demo.git, type: git, integrity: sha512-hosted, gitHosted: true}
    version: 1.0.0

snapshots:
  other@git+ssh://git@github.com/acme/other.git#abcdef0123456789abcdef0123456789abcdef01: {}
  demo@git+ssh://git@github.com/acme/demo.git#abcdef0123456789abcdef0123456789abcdef01: {}
"#,
    )
    .unwrap();

    let graph = parse(&path).unwrap();
    let pkg = graph
        .packages
        .values()
        .find(|pkg| pkg.name == "demo")
        .expect("demo package");
    assert_eq!(pkg.integrity.as_deref(), Some("sha512-hosted"));
    let Some(LocalSource::Git(git)) = &pkg.local_source else {
        panic!("expected git local source, got {:?}", pkg.local_source);
    };
    assert!(git.url.contains("/acme/demo.git"), "{git:?}");
    assert_eq!(git.resolved, "abcdef0123456789abcdef0123456789abcdef01");

    write(&path, &graph, &PackageJson::default()).unwrap();
    let yaml = std::fs::read_to_string(&path).unwrap();
    assert!(
        yaml.contains("repo: git+ssh://git@github.com/acme/demo.git"),
        "{yaml}"
    );
    assert!(
        !yaml.contains("repo: ssh://git@github.com/acme/demo.git"),
        "{yaml}"
    );
    // The hash was beside the first digits, and it's the whole commit that is written.
    assert!(!yaml.contains("integrity"), "{yaml}");
}

/// A fork has the commits of the repository it came from. Each member of a workspace keeps
/// the one it names, where that has only the first digits of the commit too.
#[test]
fn members_keep_their_own_repositories_at_one_commit() {
    let commit = "abcdef0123456789abcdef0123456789abcdef01";
    for pinned in [commit, &commit[..7]] {
        let mut lockfile = "lockfileVersion: '9.0'\n\nimporters:\n".to_string();
        let owners = ["acme", "octocat"];
        for owner in owners {
            let url = format!("git+https://git.example.com/{owner}/leaf.git");
            lockfile += &format!(
                "  packages/{owner}:\n    dependencies:\n      leaf:\n\
                 \x20       specifier: {url}\n        version: {url}#{pinned}\n"
            );
        }
        lockfile += "\npackages:\n";
        for owner in owners {
            let url = format!("https://git.example.com/{owner}/leaf.git");
            lockfile += &format!(
                "  leaf@git+{url}#{commit}:\n\
                 \x20   resolution: {{commit: {commit}, repo: {url}, type: git}}\n\
                 \x20   version: 1.0.0\n"
            );
        }
        lockfile += "\nsnapshots:\n";
        for owner in owners {
            let url = format!("https://git.example.com/{owner}/leaf.git");
            lockfile += &format!("  leaf@git+{url}#{commit}: {{}}\n");
        }
        let path = Path::new("pnpm-lock.yaml");
        let graph = super::read::parse_str(path, lockfile, ParseOptions::default()).unwrap();
        for owner in owners {
            let dep = &graph.importers[&format!("packages/{owner}")][0];
            let Some(LocalSource::Git(git)) = &graph.packages[&dep.dep_path].local_source else {
                panic!("{owner} has no git package");
            };
            let url = format!("https://git.example.com/{owner}/leaf.git");
            assert_eq!(git.url, url, "pinned at {pinned}");
        }
    }
}

#[test]
fn parser_rejects_remote_tarball_resolution_without_integrity() {
    for scheme in ["http", "https"] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pnpm-lock.yaml");
        std::fs::write(
            &path,
            format!(
                r#"
lockfileVersion: '9.0'
importers:
  .:
    dependencies:
      demo:
        specifier: 1.0.0
        version: 1.0.0
packages:
  demo@1.0.0:
    resolution: {{tarball: {scheme}://registry.npmjs.org/demo/-/demo-1.0.0.tgz}}
snapshots:
  demo@1.0.0: {{}}
"#,
            ),
        )
        .unwrap();

        let err = parse(&path).unwrap_err().to_string();
        assert!(
            err.contains("remote tarball resolution without integrity"),
            "{scheme}: {err}"
        );
    }
}

#[test]
fn parser_allows_remote_tarball_resolution_without_integrity_when_not_strict() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("pnpm-lock.yaml");
    std::fs::write(
        &path,
        r#"
lockfileVersion: '9.0'
importers:
  .:
    dependencies:
      demo:
        specifier: 1.0.0
        version: 1.0.0
packages:
  demo@1.0.0:
    resolution: {tarball: https://registry.npmjs.org/demo/-/demo-1.0.0.tgz}
snapshots:
  demo@1.0.0: {}
"#,
    )
    .unwrap();

    let graph = parse_with_options(
        &path,
        ParseOptions {
            strict_store_integrity: false,
            ..Default::default()
        },
    )
    .unwrap();
    let pkg = graph.packages.get("demo@1.0.0").expect("demo package");
    assert!(pkg.integrity.is_none());
    assert_eq!(
        pkg.tarball_url.as_deref(),
        Some("https://registry.npmjs.org/demo/-/demo-1.0.0.tgz")
    );
}

#[test]
fn remote_tarball_integrity_survives_lockfile_reuse_roundtrip() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("pnpm-lock.yaml");
    std::fs::write(
        &path,
        r#"
lockfileVersion: '9.0'
importers:
  .:
    dependencies:
      demo:
        specifier: https://registry.example.test/demo/-/demo-1.0.0.tgz
        version: https://registry.example.test/demo/-/demo-1.0.0.tgz
packages:
  demo@https://registry.example.test/demo/-/demo-1.0.0.tgz(react@18.2.0):
    resolution: {integrity: sha512-demo, tarball: https://registry.example.test/demo/-/demo-1.0.0.tgz}
    version: 1.0.0
snapshots:
  demo@https://registry.example.test/demo/-/demo-1.0.0.tgz(react@18.2.0): {}
"#,
    )
    .unwrap();

    let graph = parse(&path).unwrap();
    let pkg = graph
        .packages
        .values()
        .find(|pkg| pkg.name == "demo")
        .expect("demo package");
    assert_eq!(pkg.integrity.as_deref(), Some("sha512-demo"));
    let Some(LocalSource::RemoteTarball(source)) = &pkg.local_source else {
        panic!("expected remote tarball source, got {:?}", pkg.local_source);
    };
    assert_eq!(source.integrity, "sha512-demo");

    write(&path, &graph, &PackageJson::default()).unwrap();
    let yaml = std::fs::read_to_string(&path).unwrap();
    assert!(yaml.contains("integrity: sha512-demo"), "{yaml}");
    assert!(
        yaml.contains("tarball: https://registry.example.test/demo/-/demo-1.0.0.tgz"),
        "{yaml}"
    );
}

#[test]
fn parser_rejects_remote_tarball_with_hosted_git_url_in_query() {
    for tarball in [
        "https://evil.example.com/demo.tgz?ref=://codeload.github.com/acme/demo/tar.gz/abcdef",
        "https://gitlab.com/acme/demo/demo.tgz?redirect=/-/archive/main",
    ] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pnpm-lock.yaml");
        std::fs::write(
            &path,
            format!(
                r#"
lockfileVersion: '9.0'
importers:
  .:
    dependencies:
      demo:
        specifier: 1.0.0
        version: 1.0.0
packages:
  demo@1.0.0:
    resolution: {{tarball: {tarball}}}
snapshots:
  demo@1.0.0: {{}}
"#,
            ),
        )
        .unwrap();

        let err = parse(&path).unwrap_err().to_string();
        assert!(
            err.contains("remote tarball resolution without integrity"),
            "{tarball}: {err}"
        );
    }
}

#[test]
fn parser_allows_git_hosted_tarball_resolution_without_integrity() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("pnpm-lock.yaml");
    std::fs::write(
        &path,
        r#"
lockfileVersion: '9.0'
importers:
  .:
    dependencies:
      demo:
        specifier: 1.0.0
        version: 1.0.0
packages:
  demo@1.0.0:
    resolution: {tarball: https://codeload.github.com/acme/demo/tar.gz/abcdef, gitHosted: true}
snapshots:
  demo@1.0.0: {}
"#,
    )
    .unwrap();

    parse(&path).unwrap();
}

#[test]
fn parser_expands_transitive_git_resolution_commit_from_dep_path() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("pnpm-lock.yaml");
    let full_commit = "abcdef0123456789abcdef0123456789abcdef01";
    std::fs::write(
        &path,
        format!(
            r#"lockfileVersion: '9.0'

settings:
  autoInstallPeers: true
  excludeLinksFromLockfile: false

importers:
  .:
    dependencies:
      root:
        specifier: 1.0.0
        version: 1.0.0

packages:
  root@1.0.0:
    resolution: {{integrity: sha512-root}}
  transitive@git+ssh://git@github.com/acme/transitive.git#{full_commit}:
    resolution: {{commit: abcdef0, repo: git+ssh://git@github.com/acme/transitive.git, type: git, integrity: sha512-git, gitHosted: true}}
    version: 1.0.0

snapshots:
  root@1.0.0: {{}}
  transitive@git+ssh://git@github.com/acme/transitive.git#{full_commit}: {{}}
"#
        ),
    )
    .unwrap();

    let graph = parse(&path).unwrap();
    let pkg = graph
        .packages
        .values()
        .find(|pkg| pkg.name == "transitive")
        .expect("transitive package");
    let Some(LocalSource::Git(git)) = &pkg.local_source else {
        panic!("expected git local source, got {:?}", pkg.local_source);
    };
    assert_eq!(git.resolved, full_commit);
}

/// pnpm stores a private hosted repo it reached over SSH in SCP form
/// (`repo: git@github.com:…`) but names it `git+ssh://…` in the package key
/// and in its parent's edge. The edge must reach the package, or a frozen
/// install reports the edge as missing from the lockfile.
#[test]
fn transitive_git_edge_reaches_package_stored_in_scp_form() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("pnpm-lock.yaml");
    let commit = "fb8aada17987425b093aaf03d39d6412f9f0fab4";
    let id = format!("git+ssh://git@github.com/acme/private.git#{commit}");
    std::fs::write(
        &path,
        format!(
            r#"lockfileVersion: '9.0'

settings:
  autoInstallPeers: true
  excludeLinksFromLockfile: false

importers:
  .:
    dependencies:
      parent:
        specifier: 1.0.0
        version: 1.0.0

packages:
  parent@1.0.0:
    resolution: {{integrity: sha512-parent}}
  private@{id}:
    resolution: {{commit: {commit}, repo: git@github.com:acme/private.git, type: git}}
    version: 1.2.3

snapshots:
  parent@1.0.0:
    dependencies:
      private: {id}
  private@{id}: {{}}
"#
        ),
    )
    .unwrap();

    let graph = parse(&path).unwrap();
    let edge = &graph.packages["parent@1.0.0"].dependencies["private"];
    let key = crate::resolve_dep_edge("private", edge, |k| graph.packages.contains_key(k))
        .unwrap_or_else(|| {
            panic!(
                "edge {edge} reaches no package in {:?}",
                graph.packages.keys()
            )
        });
    let pkg = &graph.packages[&key];
    assert_eq!(pkg.name, "private");
    let Some(LocalSource::Git(git)) = &pkg.local_source else {
        panic!("expected git local source, got {:?}", pkg.local_source);
    };
    assert_eq!(git.resolved, commit);
}

#[test]
fn writer_preserves_non_derivable_registry_tarball_url_by_default() {
    let dir = tempfile::tempdir().unwrap();
    let lockfile_path = dir.path().join("pnpm-lock.yaml");
    let graph = LockfileGraph {
        packages: BTreeMap::from([(
            "@scope/pkg@1.0.0".to_string(),
            LockedPackage {
                name: "@scope/pkg".to_string(),
                version: "1.0.0".to_string(),
                integrity: Some("sha512-private".to_string()),
                dep_path: "@scope/pkg@1.0.0".to_string(),
                tarball_url: Some(
                    "https://npm.pkg.github.com/download/@scope/pkg/1.0.0/deadbeef".to_string(),
                ),
                ..Default::default()
            },
        )]),
        importers: BTreeMap::from([(
            ".".to_string(),
            vec![DirectDep {
                name: "@scope/pkg".to_string(),
                dep_path: "@scope/pkg@1.0.0".to_string(),
                dep_type: DepType::Production,
                specifier: Some("1.0.0".to_string()),
            }],
        )]),
        ..Default::default()
    };
    let mut manifest = PackageJson::default();
    manifest
        .dependencies
        .insert("@scope/pkg".to_string(), "1.0.0".to_string());

    write(&lockfile_path, &graph, &manifest).unwrap();
    let yaml = std::fs::read_to_string(&lockfile_path).unwrap();
    assert!(
        yaml.contains("tarball: https://npm.pkg.github.com/download/@scope/pkg/1.0.0/deadbeef"),
        "{yaml}"
    );
    assert!(yaml.contains("gitHosted: true"), "{yaml}");
    assert!(!yaml.contains("lockfileIncludeTarballUrl: true"), "{yaml}");
}

#[test]
fn parser_round_trips_registry_git_hosted_tarball_flag() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("pnpm-lock.yaml");
    std::fs::write(
        &path,
        r#"lockfileVersion: '9.0'

settings:
  autoInstallPeers: true
  excludeLinksFromLockfile: false

importers:
  .:
    dependencies:
      demo:
        specifier: 1.0.0
        version: 1.0.0

packages:
  demo@1.0.0:
    resolution: {integrity: sha512-demo, tarball: https://npm.pkg.github.com/download/demo/1.0.0/deadbeef, gitHosted: true}

snapshots:
  demo@1.0.0: {}
"#,
    )
    .unwrap();

    let graph = parse(&path).unwrap();
    let pkg = graph.packages.get("demo@1.0.0").expect("demo package");
    assert!(pkg.registry_git_hosted);
    assert!(pkg.local_source.is_none());
    assert_eq!(
        pkg.tarball_url.as_deref(),
        Some("https://npm.pkg.github.com/download/demo/1.0.0/deadbeef")
    );

    write(&path, &graph, &PackageJson::default()).unwrap();
    let yaml = std::fs::read_to_string(&path).unwrap();
    assert!(yaml.contains("gitHosted: true"), "{yaml}");
    assert!(
        yaml.contains("tarball: https://npm.pkg.github.com/download/demo/1.0.0/deadbeef"),
        "{yaml}"
    );
}

#[test]
fn writer_preserves_non_derivable_registry_tarball_url_without_integrity() {
    let dir = tempfile::tempdir().unwrap();
    let lockfile_path = dir.path().join("pnpm-lock.yaml");
    let graph = LockfileGraph {
        packages: BTreeMap::from([(
            "@scope/pkg@1.0.0".to_string(),
            LockedPackage {
                name: "@scope/pkg".to_string(),
                version: "1.0.0".to_string(),
                dep_path: "@scope/pkg@1.0.0".to_string(),
                tarball_url: Some(
                    "https://npm.pkg.github.com/download/@scope/pkg/1.0.0/deadbeef".to_string(),
                ),
                ..Default::default()
            },
        )]),
        importers: BTreeMap::from([(
            ".".to_string(),
            vec![DirectDep {
                name: "@scope/pkg".to_string(),
                dep_path: "@scope/pkg@1.0.0".to_string(),
                dep_type: DepType::Production,
                specifier: Some("1.0.0".to_string()),
            }],
        )]),
        ..Default::default()
    };
    let mut manifest = PackageJson::default();
    manifest
        .dependencies
        .insert("@scope/pkg".to_string(), "1.0.0".to_string());

    write(&lockfile_path, &graph, &manifest).unwrap();
    let yaml = std::fs::read_to_string(&lockfile_path).unwrap();
    assert!(
        yaml.contains("tarball: https://npm.pkg.github.com/download/@scope/pkg/1.0.0/deadbeef"),
        "{yaml}"
    );
    assert!(!yaml.contains("integrity:"), "{yaml}");
}

#[test]
fn writer_omits_derivable_registry_tarball_url_with_query() {
    let dir = tempfile::tempdir().unwrap();
    let lockfile_path = dir.path().join("pnpm-lock.yaml");
    let graph = LockfileGraph {
        packages: BTreeMap::from([(
            "@scope/pkg@1.0.0".to_string(),
            LockedPackage {
                name: "@scope/pkg".to_string(),
                version: "1.0.0".to_string(),
                integrity: Some("sha512-private".to_string()),
                dep_path: "@scope/pkg@1.0.0".to_string(),
                tarball_url: Some(
                    "https://registry.npmjs.org/@scope/pkg/-/pkg-1.0.0.tgz?signature=abc#sha"
                        .to_string(),
                ),
                ..Default::default()
            },
        )]),
        importers: BTreeMap::from([(
            ".".to_string(),
            vec![DirectDep {
                name: "@scope/pkg".to_string(),
                dep_path: "@scope/pkg@1.0.0".to_string(),
                dep_type: DepType::Production,
                specifier: Some("1.0.0".to_string()),
            }],
        )]),
        ..Default::default()
    };
    let mut manifest = PackageJson::default();
    manifest
        .dependencies
        .insert("@scope/pkg".to_string(), "1.0.0".to_string());

    write(&lockfile_path, &graph, &manifest).unwrap();
    let yaml = std::fs::read_to_string(&lockfile_path).unwrap();
    assert!(!yaml.contains("tarball:"), "{yaml}");
    assert!(yaml.contains("integrity: sha512-private"), "{yaml}");
}

#[test]
fn parser_round_trips_git_hosted_remote_tarball_flag() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("pnpm-lock.yaml");
    std::fs::write(
        &path,
        r#"lockfileVersion: '9.0'

settings:
  autoInstallPeers: true
  excludeLinksFromLockfile: false

importers:
  .:
    dependencies:
      forge-dep:
        specifier: https://forge.example.test/acme/dep/archive/abcdef.tgz
        version: https://forge.example.test/acme/dep/archive/abcdef.tgz

packages:
  forge-dep@https://forge.example.test/acme/dep/archive/abcdef.tgz:
    resolution: {integrity: sha512-forge, tarball: https://forge.example.test/acme/dep/archive/abcdef.tgz, gitHosted: true}
    version: 1.0.0

snapshots:
  forge-dep@https://forge.example.test/acme/dep/archive/abcdef.tgz: {}
"#,
    )
    .unwrap();

    let graph = parse(&path).unwrap();
    let pkg = graph
        .packages
        .values()
        .find(|pkg| pkg.name == "forge-dep")
        .expect("forge-dep package");
    let Some(LocalSource::RemoteTarball(source)) = &pkg.local_source else {
        panic!("expected remote tarball source, got {:?}", pkg.local_source);
    };
    assert!(source.git_hosted);

    write(&path, &graph, &PackageJson::default()).unwrap();
    let yaml = std::fs::read_to_string(&path).unwrap();
    assert!(yaml.contains("gitHosted: true"), "{yaml}");
}

// ── runtime pins (pnpm 10.14+ devEngines.runtime recording) ─────────

/// A pnpm-11-authored lockfile with a `node@runtime:` pin. The
/// importer's synthetic `node` dep must land in `graph.runtimes` (not
/// `importers`/`packages`) so the install pipeline never tries to
/// fetch `node` from the npm registry — this is both the pin feature
/// and a compat fix for reading pnpm 10.14+ lockfiles.
#[test]
fn runtime_pin_parses_from_pnpm_lockfile() {
    let dir = tempfile::tempdir().unwrap();
    let lockfile_path = dir.path().join("pnpm-lock.yaml");
    let src = r#"lockfileVersion: '9.0'

settings:
  autoInstallPeers: true
  excludeLinksFromLockfile: false

importers:

  .:
    devDependencies:
      node:
        specifier: runtime:^24.4.0
        version: runtime:24.4.1

packages:

  node@runtime:24.4.1:
    hasBin: true
    version: 24.4.1
    resolution:
      type: variations
      variants:
        - resolution:
            archive: tarball
            bin: bin/node
            integrity: sha256-aGVsbG8gd29ybGQgdGhpcyBpcyBub3QgcmVhbA==
            type: binary
            url: https://nodejs.org/download/release/v24.4.1/node-v24.4.1-darwin-arm64.tar.gz
          targets:
            - cpu: arm64
              os: darwin
        - resolution:
            archive: zip
            bin:
              node: node.exe
            integrity: sha256-d2luZG93cyBidWlsZCBjaGVja3N1bSBmYWtl
            prefix: node-v24.4.1-win-x64
            type: binary
            url: https://nodejs.org/download/release/v24.4.1/node-v24.4.1-win-x64.zip
          targets:
            - cpu: x64
              os: win32
        - resolution:
            archive: tarball
            bin: bin/node
            integrity: sha256-bXVzbCBidWlsZCBjaGVja3N1bSBmYWtlIQ==
            type: binary
            url: https://unofficial-builds.nodejs.org/download/release/v24.4.1/node-v24.4.1-linux-x64-musl.tar.gz
          targets:
            - cpu: x64
              libc: musl
              os: linux

snapshots:

  node@runtime:24.4.1: {}
"#;
    std::fs::write(&lockfile_path, src).unwrap();
    let graph = parse(&lockfile_path).unwrap();

    // The synthetic dep must not leak into the package graph.
    assert!(graph.importers.get(".").unwrap().is_empty());
    assert!(graph.packages.is_empty());

    let pin = graph.runtimes["."].get("node").expect("node pin parsed");
    assert_eq!(pin.specifier, "^24.4.0");
    assert_eq!(pin.version, "24.4.1");
    assert!(pin.dev);
    assert!(pin.has_bin);
    assert_eq!(pin.variants.len(), 3);

    let mac = pin.variant_for("darwin", "arm64", None).unwrap();
    assert_eq!(mac.archive, "tarball");
    assert!(mac.bin_is_bare_string);
    assert_eq!(mac.bin.get("node").map(String::as_str), Some("bin/node"));
    assert_eq!(
        mac.url,
        "https://nodejs.org/download/release/v24.4.1/node-v24.4.1-darwin-arm64.tar.gz"
    );

    let win = pin.variant_for("win32", "x64", None).unwrap();
    assert_eq!(win.archive, "zip");
    assert!(!win.bin_is_bare_string);
    assert_eq!(win.bin.get("node").map(String::as_str), Some("node.exe"));
    assert_eq!(win.prefix.as_deref(), Some("node-v24.4.1-win-x64"));

    let musl = pin.variant_for("linux", "x64", Some("musl")).unwrap();
    assert!(musl.url.contains("unofficial-builds"));
    assert!(pin.variant_for("linux", "x64", None).is_none());
}

/// Write → parse round-trip of a runtime pin must preserve the full
/// pnpm shape: importer synthetic dep, `variations` packages entry,
/// and the empty snapshot.
#[test]
fn runtime_pin_round_trips_through_write() {
    use crate::{RuntimePin, RuntimeTarget, RuntimeVariant};

    let dir = tempfile::tempdir().unwrap();
    let mut graph = LockfileGraph::default();
    graph.importers.insert(".".to_string(), Vec::new());
    graph.runtimes.entry(".".to_string()).or_default().insert(
        "node".to_string(),
        RuntimePin {
            specifier: "^24.4.0".to_string(),
            version: "24.4.1".to_string(),
            dev: true,
            has_bin: true,
            variants: vec![
                RuntimeVariant {
                    targets: vec![RuntimeTarget {
                        os: "darwin".to_string(),
                        cpu: "arm64".to_string(),
                        libc: None,
                    }],
                    archive: "tarball".to_string(),
                    url: "https://nodejs.org/download/release/v24.4.1/node-v24.4.1-darwin-arm64.tar.gz".to_string(),
                    integrity: "sha256-aGVsbG8gd29ybGQgdGhpcyBpcyBub3QgcmVhbA==".to_string(),
                    bin: [("node".to_string(), "bin/node".to_string())].into_iter().collect(),
                    bin_is_bare_string: true,
                    prefix: None,
                },
                RuntimeVariant {
                    targets: vec![RuntimeTarget {
                        os: "win32".to_string(),
                        cpu: "x64".to_string(),
                        libc: None,
                    }],
                    archive: "zip".to_string(),
                    url: "https://nodejs.org/download/release/v24.4.1/node-v24.4.1-win-x64.zip".to_string(),
                    integrity: "sha256-d2luZG93cyBidWlsZCBjaGVja3N1bSBmYWtl".to_string(),
                    bin: [("node".to_string(), "node.exe".to_string())].into_iter().collect(),
                    bin_is_bare_string: false,
                    prefix: Some("node-v24.4.1-win-x64".to_string()),
                },
            ],
        },
    );

    let manifest = PackageJson::default();
    let out_path = dir.path().join("aube-lock.yaml");
    write(&out_path, &graph, &manifest).unwrap();
    let written = std::fs::read_to_string(&out_path).unwrap();

    assert!(
        written.contains("specifier: runtime:^24.4.0"),
        "importer specifier missing: {written}"
    );
    assert!(
        written.contains("version: runtime:24.4.1"),
        "importer version missing: {written}"
    );
    assert!(
        written.contains("node@runtime:24.4.1:"),
        "packages/snapshots key missing: {written}"
    );
    assert!(
        written.contains("type: variations"),
        "variations resolution missing (or flow-collapsed): {written}"
    );
    // The variations resolution must stay in block form — the
    // flow-collapse pass must not mangle it.
    assert!(
        !written.contains("resolution: {type: variations"),
        "variations resolution was flow-collapsed: {written}"
    );
    assert!(
        written.contains("bin: bin/node"),
        "bare-string bin form not preserved: {written}"
    );

    let reparsed = parse(&out_path).unwrap();
    assert_eq!(
        reparsed.runtimes, graph.runtimes,
        "runtime pin did not round-trip"
    );
    assert!(reparsed.packages.is_empty());
}

/// Branch-lockfile merges of the same pinned version must union the
/// per-platform variants (a pin written on darwin + one written on
/// linux merge into one pin carrying both artifacts) and surface
/// specifier disagreements instead of silently keeping one side.
#[test]
fn runtime_pin_merge_unions_variants() {
    use crate::{RuntimePin, RuntimeTarget, RuntimeVariant};

    fn variant(os: &str) -> RuntimeVariant {
        RuntimeVariant {
            targets: vec![RuntimeTarget {
                os: os.to_string(),
                cpu: "x64".to_string(),
                libc: None,
            }],
            archive: "tarball".to_string(),
            url: format!("https://nodejs.org/download/release/v1.0.0/node-v1.0.0-{os}-x64.tar.gz"),
            integrity: "sha256-AAAA".to_string(),
            bin: [("node".to_string(), "bin/node".to_string())]
                .into_iter()
                .collect(),
            bin_is_bare_string: true,
            prefix: None,
        }
    }
    fn graph_with_pin(os: &str) -> LockfileGraph {
        let mut g = LockfileGraph::default();
        g.importers.insert(".".to_string(), Vec::new());
        g.runtimes.entry(".".to_string()).or_default().insert(
            "node".to_string(),
            RuntimePin {
                specifier: "^1.0.0".to_string(),
                version: "1.0.0".to_string(),
                dev: true,
                has_bin: true,
                variants: vec![variant(os)],
            },
        );
        g
    }

    let dir = tempfile::tempdir().unwrap();
    let manifest = PackageJson::default();
    write(
        &dir.path().join("aube-lock.yaml"),
        &graph_with_pin("darwin"),
        &manifest,
    )
    .unwrap();
    write(
        &dir.path().join("aube-lock.feature.yaml"),
        &graph_with_pin("linux"),
        &manifest,
    )
    .unwrap();

    let report = crate::merge_branch_lockfiles(dir.path(), &manifest).unwrap();
    assert_eq!(report.merged_files.len(), 1);

    let merged = parse(&dir.path().join("aube-lock.yaml")).unwrap();
    let pin = &merged.runtimes["."]["node"];
    let mut oses: Vec<&str> = pin
        .variants
        .iter()
        .flat_map(|v| v.targets.iter().map(|t| t.os.as_str()))
        .collect();
    oses.sort();
    assert_eq!(
        oses,
        vec!["darwin", "linux"],
        "variants must union across branches"
    );
}

/// devEngines drift: a recorded pin whose range no longer matches the
/// manifest (or whose devEngines entry was removed) must read stale;
/// a matching pin stays fresh; and a manifest with devEngines but no
/// recorded pin is NOT drift (foreign formats can't record pins).
#[test]
fn runtime_pin_drift_detection() {
    use crate::{DriftStatus, RuntimePin};

    let mut graph = LockfileGraph::default();
    graph.importers.insert(".".to_string(), Vec::new());
    graph.runtimes.entry(".".to_string()).or_default().insert(
        "node".to_string(),
        RuntimePin {
            specifier: "^24.4.0".to_string(),
            version: "24.4.1".to_string(),
            dev: true,
            has_bin: true,
            variants: Vec::new(),
        },
    );

    let manifest_with = |range: &str| -> PackageJson {
        let json = format!(
            r#"{{"name": "t", "devEngines": {{"runtime": {{"name": "node", "version": "{range}", "onFail": "download"}}}}}}"#
        );
        serde_json::from_str(&json).unwrap()
    };

    let empty = OverrideMap::new();
    let empty_catalogs: BTreeMap<String, BTreeMap<String, String>> = BTreeMap::new();
    let fresh = graph.check_drift(&manifest_with("^24.4.0"), &empty, &[], &empty_catalogs);
    assert_eq!(fresh, DriftStatus::Fresh, "matching pin must be fresh");

    let changed = graph.check_drift(&manifest_with("^26.0.0"), &empty, &[], &empty_catalogs);
    assert!(
        matches!(&changed, DriftStatus::Stale { reason } if reason.contains("node")),
        "changed range must be stale: {changed:?}"
    );

    let removed = graph.check_drift(&PackageJson::default(), &empty, &[], &empty_catalogs);
    assert!(
        matches!(removed, DriftStatus::Stale { .. }),
        "removed devEngines must be stale"
    );

    // pnpm records what it downloads, so an entry that names node and has
    // nothing downloaded doesn't hold the pin.
    for entry in [
        r#"{"name": "node", "version": "^24.4.0", "onFail": "warn"}"#,
        r#"{"name": "node", "version": "^24.4.0"}"#,
        r#"{"name": "node", "onFail": "download"}"#,
        r#"[{"name": "node", "version": "22"}, {"name": "node", "version": "^24.4.0", "onFail": "download"}]"#,
    ] {
        let json = format!(r#"{{"name": "t", "devEngines": {{"runtime": {entry}}}}}"#);
        let manifest: PackageJson = serde_json::from_str(&json).unwrap();
        let status = graph.check_drift(&manifest, &empty, &[], &empty_catalogs);
        assert!(matches!(status, DriftStatus::Stale { .. }), "{entry}");
    }

    // No pin recorded + devEngines present → not drift (the install
    // driver records the pin on formats that support it).
    let no_pin = LockfileGraph {
        importers: graph.importers.clone(),
        ..LockfileGraph::default()
    };
    assert_eq!(
        no_pin.check_drift(&manifest_with("^24.4.0"), &empty, &[], &empty_catalogs),
        DriftStatus::Fresh
    );
}

/// Converting an npm workspace to pnpm must NOT fabricate workspace-member
/// `link:` deps on the empty root importer. npm symlinks every member into
/// the root `node_modules/` and the npm reader surfaces those as root deps
/// (so the linker recreates the symlinks), but pnpm writes `.: {}` for an
/// empty root — members are importers, not deps of the root. Emitting the
/// phantom links made the converted lockfile's root specifiers diverge from
/// the root package.json, so pnpm frozen-rejects with
/// ERR_PNPM_OUTDATED_LOCKFILE. Regression guard for the npm→pnpm leg of
/// `tests/conversion/run.sh` (empty-root-importer).
#[test]
fn npm_to_pnpm_conversion_omits_phantom_member_links_on_empty_root() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();

    // Member package.json files on disk — the pnpm writer reads them to
    // map `name@version` back to the member directory.
    std::fs::create_dir_all(root.join("packages/pkg-a")).unwrap();
    std::fs::create_dir_all(root.join("packages/pkg-b")).unwrap();
    std::fs::write(
        root.join("packages/pkg-a/package.json"),
        r#"{ "name": "@empty/pkg-a", "version": "1.0.0", "dependencies": { "ms": "^2.1.3" } }"#,
    )
    .unwrap();
    std::fs::write(
        root.join("packages/pkg-b/package.json"),
        r#"{ "name": "@empty/pkg-b", "version": "1.0.0", "dependencies": { "kleur": "^4.1.5" } }"#,
    )
    .unwrap();

    // The exact package-lock.json real npm writes for this workspace:
    // the members appear as `node_modules/<name>: { link: true }` root
    // symlinks plus their `packages/<dir>` importer entries.
    let npm_lock = r#"{
  "name": "wsroot",
  "version": "1.0.0",
  "lockfileVersion": 3,
  "packages": {
    "": { "name": "wsroot", "version": "1.0.0", "workspaces": ["packages/*"] },
    "node_modules/@empty/pkg-a": { "resolved": "packages/pkg-a", "link": true },
    "node_modules/@empty/pkg-b": { "resolved": "packages/pkg-b", "link": true },
    "node_modules/kleur": {
      "version": "4.1.5",
      "resolved": "https://registry.npmjs.org/kleur/-/kleur-4.1.5.tgz",
      "integrity": "sha512-o+NO+8WrRiQEE4/7nwRJhN1HWpVmJm511pBHUxPLtp0BUISzlBplORYSmTclCnJvQq2tKu/sgl3xVpkc7ZWuQQ=="
    },
    "node_modules/ms": {
      "version": "2.1.3",
      "resolved": "https://registry.npmjs.org/ms/-/ms-2.1.3.tgz",
      "integrity": "sha512-6FlzubTLZG3J2a/NVCAleEhjzq5oxgHyaCU9yYXvcLsvoVaHJq/s5xXI6/XXP6tz7R9xAOtHnSO/tXtF3WRTlA=="
    },
    "packages/pkg-a": { "name": "@empty/pkg-a", "version": "1.0.0", "dependencies": { "ms": "^2.1.3" } },
    "packages/pkg-b": { "name": "@empty/pkg-b", "version": "1.0.0", "dependencies": { "kleur": "^4.1.5" } }
  }
}"#;
    let npm_path = root.join("package-lock.json");
    std::fs::write(&npm_path, npm_lock).unwrap();

    let graph = crate::npm::parse(&npm_path, &aube_manifest::PackageJson::default()).unwrap();

    // Root manifest declares NO deps (empty root importer).
    let manifest = PackageJson {
        name: Some("wsroot".to_string()),
        version: Some("1.0.0".to_string()),
        workspaces: Some(aube_manifest::Workspaces::Array(vec![
            "packages/*".to_string(),
        ])),
        ..PackageJson::default()
    };

    let out_path = root.join("pnpm-lock.yaml");
    write(&out_path, &graph, &manifest).unwrap();
    let written = std::fs::read_to_string(&out_path).unwrap();

    // The root importer must be empty — no phantom member `link:` deps.
    assert!(
        !written.contains("link:packages/pkg-a") && !written.contains("link:packages/pkg-b"),
        "root importer must not carry phantom workspace-member link: deps:\n{written}"
    );
    assert!(
        written.contains("  .: {}"),
        "empty root importer must render as `.: {{}}`:\n{written}"
    );
    // The members are still their own importers with their child deps.
    assert!(
        written.contains("packages/pkg-a:") && written.contains("packages/pkg-b:"),
        "member importers must still be emitted:\n{written}"
    );
}

/// The root's peer on a workspace is a dependency like any other to pnpm, which
/// refuses a lockfile without it. With `autoInstallPeers` off it records none.
#[test]
fn a_root_records_the_workspace_it_has_as_a_peer() {
    let dir = tempfile::tempdir().unwrap();
    let root = r#"{ "name": "root", "peerDependencies": { "a": "^1.0.0" } }"#;
    let member = r#"{ "name": "a", "version": "1.0.0" }"#;
    std::fs::create_dir_all(dir.path().join("packages/a")).unwrap();
    std::fs::write(dir.path().join("packages/a/package.json"), member).unwrap();
    let npm_lock = format!(
        r#"{{ "lockfileVersion": 3, "packages": {{
            "": {root},
            "node_modules/a": {{ "resolved": "packages/a", "link": true }},
            "packages/a": {member}
        }} }}"#
    );
    let npm_path = dir.path().join("package-lock.json");
    std::fs::write(&npm_path, npm_lock).unwrap();
    let manifest = aube_manifest::parse_json(Path::new("package.json"), root.into()).unwrap();
    let mut graph = crate::npm::parse(&npm_path, &manifest).unwrap();
    for (auto_install_peers, expected) in
        [(true, Some(("^1.0.0", "link:packages/a"))), (false, None)]
    {
        graph.settings.auto_install_peers = auto_install_peers;
        let out = dir.path().join("pnpm-lock.yaml");
        write(&out, &graph, &manifest).unwrap();
        let written: yaml_serde::Value =
            yaml_serde::from_str(&std::fs::read_to_string(&out).unwrap()).unwrap();
        let a = &written["importers"]["."]["dependencies"]["a"];
        let found = a["specifier"].as_str().zip(a["version"].as_str());
        assert_eq!(found, expected, "{written:?}");
    }
}

/// pnpm resolves an npm-aliased dep to the REAL package's node
/// (`odd-alias: npm:is-odd@3.0.1` → the `is-odd@3.0.1` snapshot), so a
/// patch declared on the registry name applies to the aliased install.
/// Aube keeps the alias as its own `LockedPackage` — the linker needs it
/// to place `node_modules/odd-alias` — so parity has to be carried by the
/// patch-group resolution rule that the linker, the graph hash, the drift
/// check, and this writer all key off. Without it the alias node is
/// materialized unpatched AND the native-pnpm write emits a second,
/// undecorated `is-odd@3.0.1` snapshot alongside the patched one.
///
/// Also pins the reader half: pnpm's `(patch_hash=…)` is a write-time
/// spelling, so it must not survive into aube's dep_path model or the
/// alias key on reparse becomes `odd-alias@3.0.1(patch_hash=…)`, which no
/// `<alias>@<version>` lookup reproduces.
#[test]
fn pnpm_patch_on_registry_name_applies_to_npm_alias_and_round_trips() {
    const HASH: &str = "deadbeefdeadbeefdeadbeefdeadbeefdeadbeefdeadbeefdeadbeefdeadbeef";
    let yaml = format!(
        r#"lockfileVersion: '9.0'

settings:
  autoInstallPeers: true
  excludeLinksFromLockfile: false

patchedDependencies:
  is-odd@3.0.1:
    path: patches/is-odd@3.0.1.patch
    hash: {HASH}

importers:

  .:
    dependencies:
      odd-alias:
        specifier: npm:is-odd@3.0.1
        version: is-odd@3.0.1(patch_hash={HASH})

packages:

  is-odd@3.0.1:
    resolution: {{integrity: sha512-odd}}

snapshots:

  is-odd@3.0.1(patch_hash={HASH}): {{}}
"#
    );
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("pnpm-lock.yaml");
    std::fs::write(&path, &yaml).unwrap();

    let graph = parse(&path).unwrap();

    assert_eq!(
        graph.packages.keys().collect::<Vec<_>>(),
        vec!["odd-alias@3.0.1"],
        "the write-time patch marker must not leak into aube dep_paths, and the \
         alias-only target must not linger as a parse-only artifact"
    );
    let alias = graph
        .packages
        .get("odd-alias@3.0.1")
        .expect("alias package");
    assert_eq!(alias.alias_of.as_deref(), Some("is-odd"));
    assert_eq!(graph.importers["."][0].dep_path, "odd-alias@3.0.1");

    // The rule every consumer keys off: the alias node resolves the patch
    // declared on the REGISTRY name, under its own `spec_key()`. This is
    // independent of the canonical entry — `patch_groups.rs` matches on
    // `registry_name()` per package, so dropping the
    // unreferenced `is-odd@3.0.1` cannot silently unpatch the install.
    let applied = crate::patch_groups::resolve_patched_by_version(
        &graph.patched_dependency_hashes,
        &graph.packages,
        crate::patch_groups::PatchNames::Registry,
    )
    .unwrap();
    assert_eq!(
        applied.get("odd-alias@3.0.1").map(String::as_str),
        Some(HASH)
    );

    let out_dir = tempfile::tempdir().unwrap();
    let out = out_dir.path().join("pnpm-lock.yaml");
    let manifest = PackageJson {
        name: Some("alias-patch".to_string()),
        version: Some("1.0.0".to_string()),
        dependencies: [("odd-alias".to_string(), "npm:is-odd@3.0.1".to_string())]
            .into_iter()
            .collect(),
        ..Default::default()
    };
    write(&out, &graph, &manifest).unwrap();
    let written = std::fs::read_to_string(&out).unwrap();

    let snapshots = &written[written.find("\nsnapshots:").expect("snapshots")..];
    assert!(
        snapshots.contains(&format!("is-odd@3.0.1(patch_hash={HASH}):")),
        "the aliased node must serialize as patched:\n{written}"
    );
    assert!(
        !snapshots.contains("\n  is-odd@3.0.1:"),
        "an unpatched duplicate snapshot means the alias resolved no patch:\n{written}"
    );

    let reparsed = parse(&out).unwrap();
    assert_eq!(
        reparsed
            .packages
            .get("odd-alias@3.0.1")
            .unwrap_or_else(|| panic!("alias package lost after reparse:\n{written}"))
            .alias_of
            .as_deref(),
        Some("is-odd")
    );
}

// pnpm's resolver drops a `peerDependenciesMeta` entry that is not
// `optional: true` (`peerDependenciesWithoutOwn`), so its lockfile type is
// `{ optional: true }` and pnpm 12's reader models `optional` as a required
// field. Emitting the non-optional entry as an empty mapping — the real case
// is vitest declaring `vite: { optional: false }` — makes pnpm 12 reject the
// whole file with ERR_PNPM_BROKEN_LOCKFILE.
#[test]
fn write_omits_non_optional_peer_dependencies_meta_entries() {
    let yaml = r#"lockfileVersion: '9.0'

importers:

  .:
    dependencies:
      peer-host:
        specifier: 1.0.0
        version: 1.0.0

packages:

  peer-host@1.0.0:
    resolution: {integrity: sha512-peer}
    peerDependencies:
      jsdom: '*'
      vite: ^7.0.0
    peerDependenciesMeta:
      jsdom:
        optional: true
      vite: {}

snapshots:

  peer-host@1.0.0: {}
"#;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("pnpm-lock.yaml");
    std::fs::write(&path, yaml).unwrap();
    let graph = parse(&path).unwrap();

    // The reader stays lenient so a lockfile already carrying the broken
    // shape still loads; the writer is what normalizes it.
    let pkg = graph.packages.get("peer-host@1.0.0").unwrap();
    assert!(pkg.peer_dependencies_meta["jsdom"].optional);
    assert!(!pkg.peer_dependencies_meta["vite"].optional);

    let manifest = PackageJson {
        name: Some("peer-meta".to_string()),
        version: Some("1.0.0".to_string()),
        dependencies: [("peer-host".to_string(), "1.0.0".to_string())]
            .into_iter()
            .collect(),
        ..Default::default()
    };
    let out = dir.path().join("out.yaml");
    write(&out, &graph, &manifest).unwrap();
    let written = std::fs::read_to_string(&out).unwrap();

    assert!(
        !written.contains("vite: {}"),
        "an empty peerDependenciesMeta mapping is rejected by pnpm 12:\n{written}"
    );
    assert!(
        written.contains("      jsdom:\n        optional: true\n"),
        "the optional peer must keep its entry:\n{written}"
    );
    assert!(
        !written.contains("      vite:\n"),
        "the non-optional peer must be dropped from peerDependenciesMeta:\n{written}"
    );
    // Dropping the meta entry must not drop the declared peer range.
    assert!(
        written.contains("      vite: ^7.0.0\n"),
        "peerDependencies must still carry the non-optional peer:\n{written}"
    );
}

/// Property coverage for the `lockfileVersion` guard, which is new
/// parser code in `aube-lockfile` (see CLAUDE.md's `property_based`
/// rule). The invariant under test: acceptance depends only on the
/// numeric major, in either encoding pnpm has used, and any
/// non-numeric component is refused rather than half-read.
mod lockfile_version_properties {
    use super::super::read::lockfile_version_major;
    use proptest::prelude::*;

    proptest! {
        /// Quoted `major.minor` strings resolve to their major, so the
        /// v9 baseline is the only thing that decides acceptance.
        #[test]
        fn quoted_major_minor_resolves_to_major(major in 0u64..64, minor in 0u64..64) {
            let value = yaml_serde::Value::String(format!("{major}.{minor}"));
            prop_assert_eq!(lockfile_version_major(&value), Some(major));
        }

        /// A bare integer is read as the major itself.
        #[test]
        fn bare_integer_resolves_to_itself(major in 0u64..64) {
            let value = yaml_serde::Value::Number(major.into());
            prop_assert_eq!(lockfile_version_major(&value), Some(major));
        }

        /// Any component that isn't digits makes the whole value
        /// unreadable — never a partial read of the leading number.
        #[test]
        fn non_numeric_component_is_refused(
            major in 0u64..64,
            suffix in "[a-z][a-z0-9]*",
        ) {
            let value = yaml_serde::Value::String(format!("{major}.{suffix}"));
            prop_assert_eq!(lockfile_version_major(&value), None);
        }

        /// Whatever the encoding, a version resolves iff the reader
        /// would accept it, and 9 is the only one it accepts.
        #[test]
        fn acceptance_tracks_the_v9_baseline(major in 0u64..64) {
            let quoted = yaml_serde::Value::String(format!("{major}.0"));
            let bare = yaml_serde::Value::Number(major.into());
            let accepted = |v: &yaml_serde::Value| {
                lockfile_version_major(v) == Some(super::super::read::LOCKFILE_MAJOR)
            };
            prop_assert_eq!(accepted(&quoted), major == 9);
            prop_assert_eq!(accepted(&bare), major == 9);
        }
    }
}

fn written(graph: &LockfileGraph, manifest: &str) -> String {
    let dir = tempfile::tempdir().unwrap();
    let lockfile_path = dir.path().join("pnpm-lock.yaml");
    let manifest: PackageJson = serde_json::from_str(manifest).unwrap();
    write(&lockfile_path, graph, &manifest).unwrap();
    std::fs::read_to_string(&lockfile_path).unwrap()
}

const PNPM_SETTINGS: &str = "lockfileVersion: '9.0'\n\nsettings:\n  autoInstallPeers: true\n  excludeLinksFromLockfile: false\n\n";

/// pnpm 10 and 12 leave `packages:` and `snapshots:` out when nothing is
/// in them, rather than writing them as `{}`.
#[test]
fn empty_package_sections_are_left_out() {
    let graph = LockfileGraph {
        importers: BTreeMap::from([(".".to_string(), Vec::new())]),
        ..Default::default()
    };
    assert_eq!(
        written(&graph, r#"{"name":"nodeps","version":"1.0.0"}"#),
        format!("{PNPM_SETTINGS}importers:\n\n  .: {{}}\n")
    );
}

/// pnpm records a local package's path normalized (`link:./llink` becomes
/// `link:llink`) and keeps the manifest's spelling in `specifier:`. The
/// expected text is what pnpm 10.34.9 and 12.16.1 both write.
#[test]
fn local_paths_are_written_normalized() {
    let local = |name: &str, source: LocalSource| {
        let dep_path = source.dep_path(name);
        let pkg = LockedPackage {
            name: name.to_string(),
            version: "1.0.0".to_string(),
            dep_path: dep_path.clone(),
            local_source: Some(source),
            ..Default::default()
        };
        (dep_path, pkg)
    };
    let (ldir_key, ldir) = local("ldir", LocalSource::Directory("./ldir".into()));
    let (llink_key, llink) = local("llink", LocalSource::Link("./llink".into()));
    let direct = |name: &str, dep_path: &str, specifier: &str| DirectDep {
        name: name.to_string(),
        dep_path: dep_path.to_string(),
        dep_type: DepType::Production,
        specifier: Some(specifier.to_string()),
    };
    let graph = LockfileGraph {
        importers: BTreeMap::from([(
            ".".to_string(),
            vec![
                direct("ldir", &ldir_key, "file:./ldir"),
                direct("llink", &llink_key, "link:./llink"),
            ],
        )]),
        packages: BTreeMap::from([(ldir_key, ldir), (llink_key, llink)]),
        ..Default::default()
    };
    let manifest = r#"{"name":"fmt","version":"1.0.0","dependencies":{"llink":"link:./llink","ldir":"file:./ldir"}}"#;
    assert_eq!(
        written(&graph, manifest),
        format!(
            "{PNPM_SETTINGS}importers:\n\n  .:\n    dependencies:\n      \
             ldir:\n        specifier: file:./ldir\n        version: file:ldir\n      \
             llink:\n        specifier: link:./llink\n        version: link:llink\n\n\
             packages:\n\n  ldir@file:ldir:\n    resolution: {{directory: ldir, type: directory}}\n\n\
             snapshots:\n\n  ldir@file:ldir: {{}}\n"
        )
    );
}

/// pnpm 10.34.10's own file for a git package that records every field and
/// depends on a second one. Reading and writing it changes nothing.
#[test]
fn git_packages_round_trip_as_pnpm_writes_them() {
    let pnpm = r#"lockfileVersion: '9.0'

settings:
  autoInstallPeers: true
  excludeLinksFromLockfile: false

importers:

  .:
    dependencies:
      full-dep:
        specifier: git+ssh://git@h.example/group/full.git#v2.1.0
        version: git+ssh://git@h.example/group/full.git#01297cc235dc614e65d474c16725e70acd846629

packages:

  full-dep@git+ssh://git@h.example/group/full.git#01297cc235dc614e65d474c16725e70acd846629:
    resolution: {commit: 01297cc235dc614e65d474c16725e70acd846629, repo: ssh://git@h.example/group/full.git, type: git}
    version: 2.1.0
    engines: {node: '>=18'}
    cpu: [x64, arm64]
    os: [linux, darwin, win32]
    hasBin: true
    peerDependencies:
      is-buffer: ^2.0.0
    peerDependenciesMeta:
      is-buffer:
        optional: true

  is-number@6.0.0:
    resolution: {integrity: sha512-Wu1VHeILBK8KAWJUAiSZQX94GmOE45Rg6/538fKwiloUu21KncEkYGPqob2oSZ5mUT73vLGrHQjKw3KMPwfDzg==}
    engines: {node: '>=0.10.0'}

  is-number@7.0.0:
    resolution: {integrity: sha512-41Cifkg6e8TylSpdtTpeLVMqvSBEVzTttHvERD741+pnZ8ANv0004MRL43QKPDlK9cGvNp6NZWZUBlbGXYxxng==}
    engines: {node: '>=0.12.0'}

  is-odd@3.0.1:
    resolution: {integrity: sha512-CQpnWPrDwmP1+SMHXZhtLtJv90yiyVfluGsX5iNCVkrhQtU3TQHsUWPG9wkdk9Lgd5yNpAg9jQEo90CBaXgWMA==}
    engines: {node: '>=4'}

  leaf-dep@git+ssh://git@h.example/group/leaf.git#fe067b148fe2a2f845895081e4bef082c7bc871f:
    resolution: {commit: fe067b148fe2a2f845895081e4bef082c7bc871f, repo: ssh://git@h.example/group/leaf.git, type: git}
    version: 1.0.0

snapshots:

  full-dep@git+ssh://git@h.example/group/full.git#01297cc235dc614e65d474c16725e70acd846629:
    dependencies:
      is-number: 7.0.0
      leaf-dep: git+ssh://git@h.example/group/leaf.git#fe067b148fe2a2f845895081e4bef082c7bc871f

  is-number@6.0.0: {}

  is-number@7.0.0: {}

  is-odd@3.0.1:
    dependencies:
      is-number: 6.0.0

  leaf-dep@git+ssh://git@h.example/group/leaf.git#fe067b148fe2a2f845895081e4bef082c7bc871f:
    dependencies:
      is-odd: 3.0.1
"#;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("pnpm-lock.yaml");
    std::fs::write(&path, pnpm).unwrap();
    let graph = parse(&path).unwrap();
    assert_eq!(graph.packages.len(), 5, "one package per entry");
    let mut manifest = PackageJson::default();
    manifest.dependencies.insert(
        "full-dep".to_string(),
        "git+ssh://git@h.example/group/full.git#v2.1.0".to_string(),
    );
    write(&path, &graph, &manifest).unwrap();
    assert_eq!(std::fs::read_to_string(&path).unwrap(), pnpm);
}

/// Earlier releases keyed a git package without pnpm's `git+` and recorded no
/// `version:`. Such a file still reads, and a rewrite takes pnpm's spelling
/// without inventing the version it does not know.
#[test]
fn a_git_entry_from_an_earlier_release_reads_and_takes_pnpms_key() {
    let old = r#"lockfileVersion: '9.0'

settings:
  autoInstallPeers: true
  excludeLinksFromLockfile: false

importers:

  .:
    dependencies:
      leaf:
        specifier: git+ssh://git@h.example/leaf.git#v1
        version: ssh://git@h.example/leaf.git#fe067b148fe2a2f845895081e4bef082c7bc871f

packages:

  dep@1.0.0:
    resolution: {integrity: sha512-dep}

  leaf@ssh://git@h.example/leaf.git#fe067b148fe2a2f845895081e4bef082c7bc871f:
    resolution: {commit: fe067b148fe2a2f845895081e4bef082c7bc871f, repo: ssh://git@h.example/leaf.git, type: git}

snapshots:

  dep@1.0.0: {}

  leaf@ssh://git@h.example/leaf.git#fe067b148fe2a2f845895081e4bef082c7bc871f:
    dependencies:
      dep: 1.0.0
"#;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("pnpm-lock.yaml");
    std::fs::write(&path, old).unwrap();
    let graph = parse(&path).unwrap();
    let mut manifest = PackageJson::default();
    manifest.dependencies.insert(
        "leaf".to_string(),
        "git+ssh://git@h.example/leaf.git#v1".to_string(),
    );
    write(&path, &graph, &manifest).unwrap();
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        old.replace("version: ssh:", "version: git+ssh:")
            .replace("leaf@ssh:", "leaf@git+ssh:")
    );
}
