use super::berry::{parse_berry_spec, range_has_protocol, split_berry_header};
use super::classic::{parse_npm_alias_real_name, parse_spec_name, resolved_sha1_integrity};
use super::*;
use crate::{DepType, LocalSource, LockedPackage};
use proptest::prelude::*;
use std::collections::BTreeMap;
use std::path::PathBuf;

fn make_manifest(deps: &[(&str, &str)], dev: &[(&str, &str)]) -> aube_manifest::PackageJson {
    aube_manifest::PackageJson {
        name: Some("test".to_string()),
        version: Some("1.0.0".to_string()),
        dependencies: deps
            .iter()
            .map(|(n, r)| (n.to_string(), r.to_string()))
            .collect(),
        dev_dependencies: dev
            .iter()
            .map(|(n, r)| (n.to_string(), r.to_string()))
            .collect(),
        peer_dependencies: Default::default(),
        optional_dependencies: Default::default(),
        update_config: None,
        scripts: Default::default(),
        engines: Default::default(),
        dev_engines: None,
        workspaces: None,
        bundled_dependencies: None,
        extra: Default::default(),
    }
}

#[test]
fn test_parse_spec_name() {
    assert_eq!(parse_spec_name("foo@^1.0.0"), Some("foo".to_string()));
    assert_eq!(parse_spec_name("foo@1.2.3"), Some("foo".to_string()));
    assert_eq!(
        parse_spec_name("@scope/pkg@^1.0.0"),
        Some("@scope/pkg".to_string())
    );
    assert_eq!(parse_spec_name("foo"), None);
}

#[test]
fn test_parse_simple() {
    let tmp = tempfile::NamedTempFile::new().unwrap();
    let content = r#"# yarn lockfile v1

foo@^1.0.0:
  version "1.2.3"
  resolved "https://example.com/foo-1.2.3.tgz"
  integrity sha512-aaa
  dependencies:
    bar "^2.0.0"

bar@^2.0.0:
  version "2.5.0"
  resolved "https://example.com/bar-2.5.0.tgz"
  integrity sha512-bbb
"#;
    std::fs::write(tmp.path(), content).unwrap();
    let manifest = make_manifest(&[("foo", "^1.0.0")], &[]);
    let graph = parse(tmp.path(), &manifest).unwrap();

    assert_eq!(graph.packages.len(), 2);
    assert!(graph.packages.contains_key("foo@1.2.3"));
    assert!(graph.packages.contains_key("bar@2.5.0"));

    let foo = &graph.packages["foo@1.2.3"];
    assert_eq!(foo.integrity.as_deref(), Some("sha512-aaa"));
    assert_eq!(
        foo.tarball_url.as_deref(),
        Some("https://example.com/foo-1.2.3.tgz")
    );
    assert_eq!(
        foo.dependencies.get("bar").map(String::as_str),
        Some("2.5.0")
    );

    let root = graph.importers.get(".").unwrap();
    assert_eq!(root.len(), 1);
    assert_eq!(root[0].name, "foo");
    assert_eq!(root[0].dep_path, "foo@1.2.3");
}

/// Lockfiles written before Yarn 1.10 have no `integrity`; Yarn 1 verifies such
/// a tarball against the SHA-1 after `#` in `resolved`.
#[test]
fn a_classic_entry_without_integrity_is_verified_by_its_resolved_sha1() {
    let tmp = tempfile::NamedTempFile::new().unwrap();
    let content = r#"# yarn lockfile v1

foo@^1.0.0:
  version "1.0.0"
  resolved "https://example.com/foo-1.0.0.tgz#0123456789abcdef0123456789abcdef01234567"

bar@^1.0.0:
  version "1.0.0"
  resolved "https://example.com/bar-1.0.0.tgz#0123456789abcdef0123456789abcdef01234567"
  integrity sha512-bar
"#;
    std::fs::write(tmp.path(), content).unwrap();
    let manifest = make_manifest(&[("foo", "^1.0.0"), ("bar", "^1.0.0")], &[]);
    let graph = parse(tmp.path(), &manifest).unwrap();

    assert_eq!(
        graph.packages["foo@1.0.0"].integrity.as_deref(),
        Some("sha1-ASNFZ4mrze8BI0VniavN7wEjRWc=")
    );
    assert_eq!(
        graph.packages["bar@1.0.0"].integrity.as_deref(),
        Some("sha512-bar")
    );
}

/// Yarn 1 records the SHA-1 of a dependency's own tarball URL the same way.
#[test]
fn a_classic_tarball_url_is_read_with_its_checksum() {
    let tmp = tempfile::NamedTempFile::new().unwrap();
    let content = r#"# yarn lockfile v1

"foo@https://example.com/real.tgz":
  version "1.2.3"
  resolved "https://example.com/real.tgz#0123456789abcdef0123456789abcdef01234567"
  dependencies:
    bar "https://example.com/bar.tgz"

"bar@https://example.com/bar.tgz":
  version "2.0.0"
  resolved "https://example.com/bar.tgz#0123456789abcdef0123456789abcdef01234567"
  integrity sha512-bar
"#;
    std::fs::write(tmp.path(), content).unwrap();
    let manifest = make_manifest(&[("foo", "https://example.com/real.tgz")], &[]);
    let graph = parse(tmp.path(), &manifest).unwrap();

    let foo = &graph.packages[&graph.importers["."][0].dep_path];
    let bar = &graph.packages[&format!("bar@{}", foo.dependencies["bar"])];
    for (package, version, url, integrity) in [
        (
            foo,
            "1.2.3",
            "https://example.com/real.tgz",
            "sha1-ASNFZ4mrze8BI0VniavN7wEjRWc=",
        ),
        (bar, "2.0.0", "https://example.com/bar.tgz", "sha512-bar"),
    ] {
        assert_eq!(package.version, version);
        assert_eq!(package.integrity.as_deref(), Some(integrity));
        assert_eq!(
            package.local_source,
            Some(LocalSource::RemoteTarball(crate::RemoteTarballSource {
                url: url.to_string(),
                integrity: integrity.to_string(),
                git_hosted: false,
            }))
        );
    }
}

#[test]
fn a_classic_repository_address_keeps_its_commit_in_package_lock_json() {
    let dir = tempfile::tempdir().unwrap();
    let yarn_lock = dir.path().join("yarn.lock");
    std::fs::write(
        &yarn_lock,
        r#"# yarn lockfile v1

"foo@https://github.com/u/r#v1.0.0":
  version "1.0.0"
  resolved "https://github.com/u/r#0123456789abcdef0123456789abcdef01234567"
"#,
    )
    .unwrap();
    let manifest = make_manifest(&[("foo", "https://github.com/u/r#v1.0.0")], &[]);
    let graph = parse(&yarn_lock, &manifest).unwrap();

    let package_lock = dir.path().join("package-lock.json");
    crate::npm::write(&package_lock, &graph, &manifest).unwrap();
    let written: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&package_lock).unwrap()).unwrap();
    assert_eq!(
        written["packages"]["node_modules/foo"]["resolved"],
        "git+ssh://git@github.com/u/r.git#0123456789abcdef0123456789abcdef01234567"
    );
}

/// A `resolved` fragment that is not 40 hex digits: one short or long, or one
/// with a character that is not a hex digit, ASCII or otherwise.
fn malformed_sha1_fragment() -> impl Strategy<Value = String> {
    prop_oneof![
        "[0-9a-fA-F]{0,39}",
        "[0-9a-fA-F]{41,60}",
        ("[0-9a-fA-F]{0,39}", "[^0-9a-fA-F#]", "[0-9a-fA-F]{0,39}")
            .prop_map(|(head, odd, tail)| format!("{head}{odd}{tail}")),
    ]
}

proptest! {
    /// Any 40-digit fragment, in either case, stands for the SHA-1 it spells.
    #[test]
    fn a_resolved_sha1_fragment_reads_as_its_digest(
        digest in prop::array::uniform20(any::<u8>()),
        upper in prop::collection::vec(any::<bool>(), 40),
        url in "https://[a-z]{1,8}\\.example/[a-z/-]{0,20}\\.tgz",
    ) {
        use base64::Engine;
        let hex: String = digest
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>()
            .chars()
            .zip(&upper)
            .map(|(c, &up)| if up { c.to_ascii_uppercase() } else { c })
            .collect();
        let sri = format!("sha1-{}", base64::engine::general_purpose::STANDARD.encode(digest));
        prop_assert_eq!(resolved_sha1_integrity(&format!("{url}#{hex}")), Some(sri));
    }

    /// Any other fragment, or none, stands for no digest, and never panics.
    #[test]
    fn a_malformed_resolved_fragment_reads_as_no_digest(fragment in malformed_sha1_fragment()) {
        let after_hash = format!("https://r.example/p.tgz#{fragment}");
        prop_assert_eq!(resolved_sha1_integrity(&after_hash), None);
        let no_hash = format!("https://r.example/p-{fragment}.tgz");
        prop_assert_eq!(resolved_sha1_integrity(&no_hash), None);
    }
}

#[test]
fn classic_import_preserves_custom_registry_tarball_url() {
    let tmp = tempfile::NamedTempFile::new().unwrap();
    let content = r#"# yarn lockfile v1

"@scope/pkg@^1.0.0":
  version "1.0.0"
  resolved "https://npm.example.test/@scope/pkg/-/pkg-1.0.0.tgz#0123456789abcdef0123456789abcdef01234567"
  integrity sha512-private
"#;
    std::fs::write(tmp.path(), content).unwrap();
    let manifest = make_manifest(&[("@scope/pkg", "^1.0.0")], &[]);
    let graph = parse(tmp.path(), &manifest).unwrap();
    let pkg = graph
        .packages
        .get("@scope/pkg@1.0.0")
        .expect("scoped package");
    assert_eq!(
        pkg.tarball_url.as_deref(),
        Some("https://npm.example.test/@scope/pkg/-/pkg-1.0.0.tgz")
    );

    let out = tempfile::NamedTempFile::new().unwrap();
    crate::pnpm::write(out.path(), &graph, &manifest).unwrap();
    let yaml = std::fs::read_to_string(out.path()).unwrap();
    assert!(
        yaml.contains("tarball: https://npm.example.test/@scope/pkg/-/pkg-1.0.0.tgz"),
        "{yaml}"
    );

    let round_trip_graph = crate::pnpm::parse(out.path()).unwrap();
    let second_out = tempfile::NamedTempFile::new().unwrap();
    crate::pnpm::write(second_out.path(), &round_trip_graph, &manifest).unwrap();
    let second_yaml = std::fs::read_to_string(second_out.path()).unwrap();
    assert!(
        second_yaml.contains("tarball: https://npm.example.test/@scope/pkg/-/pkg-1.0.0.tgz"),
        "{second_yaml}"
    );
}

/// A git block's `resolved` is the pinned repo+commit, never a tarball —
/// keeping it as `tarball_url` would make the writers emit a `tarball:`
/// that 404s (the non-npmjs-host preserve rule would otherwise carry it
/// through verbatim). nub's classic reader classifies a pinned git block
/// as a real `LocalSource::Git`, so the entry is keyed by the FS-safe git
/// dep_path rather than a registry `name@version`.
#[test]
fn classic_parse_does_not_treat_git_resolved_url_as_tarball_url() {
    let tmp = tempfile::NamedTempFile::new().unwrap();
    let content = r#"# yarn lockfile v1

"git-pkg@git+https://github.com/acme/git-pkg.git#main":
  version "1.0.0"
  resolved "https://github.com/acme/git-pkg.git#abcdef0123456789abcdef0123456789abcdef01"
"#;
    std::fs::write(tmp.path(), content).unwrap();
    let manifest = make_manifest(
        &[("git-pkg", "git+https://github.com/acme/git-pkg.git#main")],
        &[],
    );
    let graph = parse(tmp.path(), &manifest).unwrap();
    let dep = graph.importers["."]
        .iter()
        .find(|d| d.name == "git-pkg")
        .expect("git direct dep");
    let pkg = &graph.packages[&dep.dep_path];
    assert!(
        pkg.tarball_url.is_none(),
        "git resolved URL must not be kept as a tarball URL, got {:?}",
        pkg.tarball_url
    );
    let Some(LocalSource::Git(git)) = &pkg.local_source else {
        panic!("expected a git local source, got {:?}", pkg.local_source);
    };
    assert_eq!(git.resolved, "abcdef0123456789abcdef0123456789abcdef01");
}

#[test]
fn test_parse_scoped_and_multi_spec() {
    let tmp = tempfile::NamedTempFile::new().unwrap();
    let content = r#"# yarn lockfile v1

"@scope/pkg@>=1.0.0, <2.0.0", "@scope/pkg@^1.1.0":
  version "1.1.0"
  integrity sha512-zzz
"#;
    std::fs::write(tmp.path(), content).unwrap();
    let manifest = make_manifest(&[("@scope/pkg", ">=1.0.0, <2.0.0")], &[]);
    let graph = parse(tmp.path(), &manifest).unwrap();

    assert!(graph.packages.contains_key("@scope/pkg@1.1.0"));
    let root = graph.importers.get(".").unwrap();
    assert_eq!(root[0].name, "@scope/pkg");
    assert_eq!(root[0].dep_path, "@scope/pkg@1.1.0");
}

/// Yarn classic supports the `npm:` protocol to rename a dep on
/// import — `react-loadable: "npm:@docusaurus/react-loadable@5.5.2"`
/// installs `@docusaurus/react-loadable` under
/// `node_modules/react-loadable/`. The lockfile records the alias
/// in the spec key and the real name only behind the `npm:` value.
/// Without surfacing the real name into `LockedPackage.alias_of`,
/// the install path would fetch the alias-qualified URL and 404
/// (https://github.com/aubepkg/aube/discussions/681).
#[test]
fn test_parse_npm_protocol_alias_transitive() {
    let tmp = tempfile::NamedTempFile::new().unwrap();
    let content = r#"# yarn lockfile v1

"@docusaurus/core@2.1.0":
  version "2.1.0"
  integrity sha512-aaa
  dependencies:
    react-loadable "npm:@docusaurus/react-loadable@5.5.2"

"react-loadable@npm:@docusaurus/react-loadable@5.5.2":
  version "5.5.2"
  integrity sha512-bbb
"#;
    std::fs::write(tmp.path(), content).unwrap();
    let manifest = make_manifest(&[("@docusaurus/core", "2.1.0")], &[]);
    let graph = parse(tmp.path(), &manifest).unwrap();

    let aliased = graph
        .packages
        .get("react-loadable@5.5.2")
        .expect("aliased entry should be keyed by the alias dep_path");
    assert_eq!(aliased.name, "react-loadable");
    assert_eq!(aliased.version, "5.5.2");
    assert_eq!(
        aliased.alias_of.as_deref(),
        Some("@docusaurus/react-loadable")
    );
    assert_eq!(aliased.registry_name(), "@docusaurus/react-loadable");

    // The parent must still resolve the transitive ref to the
    // alias dep_path — symlinks under node_modules/.aube/<parent>/
    // key on the alias, not the real name.
    let core = &graph.packages["@docusaurus/core@2.1.0"];
    assert_eq!(
        core.dependencies.get("react-loadable").map(String::as_str),
        Some("5.5.2")
    );
}

#[test]
fn test_parse_classic_dependency_values_are_dep_path_tails() {
    let tmp = tempfile::NamedTempFile::new().unwrap();
    let content = r#"# yarn lockfile v1

"@rollup/plugin-replace@2.4.1":
  version "2.4.1"
  integrity sha512-aaa
  dependencies:
    "@rollup/pluginutils" "^3.1.0"
    magic-string "^0.25.9"

"@rollup/pluginutils@^3.1.0":
  version "3.1.0"
  integrity sha512-bbb

magic-string@^0.25.9:
  version "0.25.9"
  integrity sha512-ccc
  dependencies:
    sourcemap-codec "^1.4.8"

sourcemap-codec@^1.4.8:
  version "1.4.8"
  integrity sha512-ddd
"#;
    std::fs::write(tmp.path(), content).unwrap();
    let manifest = make_manifest(&[("@rollup/plugin-replace", "2.4.1")], &[]);
    let graph = parse(tmp.path(), &manifest).unwrap();

    let replace = &graph.packages["@rollup/plugin-replace@2.4.1"];
    assert_eq!(
        replace
            .dependencies
            .get("@rollup/pluginutils")
            .map(String::as_str),
        Some("3.1.0")
    );
    assert_eq!(
        replace.dependencies.get("magic-string").map(String::as_str),
        Some("0.25.9")
    );

    let magic_string = &graph.packages["magic-string@0.25.9"];
    assert_eq!(
        magic_string
            .dependencies
            .get("sourcemap-codec")
            .map(String::as_str),
        Some("1.4.8")
    );
}

/// A yarn-classic `link:` dep is a local on-disk package, not a
/// registry one: yarn records the block keyed by the spec
/// `name@link:<path>` with `version "0.0.0"` and no `resolved` URL.
/// The parser must recognize the protocol and attach a
/// `LocalSource::Link` so the linker symlinks the directory; without
/// it the dep falls through as a registry package, and the installer
/// builds a `<name>/-/<name>-0.0.0.tgz` registry URL that 404s and
/// aborts the whole install.
///
/// Shape taken from facebook/react's committed yarn.lock
/// (`eslint-plugin-react-internal@link:./scripts/eslint-rules`), found
/// by differential corpus testing against react.
#[test]
fn test_parse_classic_link_protocol_is_local_not_registry() {
    let tmp = tempfile::NamedTempFile::new().unwrap();
    let content = r#"# yarn lockfile v1

"eslint-plugin-react-internal@link:./scripts/eslint-rules":
  version "0.0.0"
  uid ""
"#;
    std::fs::write(tmp.path(), content).unwrap();
    let manifest = make_manifest(
        &[],
        &[(
            "eslint-plugin-react-internal",
            "link:./scripts/eslint-rules",
        )],
    );
    let graph = parse(tmp.path(), &manifest).unwrap();

    let key = LocalSource::Link(PathBuf::from("./scripts/eslint-rules"))
        .dep_path("eslint-plugin-react-internal");
    let pkg = graph
        .packages
        .get(&key)
        .expect("link: dep must be keyed by its LocalSource::Link dep_path");
    assert!(
        matches!(&pkg.local_source, Some(LocalSource::Link(p)) if p == &PathBuf::from("./scripts/eslint-rules")),
        "link: dep must carry LocalSource::Link so the linker symlinks instead of fetching a 0.0.0 tarball"
    );

    let dep = graph.importers["."]
        .iter()
        .find(|d| d.name == "eslint-plugin-react-internal")
        .expect("link: dep must resolve as a direct dep of the importer");
    assert_eq!(dep.dep_path, key);
}

/// Round-trip safety: our writer emits the canonical
/// `"name@version"` spec first and the npm-alias spec alongside it.
/// On reparse the `[0]` spec carries no `npm:`, so the alias must
/// be detected by scanning every spec in the header — not just the
/// first one.
#[test]
fn test_parse_npm_protocol_alias_canonical_spec_first() {
    let tmp = tempfile::NamedTempFile::new().unwrap();
    let content = r#"# yarn lockfile v1

"react-loadable@5.5.2", "react-loadable@npm:@docusaurus/react-loadable@5.5.2":
  version "5.5.2"
  integrity sha512-bbb
"#;
    std::fs::write(tmp.path(), content).unwrap();
    let manifest = make_manifest(&[], &[]);
    let graph = parse(tmp.path(), &manifest).unwrap();

    let aliased = &graph.packages["react-loadable@5.5.2"];
    assert_eq!(
        aliased.alias_of.as_deref(),
        Some("@docusaurus/react-loadable")
    );
}

/// Yarn 1 merges an npm alias into the block of the package it names, in
/// either order (angular-cli 17 and typescript-eslint v6 have both). An edge on
/// either name resolves to a package of that name.
#[test]
fn classic_block_merging_an_alias_into_its_target_keys_each_name() {
    for header in [
        r#""string-width-cjs@npm:string-width@^4.2.0", string-width@^4.1.0:"#,
        r#"string-width@^4.1.0, "string-width-cjs@npm:string-width@^4.2.0":"#,
    ] {
        let tmp = tempfile::NamedTempFile::new().unwrap();
        let content = format!(
            r#"# yarn lockfile v1

"@isaacs/cliui@8.0.2":
  version "8.0.2"
  dependencies:
    string-width "^4.1.0"
    string-width-cjs "npm:string-width@^4.2.0"

{header}
  version "4.2.3"
  integrity sha512-ccc
"#
        );
        std::fs::write(tmp.path(), content).unwrap();
        let manifest = make_manifest(&[("@isaacs/cliui", "8.0.2")], &[]);
        let graph = parse(tmp.path(), &manifest).unwrap();

        let cliui = &graph.packages["@isaacs/cliui@8.0.2"];
        for name in ["string-width", "string-width-cjs"] {
            assert_eq!(
                cliui.dependencies.get(name).map(String::as_str),
                Some("4.2.3"),
                "{name} under {header}"
            );
        }
        let real = &graph.packages["string-width@4.2.3"];
        assert_eq!(real.alias_of, None, "{header}");
        let alias = &graph.packages["string-width-cjs@4.2.3"];
        assert_eq!(alias.name, "string-width-cjs", "{header}");
        assert_eq!(alias.registry_name(), "string-width", "{header}");
    }
}

#[test]
fn test_parse_npm_alias_real_name_helper() {
    assert_eq!(
        parse_npm_alias_real_name("react-loadable@npm:@docusaurus/react-loadable@5.5.2"),
        Some("@docusaurus/react-loadable".to_string())
    );
    assert_eq!(
        parse_npm_alias_real_name("h3-v2@npm:h3@2.0.1-rc.20"),
        Some("h3".to_string())
    );
    assert_eq!(
        parse_npm_alias_real_name("@my-scope/alias@npm:@upstream/pkg@^1.0.0"),
        Some("@upstream/pkg".to_string())
    );
    // No npm: protocol — the common case.
    assert_eq!(parse_npm_alias_real_name("foo@^1.0.0"), None);
    assert_eq!(parse_npm_alias_real_name("@scope/pkg@^1.0.0"), None);
    // Other protocols pass through as non-aliases (workspace:, file:, …).
    assert_eq!(parse_npm_alias_real_name("foo@workspace:*"), None);
}

#[test]
fn test_detect_berry_vs_classic() {
    // The `__metadata:` marker is what distinguishes berry from
    // classic; `is_berry` is the primary dispatcher signal so we
    // assert it fires on every version berry has emitted
    // (`__metadata.version` 3 through 8 across yarn 2–4).
    assert!(is_berry("__metadata:\n  version: 6\n"));
    assert!(is_berry("# comment\n__metadata:\n  version: 8\n"));
    assert!(!is_berry(
        "# yarn lockfile v1\n\nfoo@^1.0.0:\n  version \"1.0.0\"\n"
    ));
}

/// Parse → write → parse should preserve package set,
/// versions, integrity, and the resolved transitive graph. If
/// the writer emits malformed block headers or forgets to
/// requote, round-trip breaks here.
#[test]
fn test_write_roundtrip() {
    let tmp = tempfile::NamedTempFile::new().unwrap();
    let content = r#"# yarn lockfile v1

foo@^1.0.0:
  version "1.2.3"
  integrity sha512-foo
  dependencies:
    bar "^2.0.0"

bar@^2.0.0:
  version "2.5.0"
  integrity sha512-bar
"#;
    std::fs::write(tmp.path(), content).unwrap();
    let manifest = make_manifest(&[("foo", "^1.0.0")], &[]);
    let graph = parse(tmp.path(), &manifest).unwrap();

    let out = tempfile::NamedTempFile::new().unwrap();
    write_classic(out.path(), &graph, &manifest).unwrap();

    let reparsed = parse(out.path(), &manifest).unwrap();
    assert_eq!(reparsed.importers["."][0].dep_path, "foo@1.2.3");
    assert!(reparsed.packages.contains_key("foo@1.2.3"));
    assert!(reparsed.packages.contains_key("bar@2.5.0"));
    assert_eq!(
        reparsed.packages["foo@1.2.3"].integrity.as_deref(),
        Some("sha512-foo")
    );
    // foo asks for `bar "^2.0.0"`, which bar's entry answers.
    assert_eq!(
        reparsed.packages["foo@1.2.3"]
            .dependencies
            .get("bar")
            .map(String::as_str),
        Some("2.5.0")
    );
}

#[test]
fn classic_keeps_transitive_optional_dependencies_through_parse_and_write() {
    let tmp = tempfile::NamedTempFile::new().unwrap();
    let content = r#"# yarn lockfile v1

"@rolldown/binding-darwin-arm64@1.2.12":
  version "1.2.12"
  integrity sha512-darwin

"@rolldown/binding-linux-x64-gnu@1.2.12":
  version "1.2.12"
  integrity sha512-linux

rolldown@1.2.12:
  version "1.2.12"
  integrity sha512-rolldown
  dependencies:
    "@oxc-project/types" "=0.152.0"
  optionalDependencies:
    "@rolldown/binding-darwin-arm64" "1.2.12"
    "@rolldown/binding-linux-x64-gnu" "1.2.12"

"@oxc-project/types@=0.152.0":
  version "0.152.0"
  integrity sha512-types
"#;
    std::fs::write(tmp.path(), content).unwrap();
    let manifest = make_manifest(&[("rolldown", "1.2.12")], &[]);
    let graph = parse(tmp.path(), &manifest).unwrap();

    let rolldown = &graph.packages["rolldown@1.2.12"];
    for binding in [
        "@rolldown/binding-darwin-arm64",
        "@rolldown/binding-linux-x64-gnu",
    ] {
        assert_eq!(
            rolldown
                .optional_dependencies
                .get(binding)
                .map(String::as_str),
            Some("1.2.12"),
            "{binding} should be an optional edge of rolldown"
        );
        assert!(
            rolldown.dependencies.contains_key(binding),
            "{binding} should be mirrored into dependencies so the linker walks it"
        );
    }
    assert!(
        !rolldown
            .optional_dependencies
            .contains_key("@oxc-project/types")
    );

    let out = tempfile::NamedTempFile::new().unwrap();
    write_classic(out.path(), &graph, &manifest).unwrap();
    let written = std::fs::read_to_string(out.path()).unwrap();
    let block = written
        .split("\n\n")
        .find(|b| b.contains("\nrolldown@1.2.12:") || b.starts_with("rolldown@1.2.12:"))
        .unwrap();
    assert!(
        block.contains(
            "  dependencies:\n    \"@oxc-project/types\" \"=0.152.0\"\n  optionalDependencies:\n    \"@rolldown/binding-darwin-arm64\" \"1.2.12\"\n"
        ),
        "rolldown's block should keep yarn's section split, got:\n{block}"
    );

    let reparsed = parse(out.path(), &manifest).unwrap();
    assert_eq!(
        reparsed.packages["rolldown@1.2.12"].optional_dependencies,
        rolldown.optional_dependencies
    );
}

#[test]
fn test_dev_dep_classification() {
    let tmp = tempfile::NamedTempFile::new().unwrap();
    let content = r#"foo@^1.0.0:
  version "1.0.0"
"#;
    std::fs::write(tmp.path(), content).unwrap();
    let manifest = make_manifest(&[], &[("foo", "^1.0.0")]);
    let graph = parse(tmp.path(), &manifest).unwrap();
    let root = graph.importers.get(".").unwrap();
    assert_eq!(root[0].dep_type, DepType::Dev);
}

// ---- berry (v2+) ---------------------------------------------------

#[test]
fn test_parse_berry_spec() {
    assert_eq!(
        parse_berry_spec("lodash@npm:^4.17.0"),
        Some(("lodash", "npm", "^4.17.0"))
    );
    assert_eq!(
        parse_berry_spec("@types/node@npm:20.1.0"),
        Some(("@types/node", "npm", "20.1.0"))
    );
    assert_eq!(
        parse_berry_spec("my-pkg@workspace:."),
        Some(("my-pkg", "workspace", "."))
    );
    // Missing protocol colon: malformed.
    assert_eq!(parse_berry_spec("no-protocol"), None);
}

#[test]
fn test_split_berry_header() {
    let specs = split_berry_header("lodash@npm:^4.17.0, lodash@npm:^4.18.0");
    assert_eq!(
        specs,
        vec![
            "lodash@npm:^4.17.0".to_string(),
            "lodash@npm:^4.18.0".to_string()
        ]
    );
    let single = split_berry_header("foo@npm:1.0.0");
    assert_eq!(single, vec!["foo@npm:1.0.0".to_string()]);
    assert_eq!(
        split_berry_header("p-limit@npm:^3.0.2, p-limit@npm:^3.1.0 "),
        ["p-limit@npm:^3.0.2", "p-limit@npm:^3.1.0 "]
    );
}

#[test]
fn test_range_has_protocol() {
    assert!(range_has_protocol("npm:^1.0.0"));
    assert!(range_has_protocol("workspace:*"));
    assert!(range_has_protocol("file:./pkgs/foo"));
    assert!(range_has_protocol("patch:react@^18.0.0#./mypatch.patch"));
    // Compound transports: berry emits these for git-over-ssh /
    // git-over-https, and the writer must not re-prefix them with
    // `npm:` when building header specs from the manifest range.
    assert!(range_has_protocol("git+ssh://git@github.com/u/r.git"));
    assert!(range_has_protocol("git+https://github.com/u/r.git"));
    assert!(range_has_protocol("git+file:./vendored.git"));
    // Bare semver ranges never have a protocol.
    assert!(!range_has_protocol("^1.0.0"));
    assert!(!range_has_protocol("1.2.3"));
    assert!(!range_has_protocol(">=1.0 <2.0"));
}

/// Realistic yarn 4 lockfile with `npm:` deps — the overwhelming
/// majority real-world case. Exercises `__metadata` parsing,
/// multi-spec block headers, nested `dependencies:`, and the
/// direct-dep pass that prepends `npm:` to manifest ranges.
#[test]
fn berry_optional_dependencies_meta_and_conditions_round_trip() {
    let tmp = tempfile::NamedTempFile::new().unwrap();
    let content = r#"__metadata:
  version: 8
  cacheKey: 10c0

"@rolldown/binding-darwin-arm64@npm:1.2.12":
  version: 1.2.12
  resolution: "@rolldown/binding-darwin-arm64@npm:1.2.12"
  conditions: os=darwin & cpu=arm64
  languageName: node
  linkType: hard

"@rolldown/binding-linux-x64-gnu@npm:1.2.12":
  version: 1.2.12
  resolution: "@rolldown/binding-linux-x64-gnu@npm:1.2.12"
  conditions: os=linux & cpu=x64 & libc=glibc
  languageName: node
  linkType: hard

"@rolldown/pluginutils@npm:^1.0.0":
  version: 1.1.1
  resolution: "@rolldown/pluginutils@npm:1.1.1"
  languageName: node
  linkType: hard

"rolldown@npm:1.2.12":
  version: 1.2.12
  resolution: "rolldown@npm:1.2.12"
  dependencies:
    "@rolldown/binding-darwin-arm64": "npm:1.2.12"
    "@rolldown/binding-linux-x64-gnu": "npm:1.2.12"
    "@rolldown/pluginutils": "npm:^1.0.0"
  dependenciesMeta:
    "@rolldown/binding-darwin-arm64":
      optional: true
    "@rolldown/binding-linux-x64-gnu":
      optional: true
  languageName: node
  linkType: hard
"#;
    std::fs::write(tmp.path(), content).unwrap();
    let manifest = make_manifest(&[("rolldown", "1.2.12")], &[]);
    let graph = parse(tmp.path(), &manifest).unwrap();

    let rolldown = &graph.packages["rolldown@1.2.12"];
    assert_eq!(
        rolldown
            .dependencies
            .get("@rolldown/pluginutils")
            .map(String::as_str),
        Some("1.1.1"),
        "edge values are dep_path tails, which the isolated linker joins to the name"
    );
    assert_eq!(
        rolldown.optional_dependencies.keys().collect::<Vec<_>>(),
        [
            "@rolldown/binding-darwin-arm64",
            "@rolldown/binding-linux-x64-gnu"
        ]
    );
    assert!(
        rolldown
            .dependencies
            .contains_key("@rolldown/binding-darwin-arm64")
    );
    let linux = &graph.packages["@rolldown/binding-linux-x64-gnu@1.2.12"];
    assert_eq!(linux.os.as_slice(), ["linux"]);
    assert_eq!(linux.cpu.as_slice(), ["x64"]);
    assert_eq!(linux.libc.as_slice(), ["glibc"]);

    let out = tempfile::NamedTempFile::new().unwrap();
    write_berry(out.path(), &graph, &manifest).unwrap();
    let written = std::fs::read_to_string(out.path()).unwrap();
    assert!(
        written.contains("  conditions: os=linux & cpu=x64 & libc=glibc\n"),
        "conditions must be written back:\n{written}"
    );
    assert!(
        written.contains(
            "  dependenciesMeta:\n    \"@rolldown/binding-darwin-arm64\":\n      optional: true\n"
        ),
        "optional edges must stay flagged in dependenciesMeta:\n{written}"
    );
    assert!(!written.contains("optionalDependencies:"), "{written}");
    let reparsed = parse(out.path(), &manifest).unwrap();
    assert_eq!(
        reparsed.packages["rolldown@1.2.12"].optional_dependencies,
        rolldown.optional_dependencies
    );
}

#[test]
fn berry_conditions_read_and_write_yarns_negation_and_groups() {
    use super::berry::parse_conditions;
    let (os, cpu, _) = parse_conditions("(os=darwin | os=linux) & cpu=arm64");
    assert_eq!(os.as_slice(), ["darwin", "linux"]);
    assert_eq!(cpu.as_slice(), ["arm64"]);
    // Yarn writes `os: ["!linux"]` as a prefix negation.
    let (os, ..) = parse_conditions("!os=linux");
    assert_eq!(os.as_slice(), ["!linux"]);
    // Yarn ORs a group, so one negation excludes just that value...
    let (os, ..) = parse_conditions("(!os=linux | os=darwin)");
    assert_eq!(os.as_slice(), ["!linux"]);
    // ...and a group that holds on every host is no constraint.
    for always in [
        "(!os=linux | !os=win32) & cpu=x64",
        "(!os=linux | os=linux)",
    ] {
        let (os, ..) = parse_conditions(always);
        assert!(os.is_empty(), "{always}: {os:?}");
    }

    let tmp = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(
        tmp.path(),
        r#"__metadata:
  version: 8
  cacheKey: 10c0

"not-linux@npm:1.0.0":
  version: 1.0.0
  resolution: "not-linux@npm:1.0.0"
  conditions: "!os=linux"
  languageName: node
  linkType: hard
"#,
    )
    .unwrap();
    let manifest = make_manifest(&[("not-linux", "1.0.0")], &[]);
    let graph = parse(tmp.path(), &manifest).unwrap();
    assert_eq!(graph.packages["not-linux@1.0.0"].os.as_slice(), ["!linux"]);
    let out = tempfile::NamedTempFile::new().unwrap();
    write_berry(out.path(), &graph, &manifest).unwrap();
    let written = std::fs::read_to_string(out.path()).unwrap();
    assert!(
        written.contains("  conditions: \"!os=linux\"\n"),
        "negated conditions must be written in yarn's quoted prefix form:\n{written}"
    );
}

#[test]
fn berry_writer_keeps_a_direct_alias_descriptor_beside_the_real_one() {
    // A fresh resolve of `root-choice: npm:is-odd@1.0.0` beside `is-odd:
    // 1.0.0` gives the importer an edge to an alias-keyed package; yarn
    // writes both descriptors on the one `is-odd` block.
    let pkg = |name: &str, alias_of: Option<&str>| LockedPackage {
        name: name.to_string(),
        version: "1.0.0".to_string(),
        dep_path: format!("{name}@1.0.0"),
        alias_of: alias_of.map(str::to_string),
        ..Default::default()
    };
    let direct = |name: &str| crate::DirectDep {
        name: name.to_string(),
        dep_path: format!("{name}@1.0.0"),
        dep_type: DepType::Production,
        specifier: None,
    };
    let graph = LockfileGraph {
        importers: BTreeMap::from([(
            ".".to_string(),
            vec![direct("is-odd"), direct("root-choice")],
        )]),
        packages: BTreeMap::from([
            ("is-odd@1.0.0".to_string(), pkg("is-odd", None)),
            (
                "root-choice@1.0.0".to_string(),
                pkg("root-choice", Some("is-odd")),
            ),
        ]),
        ..Default::default()
    };
    let manifest = make_manifest(
        &[("is-odd", "1.0.0"), ("root-choice", "npm:is-odd@1.0.0")],
        &[],
    );
    let out = tempfile::NamedTempFile::new().unwrap();
    write_berry(out.path(), &graph, &manifest).unwrap();
    let written = std::fs::read_to_string(out.path()).unwrap();
    assert!(
        written.contains("\"is-odd@npm:1.0.0, root-choice@npm:is-odd@1.0.0\":\n"),
        "both descriptors must head the is-odd block:\n{written}"
    );
    let reparsed = parse(out.path(), &manifest).unwrap();
    for name in ["is-odd", "root-choice"] {
        let dep = reparsed.importers["."]
            .iter()
            .find(|d| d.name == name)
            .unwrap_or_else(|| panic!("{name} must survive a readback:\n{written}"));
        assert_eq!(reparsed.packages[&dep.dep_path].registry_name(), "is-odd");
    }
}

#[test]
fn berry_reads_root_file_and_alias_dependencies_beside_each_other() {
    // Yarn 4.9.2's own lockfile: the `file:` block header carries
    // `::locator=…`, which the manifest range does not.
    let yarn_4 = r#"__metadata:
  version: 8
  cacheKey: 10c0

"al@workspace:.":
  version: 0.0.0-use.local
  resolution: "al@workspace:."
  dependencies:
    choice: "npm:is-odd@1.0.0"
    is-odd: "file:./local.tgz"
  languageName: unknown
  linkType: soft

"choice@npm:is-odd@1.0.0":
  version: 1.0.0
  resolution: "is-odd@npm:1.0.0"
  languageName: node
  linkType: hard

"is-odd@file:./local.tgz::locator=al%40workspace%3A.":
  version: 1.0.0
  resolution: "is-odd@file:./local.tgz#./local.tgz::hash=c88871&locator=al%40workspace%3A."
  languageName: node
  linkType: hard
"#;
    let yarn_3 = yarn_4.replace("#./local.tgz::hash=c88871&", "::");
    let manifest = make_manifest(
        &[
            ("choice", "npm:is-odd@1.0.0"),
            ("is-odd", "file:./local.tgz"),
        ],
        &[],
    );
    for lockfile in [yarn_4, &yarn_3] {
        let tmp = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(tmp.path(), lockfile).unwrap();
        let graph = parse(tmp.path(), &manifest).unwrap();
        let local = |name: &str| {
            let dep = graph.importers["."]
                .iter()
                .find(|d| d.name == name)
                .unwrap_or_else(|| panic!("{name} must be a root dependency"));
            graph.packages[&dep.dep_path].local_source.clone()
        };
        assert_eq!(local("choice"), None);
        assert_eq!(
            local("is-odd"),
            Some(LocalSource::Tarball(PathBuf::from("./local.tgz")))
        );
        // The direct alias gets its own alias-keyed package to install under.
        let choice = graph.importers["."]
            .iter()
            .find(|d| d.name == "choice")
            .unwrap();
        assert_eq!(choice.dep_path, "choice@1.0.0");
        assert_eq!(graph.packages["choice@1.0.0"].registry_name(), "is-odd");
    }
}

#[test]
fn berry_keeps_each_workspaces_own_file_dependency() {
    // Yarn 4.9.2's lockfile for a root and `packages/app` that each depend
    // on their own `file:./dep.tgz`: yarn reads each path from its workspace.
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    std::fs::write(
        root.join("package.json"),
        r#"{"name":"wsroot","private":true,"workspaces":["packages/*"],"dependencies":{"test-file":"file:./dep.tgz"}}"#,
    )
    .unwrap();
    std::fs::create_dir_all(root.join("packages/app")).unwrap();
    std::fs::write(
        root.join("packages/app/package.json"),
        r#"{"name":"app","version":"1.0.0","dependencies":{"test-file":"file:./dep.tgz"}}"#,
    )
    .unwrap();
    let lock_path = root.join("yarn.lock");
    std::fs::write(
        &lock_path,
        r#"__metadata:
  version: 8
  cacheKey: 10c0

"app@workspace:packages/app":
  version: 0.0.0-use.local
  resolution: "app@workspace:packages/app"
  dependencies:
    test-file: "file:./dep.tgz"
  languageName: unknown
  linkType: soft

"test-file@file:./dep.tgz::locator=app%40workspace%3Apackages%2Fapp":
  version: 1.0.0
  resolution: "test-file@file:./dep.tgz#./dep.tgz::hash=674ba4&locator=app%40workspace%3Apackages%2Fapp"
  languageName: node
  linkType: hard

"test-file@file:./dep.tgz::locator=wsroot%40workspace%3A.":
  version: 1.0.0
  resolution: "test-file@file:./dep.tgz#./dep.tgz::hash=717e91&locator=wsroot%40workspace%3A."
  languageName: node
  linkType: hard

"wsroot@workspace:.":
  version: 0.0.0-use.local
  resolution: "wsroot@workspace:."
  dependencies:
    test-file: "file:./dep.tgz"
  languageName: unknown
  linkType: soft
"#,
    )
    .unwrap();
    let manifest = aube_manifest::PackageJson::from_path(&root.join("package.json")).unwrap();
    let graph = parse(&lock_path, &manifest).unwrap();
    let tarball = |importer: &str| {
        let dep = graph.importers[importer]
            .iter()
            .find(|d| d.name == "test-file")
            .unwrap_or_else(|| panic!("{importer} must depend on test-file: {graph:#?}"));
        graph.packages[&dep.dep_path].local_source.clone()
    };
    assert_eq!(
        tarball("."),
        Some(LocalSource::Tarball(PathBuf::from("./dep.tgz")))
    );
    assert_eq!(
        tarball("packages/app"),
        Some(LocalSource::Tarball(PathBuf::from(
            "./packages/app/dep.tgz"
        )))
    );
}

#[test]
fn berry_reads_a_file_resolution_for_root_member_and_transitive_edges() {
    // Yarn 4.9.2's lockfile for root `resolutions` that redirect `leaf` and
    // `is-number` to `file:./replacement`: both blocks carry the root's
    // locator, but a member and `is-odd` reach them too.
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    std::fs::write(
        root.join("package.json"),
        r#"{"name":"wsroot","private":true,"workspaces":["packages/*"],"dependencies":{"leaf":"^1.0.0","is-odd":"3.0.1"},"resolutions":{"leaf":"file:./replacement","is-number":"file:./replacement"}}"#,
    )
    .unwrap();
    std::fs::create_dir_all(root.join("packages/app")).unwrap();
    std::fs::write(
        root.join("packages/app/package.json"),
        r#"{"name":"app","version":"1.0.0","dependencies":{"leaf":"^1.0.0"}}"#,
    )
    .unwrap();
    let lock_path = root.join("yarn.lock");
    std::fs::write(
        &lock_path,
        r#"__metadata:
  version: 8
  cacheKey: 10c0

"app@workspace:packages/app":
  version: 0.0.0-use.local
  resolution: "app@workspace:packages/app"
  dependencies:
    leaf: "npm:^1.0.0"
  languageName: unknown
  linkType: soft

"is-number@file:./replacement::locator=wsroot%40workspace%3A.":
  version: 1.0.0
  resolution: "is-number@file:./replacement#./replacement::hash=38d0df&locator=wsroot%40workspace%3A."
  languageName: node
  linkType: hard

"is-odd@npm:3.0.1":
  version: 3.0.1
  resolution: "is-odd@npm:3.0.1"
  dependencies:
    is-number: "npm:^6.0.0"
  languageName: node
  linkType: hard

"leaf@file:./replacement::locator=wsroot%40workspace%3A.":
  version: 1.0.0
  resolution: "leaf@file:./replacement#./replacement::hash=eb2872&locator=wsroot%40workspace%3A."
  languageName: node
  linkType: hard

"wsroot@workspace:.":
  version: 0.0.0-use.local
  resolution: "wsroot@workspace:."
  dependencies:
    is-odd: "npm:3.0.1"
    leaf: "npm:^1.0.0"
  languageName: unknown
  linkType: soft
"#,
    )
    .unwrap();
    let manifest = aube_manifest::PackageJson::from_path(&root.join("package.json")).unwrap();
    let graph = parse(&lock_path, &manifest).unwrap();
    let replacement = Some(LocalSource::Directory(PathBuf::from("./replacement")));
    for importer in [".", "packages/app"] {
        let dep = graph.importers[importer]
            .iter()
            .find(|d| d.name == "leaf")
            .unwrap_or_else(|| panic!("{importer} must depend on leaf: {graph:#?}"));
        assert_eq!(
            graph.packages[&dep.dep_path].local_source, replacement,
            "{importer}"
        );
    }
    let is_odd = &graph.packages["is-odd@3.0.1"];
    let edge = is_odd
        .dependencies
        .get("is-number")
        .unwrap_or_else(|| panic!("is-odd must keep its is-number edge: {is_odd:#?}"));
    let target = crate::resolve_dep_edge("is-number", edge, |k| graph.packages.contains_key(k))
        .unwrap_or_else(|| panic!("is-number edge {edge} must name a package"));
    assert_eq!(graph.packages[&target].local_source, replacement);
}

#[test]
fn berry_reads_a_nested_file_dependency_relative_to_its_parent() {
    // Yarn 4.9.2's lockfile for `parent: file:./parent`, whose own
    // `child: file:./child` is `./parent/child`, beside an unrelated
    // root-level `./child` yarn never reads.
    let tmp = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(
        tmp.path(),
        r#"__metadata:
  version: 8
  cacheKey: 10c0

"child@file:./child::locator=parent%40file%3A.%2Fparent%23.%2Fparent%3A%3Ahash%3D9783e1%26locator%3Dnroot%2540workspace%253A.":
  version: 1.0.0
  resolution: "child@file:./child#./child::hash=70f376&locator=parent%40file%3A.%2Fparent%23.%2Fparent%3A%3Ahash%3D9783e1%26locator%3Dnroot%2540workspace%253A."
  languageName: node
  linkType: hard

"nroot@workspace:.":
  version: 0.0.0-use.local
  resolution: "nroot@workspace:."
  dependencies:
    parent: "file:./parent"
  languageName: unknown
  linkType: soft

"parent@file:./parent::locator=nroot%40workspace%3A.":
  version: 1.0.0
  resolution: "parent@file:./parent#./parent::hash=9783e1&locator=nroot%40workspace%3A."
  dependencies:
    child: "file:./child"
  languageName: node
  linkType: hard
"#,
    )
    .unwrap();
    let manifest = make_manifest(&[("parent", "file:./parent")], &[]);
    let graph = parse(tmp.path(), &manifest).unwrap();
    let dep = &graph.importers["."][0];
    let parent = &graph.packages[&dep.dep_path];
    assert_eq!(
        parent.local_source,
        Some(LocalSource::Directory(PathBuf::from("./parent")))
    );
    let edge = parent
        .dependencies
        .get("child")
        .expect("parent must keep its child edge");
    let target = crate::resolve_dep_edge("child", edge, |k| graph.packages.contains_key(k))
        .unwrap_or_else(|| panic!("child edge {edge} must name a package"));
    assert_eq!(
        graph.packages[&target].local_source,
        Some(LocalSource::Directory(PathBuf::from("./parent/child")))
    );
}

#[test]
fn berry_reads_each_parents_own_bare_relative_child() {
    // Yarn 4.9.2's lockfile for two local parents that each declare
    // `child: ./child`, a bare path yarn binds as `file:./child` in each.
    let tmp = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(
        tmp.path(),
        r#"__metadata:
  version: 8
  cacheKey: 10c0

"broot@workspace:.":
  version: 0.0.0-use.local
  resolution: "broot@workspace:."
  dependencies:
    parent-a: "file:./parent-a"
    parent-b: "file:./parent-b"
  languageName: unknown
  linkType: soft

"child@file:./child::locator=parent-a%40file%3A.%2Fparent-a%23.%2Fparent-a%3A%3Ahash%3Dab5a81%26locator%3Dbroot%2540workspace%253A.":
  version: 1.0.0
  resolution: "child@file:./child#./child::hash=45f604&locator=parent-a%40file%3A.%2Fparent-a%23.%2Fparent-a%3A%3Ahash%3Dab5a81%26locator%3Dbroot%2540workspace%253A."
  languageName: node
  linkType: hard

"child@file:./child::locator=parent-b%40file%3A.%2Fparent-b%23.%2Fparent-b%3A%3Ahash%3D920e51%26locator%3Dbroot%2540workspace%253A.":
  version: 1.0.0
  resolution: "child@file:./child#./child::hash=f00c62&locator=parent-b%40file%3A.%2Fparent-b%23.%2Fparent-b%3A%3Ahash%3D920e51%26locator%3Dbroot%2540workspace%253A."
  languageName: node
  linkType: hard

"parent-a@file:./parent-a::locator=broot%40workspace%3A.":
  version: 1.0.0
  resolution: "parent-a@file:./parent-a#./parent-a::hash=ab5a81&locator=broot%40workspace%3A."
  dependencies:
    child: ./child
  languageName: node
  linkType: hard

"parent-b@file:./parent-b::locator=broot%40workspace%3A.":
  version: 1.0.0
  resolution: "parent-b@file:./parent-b#./parent-b::hash=920e51&locator=broot%40workspace%3A."
  dependencies:
    child: ./child
  languageName: node
  linkType: hard
"#,
    )
    .unwrap();
    let manifest = make_manifest(
        &[
            ("parent-a", "file:./parent-a"),
            ("parent-b", "file:./parent-b"),
        ],
        &[],
    );
    let graph = parse(tmp.path(), &manifest).unwrap();
    for parent_name in ["parent-a", "parent-b"] {
        let dep = graph.importers["."]
            .iter()
            .find(|d| d.name == parent_name)
            .unwrap();
        let parent = &graph.packages[&dep.dep_path];
        let edge = parent
            .dependencies
            .get("child")
            .unwrap_or_else(|| panic!("{parent_name} must keep its child edge"));
        let target = crate::resolve_dep_edge("child", edge, |k| graph.packages.contains_key(k))
            .unwrap_or_else(|| panic!("{parent_name}'s child edge {edge} must name a package"));
        assert_eq!(
            graph.packages[&target].local_source,
            Some(LocalSource::Directory(PathBuf::from(format!(
                "./{parent_name}/child"
            ))))
        );
    }
}

#[test]
fn berry_rebases_a_relative_path_without_climbing_past_a_root() {
    use super::berry::rebase_on_workspace;
    use std::path::Path;
    assert_eq!(
        rebase_on_workspace("packages/app", Path::new("../../shared/x.tgz")),
        PathBuf::from("./shared/x.tgz")
    );
    assert_eq!(
        rebase_on_workspace("packages", Path::new("../../outside")),
        PathBuf::from("./../outside")
    );
    assert_eq!(
        rebase_on_workspace("/abs/parent", Path::new("../../../child")),
        PathBuf::from("/child")
    );
}

#[test]
fn berry_prefers_a_file_resolution_over_the_declared_bare_path() {
    // Yarn 4.9.2's lockfile for a root `leaf: ./direct` that `resolutions`
    // replaces with `file:./replacement`, while `consumer/leaf` keeps
    // `file:./direct`: yarn installs the replacement at the root.
    let tmp = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(
        tmp.path(),
        r#"__metadata:
  version: 8
  cacheKey: 10c0

"consumer@file:./consumer::locator=rroot%40workspace%3A.":
  version: 1.0.0
  resolution: "consumer@file:./consumer#./consumer::hash=d959f4&locator=rroot%40workspace%3A."
  dependencies:
    leaf: "file:./direct"
  languageName: node
  linkType: hard

"leaf@file:./direct::locator=rroot%40workspace%3A.":
  version: 1.0.0
  resolution: "leaf@file:./direct#./direct::hash=375bb7&locator=rroot%40workspace%3A."
  languageName: node
  linkType: hard

"leaf@file:./replacement::locator=rroot%40workspace%3A.":
  version: 1.0.0
  resolution: "leaf@file:./replacement#./replacement::hash=eb2872&locator=rroot%40workspace%3A."
  languageName: node
  linkType: hard

"rroot@workspace:.":
  version: 0.0.0-use.local
  resolution: "rroot@workspace:."
  dependencies:
    consumer: "file:./consumer"
    leaf: ./direct
  languageName: unknown
  linkType: soft
"#,
    )
    .unwrap();
    let mut manifest = make_manifest(
        &[("leaf", "./direct"), ("consumer", "file:./consumer")],
        &[],
    );
    manifest.extra.insert(
        "resolutions".to_string(),
        serde_json::json!({ "consumer/leaf": "file:./direct", "leaf": "file:./replacement" }),
    );
    let graph = parse(tmp.path(), &manifest).unwrap();
    let source = |dep_path: &str| graph.packages[dep_path].local_source.clone();
    let root_leaf = graph.importers["."]
        .iter()
        .find(|d| d.name == "leaf")
        .unwrap();
    assert_eq!(
        source(&root_leaf.dep_path),
        Some(LocalSource::Directory(PathBuf::from("./replacement")))
    );
    let consumer = graph.importers["."]
        .iter()
        .find(|d| d.name == "consumer")
        .unwrap();
    let edge = &graph.packages[&consumer.dep_path].dependencies["leaf"];
    let target = crate::resolve_dep_edge("leaf", edge, |k| graph.packages.contains_key(k)).unwrap();
    assert_eq!(
        source(&target),
        Some(LocalSource::Directory(PathBuf::from("./direct")))
    );
}

#[test]
fn berry_yarn_resolution_takes_the_first_rule_that_applies_to_the_declarer() {
    use super::berry::yarn_resolution;
    let rules: Vec<(String, String)> = [
        ("**/leaf", "file:./glob"),
        ("rroot/leaf", "file:./direct"),
        ("lib@1.0.0/leaf", "file:./pinned"),
        ("consumer/leaf", "file:./replacement"),
        ("leaf", "file:./replacement"),
        ("@s/parent/@s/dep", "2.0.0"),
        ("lodash@^4.0.0", "4.17.21"),
        ("bare", "./replacement"),
        ("drive", "C:/replacement"),
    ]
    .iter()
    .map(|(k, v)| (k.to_string(), v.to_string()))
    .collect();
    let get = |from, name, range| yarn_resolution(&rules, from, name, range).map(|(_, to)| to);
    let root = Some(("rroot", "workspace:."));
    assert_eq!(
        get(root, "leaf", "./direct").as_deref(),
        Some("file:./direct")
    );
    assert_eq!(
        get(Some(("consumer", "file:./consumer")), "leaf", "^1.0.0").as_deref(),
        Some("file:./replacement")
    );
    // A version-qualified parent matches only that version of it.
    assert_eq!(
        get(Some(("lib", "npm:1.0.0")), "leaf", "^1.0.0").as_deref(),
        Some("file:./pinned")
    );
    assert_eq!(
        get(Some(("lib", "npm:2.0.0")), "leaf", "^1.0.0").as_deref(),
        Some("file:./replacement")
    );
    // `npm:` is the default protocol, never one to strip from another.
    assert_eq!(
        get(Some(("lib", "npm:1.0.0")), "leaf", "npm:^1.0.0").as_deref(),
        Some("file:./pinned")
    );
    assert_eq!(
        get(Some(("@s/parent", "npm:1.0.0")), "@s/dep", "^1.0.0").as_deref(),
        Some("2.0.0")
    );
    assert_eq!(
        get(Some(("@s/other", "npm:1.0.0")), "@s/dep", "^1.0.0"),
        None
    );
    assert_eq!(
        get(None, "lodash", "npm:^4.0.0").as_deref(),
        Some("4.17.21")
    );
    assert_eq!(get(None, "lodash", "^3.0.0"), None);
    // Yarn locks a bare path under `file:`.
    for (name, path) in [("bare", "./replacement"), ("drive", "C:/replacement")] {
        assert_eq!(get(None, name, "^1.0.0"), Some(format!("file:{path}")));
    }
    // An explicit `npm:` range is compared whole, comparators and all.
    let rules = vec![(
        "rroot/leaf@>=1.0.0 <2.0.0".to_string(),
        "file:./direct".to_string(),
    )];
    assert_eq!(
        yarn_resolution(&rules, root, "leaf", "npm:>=1.0.0 <2.0.0"),
        Some(("rroot/leaf@>=1.0.0 <2.0.0", "file:./direct".to_string()))
    );
}

#[test]
fn berry_honors_a_parent_scoped_resolution_for_the_root() {
    // Yarn 4.9.2's lockfile where `rroot/leaf` precedes a bare `leaf` rule:
    // yarn installs `./direct` at the root and `./replacement` in consumer.
    let tmp = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(
        tmp.path(),
        r#"__metadata:
  version: 8
  cacheKey: 10c0

"consumer@file:./consumer::locator=rroot%40workspace%3A.":
  version: 1.0.0
  resolution: "consumer@file:./consumer#./consumer::hash=f78707&locator=rroot%40workspace%3A."
  dependencies:
    leaf: "file:./replacement"
  languageName: node
  linkType: hard

"leaf@file:./direct::locator=rroot%40workspace%3A.":
  version: 1.0.0
  resolution: "leaf@file:./direct#./direct::hash=375bb7&locator=rroot%40workspace%3A."
  languageName: node
  linkType: hard

"leaf@file:./replacement::locator=rroot%40workspace%3A.":
  version: 1.0.0
  resolution: "leaf@file:./replacement#./replacement::hash=eb2872&locator=rroot%40workspace%3A."
  languageName: node
  linkType: hard

"rroot@workspace:.":
  version: 0.0.0-use.local
  resolution: "rroot@workspace:."
  dependencies:
    consumer: "file:./consumer"
    leaf: ./direct
  languageName: unknown
  linkType: soft
"#,
    )
    .unwrap();
    let mut manifest = make_manifest(
        &[("leaf", "./direct"), ("consumer", "file:./consumer")],
        &[],
    );
    manifest.name = Some("rroot".to_string());
    manifest.extra.insert(
        "resolutions".to_string(),
        serde_json::json!({
            "rroot/leaf": "file:./direct",
            "consumer/leaf": "file:./replacement",
            "leaf": "file:./replacement"
        }),
    );
    let graph = parse(tmp.path(), &manifest).unwrap();
    let source = |dep_path: &str| graph.packages[dep_path].local_source.clone();
    let root_leaf = graph.importers["."]
        .iter()
        .find(|d| d.name == "leaf")
        .unwrap();
    assert_eq!(
        source(&root_leaf.dep_path),
        Some(LocalSource::Directory(PathBuf::from("./direct")))
    );
    let consumer = graph.importers["."]
        .iter()
        .find(|d| d.name == "consumer")
        .unwrap();
    let edge = &graph.packages[&consumer.dep_path].dependencies["leaf"];
    let target = crate::resolve_dep_edge("leaf", edge, |k| graph.packages.contains_key(k)).unwrap();
    assert_eq!(
        source(&target),
        Some(LocalSource::Directory(PathBuf::from("./replacement")))
    );
}

#[test]
fn berry_skips_resolutions_that_do_not_apply_to_the_root_workspace() {
    // Yarn 4.9.2 writes this lockfile for both rule sets: a version-qualified
    // parent never matches a workspace, whose reference is `workspace:.`,
    // and yarn ignores a `**/` rule with a warning. Either way the bare
    // `leaf` rule gives the root `./replacement`; consumer keeps `./direct`.
    let tmp = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(
        tmp.path(),
        r#"__metadata:
  version: 8
  cacheKey: 10c0

"consumer@file:./consumer::locator=rroot%40workspace%3A.":
  version: 1.0.0
  resolution: "consumer@file:./consumer#./consumer::hash=472864&locator=rroot%40workspace%3A."
  dependencies:
    leaf: "file:./direct"
  languageName: node
  linkType: hard

"leaf@file:./direct::locator=rroot%40workspace%3A.":
  version: 1.0.0
  resolution: "leaf@file:./direct#./direct::hash=375bb7&locator=rroot%40workspace%3A."
  languageName: node
  linkType: hard

"leaf@file:./replacement::locator=rroot%40workspace%3A.":
  version: 1.0.0
  resolution: "leaf@file:./replacement#./replacement::hash=eb2872&locator=rroot%40workspace%3A."
  languageName: node
  linkType: hard

"rroot@workspace:.":
  version: 0.0.0-use.local
  resolution: "rroot@workspace:."
  dependencies:
    consumer: "file:./consumer"
    leaf: ./direct
  languageName: unknown
  linkType: soft
"#,
    )
    .unwrap();
    for skipped in [
        "rroot@npm:1.0.0/leaf",
        "rroot@npm:workspace:./leaf",
        "**/leaf",
    ] {
        let mut manifest = make_manifest(
            &[("leaf", "./direct"), ("consumer", "file:./consumer")],
            &[],
        );
        manifest.name = Some("rroot".to_string());
        manifest.version = Some("1.0.0".to_string());
        let mut resolutions = serde_json::Map::new();
        for (rule, reference) in [
            (skipped, "file:./direct"),
            ("consumer/leaf", "file:./direct"),
            ("leaf", "file:./replacement"),
        ] {
            resolutions.insert(rule.to_string(), reference.into());
        }
        manifest
            .extra
            .insert("resolutions".to_string(), resolutions.into());
        let graph = parse(tmp.path(), &manifest).unwrap();
        let source = |dep_path: &str| graph.packages[dep_path].local_source.clone();
        let direct = |name: &str| {
            graph.importers["."]
                .iter()
                .find(|d| d.name == name)
                .unwrap()
                .dep_path
                .clone()
        };
        assert_eq!(
            source(&direct("leaf")),
            Some(LocalSource::Directory(PathBuf::from("./replacement"))),
            "{skipped}"
        );
        let edge = &graph.packages[&direct("consumer")].dependencies["leaf"];
        let target =
            crate::resolve_dep_edge("leaf", edge, |k| graph.packages.contains_key(k)).unwrap();
        assert_eq!(
            source(&target),
            Some(LocalSource::Directory(PathBuf::from("./direct"))),
            "{skipped}"
        );
    }
}

#[test]
fn berry_writer_keeps_an_alias_apart_from_a_same_version_local_package() {
    // A fresh resolve of `choice: npm:is-odd@1.0.0` beside `is-odd:
    // file:./local.tgz`, both 1.0.0: the alias must keep its own registry
    // block rather than fold into the local tarball's.
    let alias = LockedPackage {
        name: "choice".to_string(),
        version: "1.0.0".to_string(),
        dep_path: "choice@1.0.0".to_string(),
        alias_of: Some("is-odd".to_string()),
        ..Default::default()
    };
    let source = LocalSource::Tarball(PathBuf::from("./local.tgz"));
    let local = LockedPackage {
        name: "is-odd".to_string(),
        version: "1.0.0".to_string(),
        dep_path: source.dep_path("is-odd"),
        local_source: Some(source),
        ..Default::default()
    };
    let direct = |name: &str, dep_path: &str| crate::DirectDep {
        name: name.to_string(),
        dep_path: dep_path.to_string(),
        dep_type: DepType::Production,
        specifier: None,
    };
    let graph = LockfileGraph {
        importers: BTreeMap::from([(
            ".".to_string(),
            vec![
                direct("choice", &alias.dep_path),
                direct("is-odd", &local.dep_path),
            ],
        )]),
        packages: BTreeMap::from([
            (alias.dep_path.clone(), alias.clone()),
            (local.dep_path.clone(), local.clone()),
        ]),
        ..Default::default()
    };
    let manifest = make_manifest(
        &[
            ("choice", "npm:is-odd@1.0.0"),
            ("is-odd", "file:./local.tgz"),
        ],
        &[],
    );
    let out = tempfile::NamedTempFile::new().unwrap();
    write_berry(out.path(), &graph, &manifest).unwrap();
    let written = std::fs::read_to_string(out.path()).unwrap();
    assert!(
        written.contains(
            "\"choice@npm:is-odd@1.0.0\":\n  version: 1.0.0\n  resolution: \"is-odd@npm:1.0.0\"\n"
        ),
        "the alias must keep a registry block:\n{written}"
    );
    let reparsed = parse(out.path(), &manifest).unwrap();
    let dep = reparsed.importers["."]
        .iter()
        .find(|d| d.name == "choice")
        .unwrap_or_else(|| panic!("choice must survive a readback:\n{written}"));
    assert_eq!(
        reparsed.packages[&dep.dep_path].local_source, None,
        "{written}"
    );
}

#[test]
fn berry_npm_alias_edge_reaches_the_aliased_package() {
    // `@isaacs/cliui` depends on both `string-width@^5.1.2` and
    // `string-width-cjs: npm:string-width@^4.2.0`; yarn merges the alias
    // descriptor into the real package's block.
    let tmp = tempfile::NamedTempFile::new().unwrap();
    let content = r#"__metadata:
  version: 8
  cacheKey: 10c0

"@isaacs/cliui@npm:8.0.2":
  version: 8.0.2
  resolution: "@isaacs/cliui@npm:8.0.2"
  dependencies:
    string-width: "npm:^5.1.2"
    string-width-cjs: "npm:string-width@^4.2.0"
  languageName: node
  linkType: hard

"string-width-cjs@npm:string-width@^4.2.0, string-width@npm:^4.1.0":
  version: 4.2.3
  resolution: "string-width@npm:4.2.3"
  languageName: node
  linkType: hard

"string-width@npm:^5.1.2":
  version: 5.1.2
  resolution: "string-width@npm:5.1.2"
  languageName: node
  linkType: hard
"#;
    std::fs::write(tmp.path(), content).unwrap();
    let manifest = make_manifest(&[("@isaacs/cliui", "8.0.2")], &[]);
    let graph = parse(tmp.path(), &manifest).unwrap();

    let cliui = &graph.packages["@isaacs/cliui@8.0.2"];
    assert_eq!(
        cliui.dependencies.get("string-width").map(String::as_str),
        Some("5.1.2")
    );
    assert_eq!(
        cliui
            .dependencies
            .get("string-width-cjs")
            .map(String::as_str),
        Some("4.2.3")
    );
    let alias = &graph.packages["string-width-cjs@4.2.3"];
    assert_eq!(alias.name, "string-width-cjs");
    assert_eq!(alias.registry_name(), "string-width");
    assert_eq!(alias.version, "4.2.3");

    let out = tempfile::NamedTempFile::new().unwrap();
    write_berry(out.path(), &graph, &manifest).unwrap();
    let written = std::fs::read_to_string(out.path()).unwrap();
    assert!(
        !written.contains("resolution: \"string-width-cjs@"),
        "the alias must not get a block of its own:\n{written}"
    );
    let reparsed = parse(out.path(), &manifest).unwrap();
    assert_eq!(
        reparsed.packages["@isaacs/cliui@8.0.2"]
            .dependencies
            .get("string-width-cjs")
            .map(String::as_str),
        Some("4.2.3"),
        "the alias edge must survive a round trip:\n{written}"
    );
}

#[test]
fn test_parse_berry_simple() {
    let tmp = tempfile::NamedTempFile::new().unwrap();
    let content = r#"# This file is generated by running "yarn install" inside your project.
# Manual changes might be lost - proceed with caution!

__metadata:
  version: 8
  cacheKey: 10c0

"foo@npm:^1.0.0":
  version: 1.2.3
  resolution: "foo@npm:1.2.3"
  dependencies:
    bar: "npm:^2.0.0"
  checksum: 10c0/abcdef
  languageName: node
  linkType: hard

"bar@npm:^2.0.0":
  version: 2.5.0
  resolution: "bar@npm:2.5.0"
  checksum: 10c0/123456
  languageName: node
  linkType: hard
"#;
    std::fs::write(tmp.path(), content).unwrap();
    let manifest = make_manifest(&[("foo", "^1.0.0")], &[]);
    let graph = parse(tmp.path(), &manifest).unwrap();

    assert_eq!(graph.packages.len(), 2);
    let foo = &graph.packages["foo@1.2.3"];
    assert_eq!(foo.version, "1.2.3");
    assert_eq!(foo.yarn_checksum.as_deref(), Some("10c0/abcdef"));
    assert_eq!(
        foo.dependencies.get("bar").map(String::as_str),
        Some("2.5.0")
    );

    let root = graph.importers.get(".").unwrap();
    assert_eq!(root.len(), 1);
    assert_eq!(root[0].name, "foo");
    assert_eq!(root[0].dep_path, "foo@1.2.3");
}

#[test]
fn test_parse_berry_patch_protocol() {
    let tmp = tempfile::NamedTempFile::new().unwrap();
    let content = r#"__metadata:
  version: 8
  cacheKey: 10c0

"is-number@patch:is-number@npm%3A7.0.0#./.yarn/patches/is-number.patch::version=7.0.0&hash=abc123":
  version: 7.0.0
  resolution: "is-number@patch:is-number@npm%3A7.0.0#./.yarn/patches/is-number.patch::version=7.0.0&hash=abc123"
  checksum: 10c0/patched
  languageName: node
  linkType: hard
"#;
    std::fs::write(tmp.path(), content).unwrap();
    let manifest = make_manifest(
        &[(
            "is-number",
            "patch:is-number@npm%3A7.0.0#./.yarn/patches/is-number.patch::version=7.0.0&hash=abc123",
        )],
        &[],
    );
    let graph = parse(tmp.path(), &manifest).unwrap();

    assert!(graph.packages.contains_key("is-number@7.0.0"));
    assert_eq!(
        graph
            .patched_dependencies
            .get("is-number@7.0.0")
            .map(String::as_str),
        Some(".yarn/patches/is-number.patch")
    );
    assert_eq!(graph.importers["."][0].dep_path, "is-number@7.0.0");
}

/// `patch:` has the resolution of the package that Yarn patched within it, which says
/// what that package is and where it comes from.
#[test]
fn a_berry_patch_is_of_the_package_its_resolution_has_within() {
    let git = "https://git.example.com/foo.git";
    let commit = "0123456789012345678901234567890123456789";
    let cloned =
        format!("patch:foo@https%3A//git.example.com/foo.git%23commit={commit}#~/fix.patch");
    // The range in package.json, the resolution, and the workspace that declares it.
    for (range, resolution, declared_in, name, source, patch) in [
        // Yarn takes the archive's path from the root, and the patch's from the workspace.
        (
            "patch:foo@file%3A./foo.tgz#./fix.patch",
            "patch:foo@file%3A./foo.tgz%23./foo.tgz%3A%3Ahash=1a2b3c&locator=root%2540workspace%253A.#./fix.patch",
            "a%40workspace%3Apackages%2Fa",
            "foo",
            "file:./foo.tgz".to_string(),
            "packages/a/fix.patch",
        ),
        // As Yarn 3 has it.
        (
            "patch:foo@file%3A./foo.tgz#./fix.patch",
            "patch:foo@file%3A./foo.tgz%3A%3Alocator=root%2540workspace%253A.#./fix.patch",
            "root%40workspace%3A.",
            "foo",
            "file:./foo.tgz".to_string(),
            "fix.patch",
        ),
        (
            "patch:foo@https%3A//example.com/foo.tgz#~/fix.patch",
            "patch:foo@https%3A//example.com/foo.tgz#~/fix.patch",
            "",
            "foo",
            "https://example.com/foo.tgz".to_string(),
            "fix.patch",
        ),
        (
            cloned.as_str(),
            cloned.as_str(),
            "",
            "foo",
            format!("{git}#{commit}"),
            "fix.patch",
        ),
        // Yarn puts a patch of its own on some packages, around the project's.
        (
            "patch:foo@patch%3Afoo@https%253A//example.com/foo.tgz%23~/fix.patch#optional!builtin<compat/foo>",
            "patch:foo@patch%3Afoo@https%253A//example.com/foo.tgz%23~/fix.patch%3A%3Aversion=1.0.0&hash=1a2b3c#optional!builtin<compat/foo>",
            "",
            "foo",
            "https://example.com/foo.tgz".to_string(),
            "fix.patch",
        ),
        // An alias has the name of the package within.
        (
            "patch:foo@npm%3Abar@1.0.0#~/fix.patch",
            "patch:bar@npm%3A1.0.0#~/fix.patch",
            "",
            "bar",
            String::new(),
            "fix.patch",
        ),
        (
            "patch:foo@npm%3A1.0.0#~/fix.patch",
            "patch:foo@npm%3A1.0.0#~/fix.patch",
            "",
            "foo",
            String::new(),
            "fix.patch",
        ),
    ] {
        let (header, locator) = match declared_in {
            "" => (range.to_string(), String::new()),
            _ => (
                format!("{range}::locator={declared_in}"),
                format!("&locator={declared_in}"),
            ),
        };
        let content = format!(
            "__metadata:\n  version: 8\n  cacheKey: 10c0\n\n\"foo@{header}\":\n  version: 1.0.0\n  resolution: \"foo@{resolution}::version=1.0.0&hash=4d5e6f{locator}\"\n  languageName: node\n  linkType: hard\n"
        );
        let file = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(file.path(), content).unwrap();
        let manifest = make_manifest(&[("foo", range)], &[]);
        let graph = parse(file.path(), &manifest).unwrap();
        let pkg = &graph.packages[&graph.importers["."][0].dep_path];
        let read = pkg.local_source.as_ref().map(LocalSource::specifier);
        let read = (pkg.registry_name(), read.unwrap_or_default());
        assert_eq!(read, (name, source), "{resolution}");
        let patches = BTreeMap::from([(format!("{name}@1.0.0"), patch.to_string())]);
        assert_eq!(graph.patched_dependencies, patches, "{resolution}");
    }
}

/// Berry's builtin-compat patch protocol carries a `<qualifier>!` prefix
/// before `builtin<...>` (e.g. `optional!builtin<compat/resolve>`) — the
/// form yarn emits for resolve/typescript via eslint-plugin-import &c.
/// The `!`-qualified target must be recognized as a builtin (not a real
/// patch file path), so the package installs from its companion npm
/// block instead of failing with "failed to read patch file".
#[test]
fn test_parse_berry_qualified_builtin_patch_resolves_from_npm_block() {
    let tmp = tempfile::NamedTempFile::new().unwrap();
    let content = r#"__metadata:
  version: 8
  cacheKey: 10c0

"resolve@npm:1.22.8, resolve@npm:^1.22.0":
  version: 1.22.8
  resolution: "resolve@npm:1.22.8"
  checksum: 10c0/realnpm
  languageName: node
  linkType: hard

"resolve@patch:resolve@npm%3A1.22.8#optional!builtin<compat/resolve>, resolve@patch:resolve@npm%3A^1.22.0#optional!builtin<compat/resolve>":
  version: 1.22.8
  resolution: "resolve@patch:resolve@npm%3A1.22.8#optional!builtin<compat/resolve>::version=1.22.8&hash=c3c19d"
  checksum: 10c0/patched
  languageName: node
  linkType: hard
"#;
    std::fs::write(tmp.path(), content).unwrap();
    let manifest = make_manifest(&[("resolve", "^1.22.0")], &[]);
    let graph = parse(tmp.path(), &manifest).unwrap();

    // The npm package is present; the builtin-compat patch produced no
    // bogus patched_dependencies entry (which would make the install try
    // to read `optional!builtin<compat/resolve>` as a file).
    assert!(graph.packages.contains_key("resolve@1.22.8"));
    assert!(graph.patched_dependencies.is_empty());
    assert_eq!(graph.importers["."][0].dep_path, "resolve@1.22.8");
}

#[test]
fn test_parse_berry_skips_builtin_patch_protocol() {
    let tmp = tempfile::NamedTempFile::new().unwrap();
    let content = r#"__metadata:
  version: 8
  cacheKey: 10c0

"glob@patch:glob@npm%3A8.1.0#builtin<compat/glob>":
  version: 8.1.0
  resolution: "glob@patch:glob@npm%3A8.1.0#builtin<compat/glob>"
  checksum: 10c0/patched
  languageName: node
  linkType: hard
"#;
    std::fs::write(tmp.path(), content).unwrap();
    let manifest = make_manifest(&[("glob", "^8.1.0")], &[]);
    let graph = parse(tmp.path(), &manifest).unwrap();

    assert!(graph.packages.is_empty());
    assert!(graph.patched_dependencies.is_empty());
    assert!(graph.importers["."].is_empty());
}

/// `optional!builtin<…>` is the canonical compat-patch spelling in real
/// yarn 4 lockfiles; it must be skipped like a bare `builtin<…>`.
#[test]
fn test_parse_berry_skips_optional_builtin_patch_protocol() {
    let tmp = tempfile::NamedTempFile::new().unwrap();
    let content = r#"__metadata:
  version: 8
  cacheKey: 10c0

"fsevents@patch:fsevents@npm%3A2.3.2#optional!builtin<compat/fsevents>::version=2.3.2&hash=df0bf1":
  version: 2.3.2
  resolution: "fsevents@patch:fsevents@npm%3A2.3.2#optional!builtin<compat/fsevents>::version=2.3.2&hash=df0bf1"
  checksum: 10c0/patched
  languageName: node
  linkType: hard
"#;
    std::fs::write(tmp.path(), content).unwrap();
    let manifest = make_manifest(&[("fsevents", "^2.3.2")], &[]);
    let graph = parse(tmp.path(), &manifest).unwrap();

    assert!(graph.packages.is_empty());
    assert!(graph.patched_dependencies.is_empty());
    assert!(graph.importers["."].is_empty());
}

/// A `&`-joined selector can mix a real project patch with a builtin
/// compat patch; keep the real file, ignore the builtin segment.
#[test]
fn test_parse_berry_composed_patch_keeps_real_file() {
    let tmp = tempfile::NamedTempFile::new().unwrap();
    let content = r#"__metadata:
  version: 8
  cacheKey: 10c0

"foo@patch:foo@npm%3A1.0.0#./.yarn/patches/foo.patch&optional!builtin<compat/foo>::version=1.0.0&hash=abc123":
  version: 1.0.0
  resolution: "foo@patch:foo@npm%3A1.0.0#./.yarn/patches/foo.patch&optional!builtin<compat/foo>::version=1.0.0&hash=abc123"
  checksum: 10c0/patched
  languageName: node
  linkType: hard
"#;
    std::fs::write(tmp.path(), content).unwrap();
    let manifest = make_manifest(&[("foo", "^1.0.0")], &[]);
    let graph = parse(tmp.path(), &manifest).unwrap();

    assert!(graph.packages.contains_key("foo@1.0.0"));
    assert_eq!(
        graph
            .patched_dependencies
            .get("foo@1.0.0")
            .map(String::as_str),
        Some(".yarn/patches/foo.patch")
    );
}

/// Composed selectors are order-independent: builtin segment first, real patch still kept.
#[test]
fn test_parse_berry_composed_patch_builtin_first_keeps_real_file() {
    let tmp = tempfile::NamedTempFile::new().unwrap();
    let content = r#"__metadata:
  version: 8
  cacheKey: 10c0

"foo@patch:foo@npm%3A1.0.0#optional!builtin<compat/foo>&./.yarn/patches/foo.patch::version=1.0.0&hash=abc123":
  version: 1.0.0
  resolution: "foo@patch:foo@npm%3A1.0.0#optional!builtin<compat/foo>&./.yarn/patches/foo.patch::version=1.0.0&hash=abc123"
  checksum: 10c0/patched
  languageName: node
  linkType: hard
"#;
    std::fs::write(tmp.path(), content).unwrap();
    let manifest = make_manifest(&[("foo", "^1.0.0")], &[]);
    let graph = parse(tmp.path(), &manifest).unwrap();

    assert!(graph.packages.contains_key("foo@1.0.0"));
    assert_eq!(
        graph
            .patched_dependencies
            .get("foo@1.0.0")
            .map(String::as_str),
        Some(".yarn/patches/foo.patch")
    );
}

/// Yarn applies several files of one `patch:`, and patches a patched package, which it locks as
/// a package of its own. Two workspaces can each have other patches, but a version has one copy.
#[test]
fn a_package_can_have_several_berry_patches() {
    let one =
        "patch:foo@npm%3A1.0.0#./one.patch::version=1.0.0&hash=1a2b3c&locator=root%40workspace%3A.";
    let two = "patch:foo@npm%3A1.0.0#./two.patch::locator=a%40workspace%3Apackages%2Fa";
    let both = "patch:foo@npm%3A1.0.0#~/one.patch&~/packages/a/two.patch";
    let twice = "patch:foo@patch%3Afoo@npm%253A1.0.0%23./one.patch%3A%3Aversion=1.0.0&hash=1a2b3c%26locator=root%2540workspace%253A.#~/packages/a/two.patch";
    let read = |blocks: &[&str]| {
        let mut content = String::from("__metadata:\n  version: 8\n  cacheKey: 10c0\n");
        for spec in blocks {
            content.push_str(&format!(
                "\n\"foo@{spec}\":\n  version: 1.0.0\n  resolution: \"foo@{spec}\"\n  languageName: node\n  linkType: hard\n"
            ));
        }
        let file = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(file.path(), content).unwrap();
        parse(file.path(), &make_manifest(&[], &[])).map_err(|error| error.to_string())
    };
    for blocks in [
        &[both][..],
        &["npm:1.0.0", one, twice],
        &[twice, one, "npm:1.0.0"],
    ] {
        let graph = read(blocks).unwrap();
        assert_eq!(
            graph.patched_dependencies,
            [("foo@1.0.0".to_string(), "one.patch".to_string())].into(),
            "{blocks:?}"
        );
        assert_eq!(
            graph.stacked_patches,
            [(
                "foo@1.0.0".to_string(),
                vec!["packages/a/two.patch".to_string()]
            )]
            .into(),
            "{blocks:?}"
        );
    }
    let error = read(&[one, two]).unwrap_err();
    let expected =
        "`foo@1.0.0` is patched in two ways, with `one.patch` and with `packages/a/two.patch`";
    assert!(error.contains(expected), "{error}");
}

/// Yarn writes project-root-relative patch paths with a `~/` prefix
/// (the default form, e.g. `#~/.yarn/patches/foo.patch`). The `~/` must
/// be stripped or the materializer looks for a literal `~` dir and fails.
#[test]
fn test_parse_berry_patch_protocol_project_root_tilde() {
    let tmp = tempfile::NamedTempFile::new().unwrap();
    let content = r#"__metadata:
  version: 8
  cacheKey: 10c0

"ink@patch:ink@npm%3A3.2.0#~/.yarn/patches/ink-npm-3.2.0-2f1df5b094.patch":
  version: 3.2.0
  resolution: "ink@patch:ink@npm%3A3.2.0#~/.yarn/patches/ink-npm-3.2.0-2f1df5b094.patch::version=3.2.0&hash=b7953f"
  checksum: 10c0/patched
  languageName: node
  linkType: hard
"#;
    std::fs::write(tmp.path(), content).unwrap();
    let manifest = make_manifest(&[("ink", "^3.2.0")], &[]);
    let graph = parse(tmp.path(), &manifest).unwrap();

    assert!(graph.packages.contains_key("ink@3.2.0"));
    // The `~/` project-root prefix is stripped (Yarn `onProject`), so the
    // path resolves against the project root just like a `./` path.
    assert_eq!(
        graph
            .patched_dependencies
            .get("ink@3.2.0")
            .map(String::as_str),
        Some(".yarn/patches/ink-npm-3.2.0-2f1df5b094.patch")
    );
}

/// Builtin compat patches coexist with the plain `name@npm:…` block, and
/// transitive consumers reference the npm spec — skipping the builtin
/// patch must leave that edge resolving cleanly, never strand the package.
#[test]
fn test_parse_berry_builtin_skip_keeps_transitive_npm_edge() {
    let tmp = tempfile::NamedTempFile::new().unwrap();
    let content = r#"__metadata:
  version: 8
  cacheKey: 10c0

"consumer@npm:^1.0.0":
  version: 1.0.0
  resolution: "consumer@npm:1.0.0"
  dependencies:
    resolve: "npm:^1.20.0"
  checksum: 10c0/consumer
  languageName: node
  linkType: hard

"resolve@npm:1.22.2, resolve@npm:^1.20.0":
  version: 1.22.2
  resolution: "resolve@npm:1.22.2"
  checksum: 10c0/resolvereal
  languageName: node
  linkType: hard

"resolve@patch:resolve@npm%3A1.22.2#optional!builtin<compat/resolve>, resolve@patch:resolve@npm%3A^1.20.0#optional!builtin<compat/resolve>":
  version: 1.22.2
  resolution: "resolve@patch:resolve@npm%3A1.22.2#optional!builtin<compat/resolve>::version=1.22.2&hash=c3c19d"
  checksum: 10c0/resolvepatched
  languageName: node
  linkType: hard
"#;
    std::fs::write(tmp.path(), content).unwrap();
    let manifest = make_manifest(&[("consumer", "^1.0.0")], &[]);
    let graph = parse(tmp.path(), &manifest).unwrap();

    // The builtin patch block is skipped: no bogus patch entry, only the
    // consumer and the real npm resolve survive.
    assert!(graph.patched_dependencies.is_empty());
    assert_eq!(graph.packages.len(), 2);
    assert!(graph.packages.contains_key("consumer@1.0.0"));
    assert!(graph.packages.contains_key("resolve@1.22.2"));

    // The transitive edge still resolves to the real npm package — the
    // skip didn't strand it.
    assert_eq!(
        graph.packages["consumer@1.0.0"]
            .dependencies
            .get("resolve")
            .map(String::as_str),
        Some("1.22.2")
    );
}

/// The compat-builtin skip must be identical across every
/// `__metadata.version` and every spelling Yarn has emitted:
///   `builtin<…>`           yarn 2.x      (pre-flag)
///   `~builtin<…>`          yarn 3.0–3.6  (leading-`~` optional flag)
///   `optional!builtin<…>`  yarn 4.0+     (`!`-delimited flag)
#[test]
fn test_parse_berry_builtin_skip_is_meta_version_independent() {
    for v in [3u64, 6, 8] {
        for sel in [
            "builtin<compat/fsevents>",
            "~builtin<compat/fsevents>",
            "optional!builtin<compat/fsevents>",
        ] {
            let res =
                format!("fsevents@patch:fsevents@npm%3A2.3.2#{sel}::version=2.3.2&hash=df0bf1");
            let tmp = tempfile::NamedTempFile::new().unwrap();
            let content = format!(
                "__metadata:\n  version: {v}\n  cacheKey: 10c0\n\n\"{res}\":\n  version: 2.3.2\n  resolution: \"{res}\"\n  checksum: 10c0/patched\n  languageName: node\n  linkType: hard\n"
            );
            std::fs::write(tmp.path(), &content).unwrap();
            let manifest = make_manifest(&[("fsevents", "^2.3.2")], &[]);
            let graph = parse(tmp.path(), &manifest).unwrap();
            assert!(
                graph.packages.is_empty(),
                "v{v} sel={sel}: package not skipped"
            );
            assert!(
                graph.patched_dependencies.is_empty(),
                "v{v} sel={sel}: bogus patch recorded"
            );
            assert!(
                graph.importers["."].is_empty(),
                "v{v} sel={sel}: importer not empty"
            );
        }
    }
}

/// Yarn's own patches are no files, however many there are. A flag in front of the
/// project's (`optional!`) isn't part of its path. Yarn lets a patch with one fail; here
/// it is required.
#[test]
fn a_berry_patch_names_the_files_of_the_project() {
    for (selector, files) in [
        ("builtin<compat/a>&optional!builtin<compat/b>", &[][..]),
        (
            "optional!./.yarn/patches/a.patch",
            &[".yarn/patches/a.patch"],
        ),
    ] {
        let spec = format!("foo@patch:foo@npm%3A1.0.0#{selector}::version=1.0.0&hash=abc123");
        let read = unpatched(&spec, ".").unwrap();
        assert_eq!(
            (read.source.as_str(), &read.files[..]),
            (
                "foo@npm:1.0.0",
                &files.iter().map(|it| it.to_string()).collect::<Vec<_>>()[..]
            )
        );
    }
}

/// One Yarn-shaped patch-selector segment (every form the grammar emits).
fn berry_patch_segment() -> impl Strategy<Value = String> {
    let name = "[a-z][a-z0-9._/-]{0,12}";
    prop_oneof![
        name.prop_map(|n| format!("builtin<compat/{n}>")),
        name.prop_map(|n| format!("~builtin<compat/{n}>")),
        name.prop_map(|n| format!("optional!builtin<compat/{n}>")),
        name.prop_map(|n| format!("~/.yarn/patches/{n}.patch")),
        name.prop_map(|n| format!("./.yarn/patches/{n}.patch")),
        name.prop_map(|n| format!(".yarn/patches/{n}.patch")),
        name.prop_map(|n| format!("optional!~/.yarn/patches/{n}.patch")),
    ]
}

proptest! {
    /// Whatever stands in a patch's `&`-joined list, a file read from it is a clean path:
    /// no `~` in front, and no `builtin<…>`.
    #[test]
    fn prop_a_berry_patch_names_only_clean_paths(
        segments in prop::collection::vec(berry_patch_segment(), 1..4),
        with_params in any::<bool>(),
    ) {
        let params = if with_params { "::version=1.0.0&hash=deadbeef" } else { "" };
        let spec = format!("foo@patch:foo@npm%3A1.0.0#{}{params}", segments.join("&"));
        let files = unpatched(&spec, ".").unwrap().files;
        let own = segments.iter().filter(|it| !it.contains("builtin<")).count();
        prop_assert_eq!(files.len(), own, "{}", spec);
        for file in files {
            prop_assert!(file.starts_with(".yarn/patches/"), "{file:?} from {spec}");
        }
    }

    /// Whatever stands behind the `#` must not panic, and a file has a name.
    #[test]
    fn prop_a_berry_patch_can_have_any_text(selector in ".*") {
        let read = unpatched(&format!("foo@patch:foo@npm%3A1.0.0#{selector}"), ".");
        prop_assert!(read.is_some_and(|it| it.files.iter().all(|file| !file.is_empty())));
    }
}

/// Scoped package names (`@types/node`) and the `, `-joined
/// multi-spec header format berry uses when two package.json
/// ranges resolve to the same version.
#[test]
fn test_parse_berry_scoped_and_multi_spec() {
    let tmp = tempfile::NamedTempFile::new().unwrap();
    let content = r#"__metadata:
  version: 8
  cacheKey: 10c0

"@scope/pkg@npm:^1.0.0, @scope/pkg@npm:^1.1.0":
  version: 1.1.0
  resolution: "@scope/pkg@npm:1.1.0"
  checksum: 10c0/zzz
  languageName: node
  linkType: hard
"#;
    std::fs::write(tmp.path(), content).unwrap();
    let manifest = make_manifest(&[("@scope/pkg", "^1.0.0")], &[]);
    let graph = parse(tmp.path(), &manifest).unwrap();

    assert!(graph.packages.contains_key("@scope/pkg@1.1.0"));
    let root = graph.importers.get(".").unwrap();
    assert_eq!(root[0].name, "@scope/pkg");
    assert_eq!(root[0].dep_path, "@scope/pkg@1.1.0");
}

/// A root `resolutions` entry rewrites the descriptor yarn writes to
/// the lockfile: with `resolutions: {"@types/node": "18.x"}`, the
/// manifest still declares `^18.14` but `yarn.lock` is keyed only by
/// the resolved descriptor `@types/node@npm:18.x`. The direct-dep pass
/// must apply the resolution before matching, or the importer dep is
/// silently dropped and the satisfaction check refuses a tree that
/// `yarn install --immutable` accepts.
///
/// Shape taken from jestjs/jest's committed package.json + yarn.lock
/// (root `resolutions: {"@types/node": "18.x"}`), found by differential
/// corpus testing against jest.
#[test]
fn test_parse_berry_applies_root_resolution_to_direct_dep() {
    let tmp = tempfile::NamedTempFile::new().unwrap();
    let content = r#"__metadata:
  version: 8
  cacheKey: 10c0

"@types/node@npm:18.x":
  version: 18.19.130
  resolution: "@types/node@npm:18.19.130"
  checksum: 10c0/abcdef
  languageName: node
  linkType: hard
"#;
    std::fs::write(tmp.path(), content).unwrap();

    let mut manifest = make_manifest(&[], &[("@types/node", "^18.14")]);
    manifest.extra.insert(
        "resolutions".to_string(),
        serde_json::json!({ "@types/node": "18.x" }),
    );

    let graph = parse(tmp.path(), &manifest).unwrap();

    let root = graph.importers.get(".").unwrap();
    let dep = root
        .iter()
        .find(|d| d.name == "@types/node")
        .expect("@types/node direct dep must resolve through the root resolution");
    assert_eq!(dep.dep_path, "@types/node@18.19.130");
}

/// An npm/pnpm `overrides` key is not yarn's to read, so the yarn
/// `resolutions` matcher declines it and the reader falls back to the
/// shared override rules to find the block keyed by the override's value.
#[test]
fn berry_finds_a_dependency_under_the_range_an_override_rewrote() {
    let tmp = tempfile::NamedTempFile::new().unwrap();
    let content = r#"__metadata:
  version: 8
  cacheKey: 10c0

"semver@npm:7.6.0":
  version: 7.6.0
  resolution: "semver@npm:7.6.0"
  checksum: 10c0/abcdef
  languageName: node
  linkType: hard
"#;
    std::fs::write(tmp.path(), content).unwrap();

    let mut manifest = make_manifest(&[("semver", "^7.0.0")], &[]);
    manifest.extra.insert(
        "overrides".to_string(),
        serde_json::json!({ "semver@^7": "7.6.0" }),
    );

    let graph = parse(tmp.path(), &manifest).unwrap();

    let root = graph.importers.get(".").unwrap();
    let dep = root
        .iter()
        .find(|d| d.name == "semver")
        .expect("semver must resolve through the override's range");
    assert_eq!(dep.dep_path, "semver@7.6.0");
}

/// A root `resolutions` pin rewrites a TRANSITIVE descriptor's block key
/// too, not just a direct dep's: `resolutions: {"picomatch@^2.3.1":
/// "2.3.2"}` makes yarn key the block `picomatch@npm:2.3.2`, while
/// micromatch's edge stays `picomatch@npm:^2.3.1`. The reader must apply
/// the resolution when resolving the transitive edge or the pinned
/// subtree silently drops from the graph (cal.com's `build-icons`
/// `Cannot find module 'picomatch'` under a resolutions-pinned tree).
#[test]
fn test_parse_berry_applies_root_resolution_to_transitive_edge() {
    let tmp = tempfile::NamedTempFile::new().unwrap();
    let content = r#"__metadata:
  version: 8
  cacheKey: 10c0

"micromatch@npm:^4.0.8":
  version: 4.0.8
  resolution: "micromatch@npm:4.0.8"
  dependencies:
    picomatch: "npm:^2.3.1"
  checksum: 10c0/aaa
  languageName: node
  linkType: hard

"picomatch@npm:2.3.2":
  version: 2.3.2
  resolution: "picomatch@npm:2.3.2"
  checksum: 10c0/bbb
  languageName: node
  linkType: hard
"#;
    std::fs::write(tmp.path(), content).unwrap();

    let mut manifest = make_manifest(&[("micromatch", "^4.0.8")], &[]);
    manifest.extra.insert(
        "resolutions".to_string(),
        serde_json::json!({ "picomatch@^2.3.1": "2.3.2" }),
    );

    let graph = parse(tmp.path(), &manifest).unwrap();

    let micromatch = &graph.packages["micromatch@4.0.8"];
    assert_eq!(
        micromatch.dependencies.get("picomatch").map(String::as_str),
        Some("2.3.2"),
        "resolutions-pinned transitive edge must resolve to the rewritten block key"
    );
}

/// A `resolutions: {pkg: "patch:pkg@<ver>#./.yarn/patches/<file>"}` pin
/// resolves to the patch block AND records the patch. Yarn writes the
/// block header with a trailing `::locator=…` qualifier the resolution
/// value lacks, so a verbatim match misses and the patched package drops
/// from the importer (cal.com's `libphonenumber-js` absent at `apps/web`).
/// The qualifier-stripped descriptor must resolve.
#[test]
fn test_parse_berry_resolutions_patch_locator_resolves_and_records_patch() {
    let tmp = tempfile::NamedTempFile::new().unwrap();
    let content = r#"__metadata:
  version: 8
  cacheKey: 10c0

"libphonenumber-js@npm:1.12.38":
  version: 1.12.38
  resolution: "libphonenumber-js@npm:1.12.38"
  checksum: 10c0/aaa
  languageName: node
  linkType: hard

"libphonenumber-js@patch:libphonenumber-js@1.12.38#./.yarn/patches/libphonenumber-js+1.12.38.patch::locator=root%40workspace%3A.":
  version: 1.12.38
  resolution: "libphonenumber-js@patch:libphonenumber-js@npm%3A1.12.38#./.yarn/patches/libphonenumber-js+1.12.38.patch::version=1.12.38&hash=18a67d&locator=root%40workspace%3A."
  checksum: 10c0/bbb
  languageName: node
  linkType: hard
"#;
    std::fs::write(tmp.path(), content).unwrap();

    let mut manifest = make_manifest(&[("libphonenumber-js", "^1.12.38")], &[]);
    manifest.extra.insert(
        "resolutions".to_string(),
        serde_json::json!({
            "libphonenumber-js": "patch:libphonenumber-js@1.12.38#./.yarn/patches/libphonenumber-js+1.12.38.patch"
        }),
    );

    let graph = parse(tmp.path(), &manifest).unwrap();

    let root = graph.importers.get(".").unwrap();
    let dep = root
        .iter()
        .find(|d| d.name == "libphonenumber-js")
        .expect("resolutions patch: pin must resolve the direct dep, not drop it");
    assert_eq!(dep.dep_path, "libphonenumber-js@1.12.38");
    assert_eq!(
        graph
            .patched_dependencies
            .get("libphonenumber-js@1.12.38")
            .map(String::as_str),
        Some(".yarn/patches/libphonenumber-js+1.12.38.patch"),
        "the patch file must be recorded so the linker applies it at materialize"
    );
}

/// Blocks for the project's own workspace entry shouldn't become
/// `LockedPackage`s — they're the root importer, not a
/// resolved dep. Skipping them keeps the graph shape identical to
/// what parsing the `package.json` alone would produce.
#[test]
fn test_parse_berry_skips_workspace_root() {
    let tmp = tempfile::NamedTempFile::new().unwrap();
    let content = r#"__metadata:
  version: 8
  cacheKey: 10c0

"my-project@workspace:.":
  version: 0.0.0-use.local
  resolution: "my-project@workspace:."
  dependencies:
    foo: "npm:^1.0.0"
  languageName: unknown
  linkType: soft

"foo@npm:^1.0.0":
  version: 1.0.0
  resolution: "foo@npm:1.0.0"
  languageName: node
  linkType: hard
"#;
    std::fs::write(tmp.path(), content).unwrap();
    let manifest = make_manifest(&[("foo", "^1.0.0")], &[]);
    let graph = parse(tmp.path(), &manifest).unwrap();

    // Workspace block is skipped; only the real resolved dep survives.
    assert_eq!(graph.packages.len(), 1);
    assert!(graph.packages.contains_key("foo@1.0.0"));
    assert!(!graph.packages.contains_key("my-project@0.0.0-use.local"));
}

/// A classic yarn.lock never records workspace members (they aren't
/// registry packages), so a member that depends on a SIBLING member has
/// no resolution entry to cross-reference. The reconstructed member
/// importer must still carry that sibling as a workspace-link DirectDep
/// — a `dep_path` (`name@version`) with NO `packages` entry — so the
/// linker symlinks the sibling into the consumer's node_modules. Before
/// the fix the dep was silently dropped and the consumer couldn't
/// resolve it (the yarn-incumbent bug).
#[test]
fn test_classic_member_links_workspace_sibling() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    std::fs::write(
        root.join("package.json"),
        r#"{ "name": "root", "private": true, "workspaces": ["packages/*"] }"#,
    )
    .unwrap();
    for (member, body) in [
        (
            "app",
            r#"{ "name": "@x/app", "version": "1.0.0", "dependencies": { "@x/utils": "1.0.0" } }"#,
        ),
        ("utils", r#"{ "name": "@x/utils", "version": "1.0.0" }"#),
    ] {
        let mdir = root.join("packages").join(member);
        std::fs::create_dir_all(&mdir).unwrap();
        std::fs::write(mdir.join("package.json"), body).unwrap();
    }
    // A genuinely empty classic lockfile — the members are the only deps.
    let lock = root.join("yarn.lock");
    std::fs::write(&lock, "# yarn lockfile v1\n").unwrap();

    let manifest = aube_manifest::PackageJson::from_path(&root.join("package.json")).unwrap();
    let graph = parse(&lock, &manifest).unwrap();

    let app = graph
        .importers
        .get("packages/app")
        .expect("app member importer must be reconstructed");
    let utils = app
        .iter()
        .find(|d| d.name == "@x/utils")
        .expect("the sibling workspace dep must survive as a DirectDep");
    assert_eq!(utils.dep_path, "@x/utils@1.0.0");
    // The workspace-link convention the linker keys on: a DirectDep whose
    // dep_path has no `packages` entry => link the sibling dir, don't fetch.
    assert!(
        !graph.packages.contains_key(&utils.dep_path),
        "a workspace-sibling dep must NOT have a packages entry"
    );

    // `utils` has no deps, so its importer is present but empty.
    assert!(graph.importers.contains_key("packages/utils"));
}

/// The keys yarn 1.22 gave each of these.
#[test]
fn classic_range_is_spelled_from_the_root() {
    for (dir, declared, listed) in [
        ("packages/m", "file:../../local", "file:local"),
        ("packages/m", "file:../../local/", "file:local"),
        ("packages/m", "file:./../../local", "file:./local"),
        ("packages/m", "file:inner.tgz", "file:packages/m/inner.tgz"),
        ("packages/m", "link:./inner", "link:./packages/m/inner"),
        ("packages/m", "link:../../../out", "link:../out"),
        ("packages/m", "file:../../../w/local", "file:local"),
        ("packages/m", "file:/w/local", "file:local"),
        ("packages/m", "/w/local", "file:local"),
        ("packages/m", "file:../..", "file:."),
        (".", "file:./local", "file:./local"),
        (".", "file:local", "file:local"),
        (".", "file:packages/../local", "file:local"),
        (".", "file:.", "file:."),
        ("packages/m", "../../local", "../../local"),
        ("packages/m", "user/repo#main", "user/repo#main"),
        ("packages/m", "npm:local@^1.0.0", "npm:local@^1.0.0"),
        ("packages/m", "^1.0.0", "^1.0.0"),
    ] {
        let range = classic_range(declared, dir, Path::new("/w"));
        assert_eq!(range, listed, "{declared} in {dir}");
    }
}

/// Two projects at different depths and the root ask for one folder, which asks for
/// another, and one project for an archive and a link. The lockfile is yarn 1.22's own.
#[test]
fn classic_finds_a_members_local_paths() {
    let dir = tempfile::tempdir().unwrap();
    let write = |path: &str, text: &str| {
        let path = dir.path().join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    };
    write(
        "package.json",
        r#"{"name":"root","private":true,"workspaces":["packages/*","packages/deep/*"],"dependencies":{"local":"file:./local","bare":"./local"}}"#,
    );
    write(
        "packages/m1/package.json",
        r#"{"name":"m1","version":"1.0.0","dependencies":{"local":"file:../../local","arch":"file:../../arch.tgz","ln":"link:../../local"}}"#,
    );
    write(
        "packages/deep/m2/package.json",
        r#"{"name":"m2","version":"1.0.0","dependencies":{"local":"file:../../../local"}}"#,
    );
    write(
        "local/package.json",
        r#"{"name":"local","version":"1.0.0","dependencies":{"other":"file:../other"}}"#,
    );
    write(
        "yarn.lock",
        r#"# THIS IS AN AUTOGENERATED FILE. DO NOT EDIT THIS FILE DIRECTLY.
# yarn lockfile v1


"arch@file:arch.tgz":
  version "1.0.0"
  resolved "file:arch.tgz#1de17d693bc85d5798e9c0f1df138e36ca986205"

bare@./local:
  version "1.0.0"
  dependencies:
    other "file:../home/.cache/yarn/v6/npm-bare-1.0.0-a11c5ec7-2ca3-49b7-8d45-4a0846083650-1797947024713/node_modules/other"

"ln@link:local":
  version "0.0.0"
  uid ""

"local@file:./local", "local@file:local":
  version "1.0.0"
  dependencies:
    other "file:../home/.cache/yarn/v6/npm-local-1.0.0-3d374783-bf52-461e-9652-00d7f79a2e73-1797947024711/node_modules/other"

"other@file:other":
  version "1.0.0"
"#,
    );

    let manifest = aube_manifest::PackageJson::from_path(&dir.path().join("package.json")).unwrap();
    let graph = parse(&dir.path().join("yarn.lock"), &manifest).unwrap();
    let folder = LocalSource::Directory("local".into());
    for (importer, name, source) in [
        (".", "local", &folder),
        (".", "bare", &folder),
        ("packages/m1", "local", &folder),
        ("packages/deep/m2", "local", &folder),
        (
            "packages/m1",
            "arch",
            &LocalSource::Tarball("arch.tgz".into()),
        ),
        ("packages/m1", "ln", &LocalSource::Link("local".into())),
    ] {
        let dep = graph.importers[importer]
            .iter()
            .find(|dep| dep.name == name);
        let dep = dep.unwrap_or_else(|| panic!("{importer} lost {name}: {graph:#?}"));
        assert_eq!(dep.dep_path, source.dep_path(name), "{name} of {importer}");
        assert!(graph.packages.contains_key(&dep.dep_path));
    }
    let archive = &graph.packages[&LocalSource::Tarball("arch.tgz".into()).dep_path("arch")];
    assert_eq!(
        archive.integrity.as_deref(),
        Some("sha1-HeF9aTvIXVeY6cDx3xOONsqYYgU=")
    );
    let local = &graph.packages[&folder.dep_path("local")];
    let other = LocalSource::Directory("other".into()).dep_path("other");
    assert_eq!(format!("other@{}", local.dependencies["other"]), other);
    assert!(graph.packages.contains_key(&other));
}

/// `resolutions` puts something else in place of what a folder depends on. The block
/// lists both, in the order of their names. The blocks are yarn 1.22's own.
#[test]
fn classic_reads_what_an_override_puts_in_place_of_a_dependency() {
    let folder = LocalSource::Directory("replacement".into()).dep_path("child");
    let link = LocalSource::Link("replacement".into()).dep_path("child");
    let archive = |path: &str| LocalSource::Tarball(path.into()).dep_path("child");
    let rep = archive("rep.tgz");
    let early = archive("a.tgz");
    let git = "git+https://github.com/acme/child.git#v2.0.5";
    for (own, target, blocks, child) in [
        (
            "file:./child",
            "file:./replacement",
            r#"
"child@file:./outer/child", "child@file:./replacement":
  version "2.0.0"
"#,
            folder.as_str(),
        ),
        (
            "file:./child",
            "link:./replacement",
            r#"
"child@file:./outer/child":
  version "0.0.0"
  uid ""

"child@link:./replacement":
  version "0.0.0"
  uid ""
"#,
            &link,
        ),
        (
            "file:./child",
            "file:./a.tgz",
            r#"
"child@file:./a.tgz", "child@file:./outer/child":
  version "2.2.0"
  resolved "file:./a.tgz#4d63e1f4fb637d0fca2285361d3b13f162e0a00d"
"#,
            &early,
        ),
        (
            "file:./child",
            "7.0.0",
            r#"
child@7.0.0, "child@file:./outer/child":
  version "7.0.0"
  resolved "https://registry.yarnpkg.com/child/-/child-7.0.0.tgz#7535345b896734d5f80c4d06c50955527a14f12b"
"#,
            "child@7.0.0",
        ),
        (
            "file:./child.tgz",
            "file:./a.tgz",
            r#"
"child@file:./a.tgz", "child@file:./outer/child.tgz":
  version "2.2.0"
  resolved "file:./a.tgz#4d63e1f4fb637d0fca2285361d3b13f162e0a00d"
"#,
            &early,
        ),
        (
            "file:./child.tgz",
            "file:./rep.tgz",
            r#"
"child@file:./outer/child.tgz", "child@file:./rep.tgz":
  version "2.1.0"
  resolved "file:./rep.tgz#97ca98fa6576ffc3a27aaa85fc083a724f1fbae7"
"#,
            &rep,
        ),
        (
            "file:./child.tgz",
            "link:./replacement",
            r#"
"child@file:./outer/child.tgz":
  version "0.0.0"
  uid ""

"child@link:./replacement":
  version "0.0.0"
  uid ""
"#,
            &link,
        ),
        (
            git,
            "7.0.0",
            r#"
child@7.0.0, "child@git+https://github.com/acme/child.git#v2.0.5":
  version "7.0.0"
  resolved "https://registry.yarnpkg.com/child/-/child-7.0.0.tgz#7535345b896734d5f80c4d06c50955527a14f12b"
"#,
            "child@7.0.0",
        ),
        (
            git,
            "link:./replacement",
            r#"
"child@git+https://github.com/acme/child.git#v2.0.5":
  version "0.0.0"
  uid ""

"child@link:./replacement":
  version "0.0.0"
  uid ""
"#,
            &link,
        ),
        (
            "npm:other@3.0.0",
            "7.0.0",
            r#"
child@7.0.0, "child@npm:other@3.0.0":
  version "7.0.0"
  resolved "https://registry.yarnpkg.com/child/-/child-7.0.0.tgz#7535345b896734d5f80c4d06c50955527a14f12b"
"#,
            "child@7.0.0",
        ),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let outer = dir.path().join("outer");
        std::fs::create_dir_all(&outer).unwrap();
        let manifest = serde_json::json!({ "name": "outer", "version": "1.0.0",
            "dependencies": { "child": own } });
        std::fs::write(outer.join("package.json"), manifest.to_string()).unwrap();
        let recorded = own.strip_prefix("file:./").map(|path| {
            format!("file:../home/.cache/yarn/v6/npm-outer-1.0.0-0c314447-2b7b-4895-a7b5-fa829bc968c5-1797951051540/node_modules/outer/{path}")
        });
        let lock = format!(
            r#"# yarn lockfile v1


"child@file:./child":
  version "3.0.0"
{blocks}
"outer@file:./outer":
  version "1.0.0"
  dependencies:
    child "{}"
"#,
            recorded.as_deref().unwrap_or(own)
        );
        std::fs::write(dir.path().join("yarn.lock"), lock).unwrap();
        let mut manifest =
            make_manifest(&[("outer", "file:./outer"), ("child", "file:./child")], &[]);
        let rules = serde_json::json!({ "outer/child": target });
        manifest.extra.insert("resolutions".to_string(), rules);

        let graph = parse(&dir.path().join("yarn.lock"), &manifest).unwrap();
        let outer = &graph.packages[&LocalSource::Directory("outer".into()).dep_path("outer")];
        let nested = format!("child@{}", outer.dependencies["child"]);
        assert_eq!(nested, child, "{target} for {own}: {graph:#?}");
        let pkg = &graph.packages[&nested];
        assert_eq!(pkg.alias_of, None, "{target} for {own}");
        let direct = graph.importers["."].iter().find(|dep| dep.name == "child");
        assert_eq!(
            direct.unwrap().dep_path,
            LocalSource::Directory("child".into()).dep_path("child"),
            "{target} for {own} moved the root's own"
        );
    }
}

/// `write_classic` has recorded a path as the root spells it, where yarn drops the
/// trailing slash.
#[test]
fn classic_finds_the_roots_own_spelling() {
    let dir = tempfile::tempdir().unwrap();
    let manifest = make_manifest(&[("local", "file:./local/")], &[]);
    let lock = "# yarn lockfile v1\n\n\n\"local@file:./local/\":\n  version \"1.0.0\"\n";
    std::fs::write(dir.path().join("yarn.lock"), lock).unwrap();
    let graph = parse(&dir.path().join("yarn.lock"), &manifest).unwrap();
    let [local] = graph.importers["."].as_slice() else {
        panic!("the root lost its dependency: {graph:#?}");
    };
    assert!(graph.packages.contains_key(&local.dep_path));
}

/// Each arm of the workspace-link match: the `workspace:` protocol
/// (always links), a `link:`-to-a-member spec (binds by name, path tail
/// ignored), a SATISFIABLE caret range (the dominant real-world
/// yarn-classic member-to-member form — exercises `version_satisfies`),
/// and a bare-semver range the sibling does NOT satisfy (must NOT link —
/// it resolves from the registry instead). The negative case is the one
/// that guards against silently substituting the wrong local copy.
#[test]
fn test_classic_workspace_protocol_and_range_gating() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    std::fs::write(
        root.join("package.json"),
        r#"{ "name": "root", "private": true, "workspaces": ["packages/*"] }"#,
    )
    .unwrap();
    for (member, body) in [
        (
            "app",
            r#"{ "name": "@x/app", "version": "1.0.0",
                "dependencies": {
                    "@x/proto": "workspace:*",
                    "@x/portal": "link:../portal",
                    "@x/caret": "^1.0.0",
                    "@x/mismatch": "2.0.0"
                } }"#,
        ),
        ("proto", r#"{ "name": "@x/proto", "version": "9.9.9" }"#),
        ("portal", r#"{ "name": "@x/portal", "version": "0.0.0" }"#),
        ("caret", r#"{ "name": "@x/caret", "version": "1.4.2" }"#),
        (
            "mismatch",
            r#"{ "name": "@x/mismatch", "version": "1.0.0" }"#,
        ),
    ] {
        let mdir = root.join("packages").join(member);
        std::fs::create_dir_all(&mdir).unwrap();
        std::fs::write(mdir.join("package.json"), body).unwrap();
    }
    let lock = root.join("yarn.lock");
    std::fs::write(&lock, "# yarn lockfile v1\n").unwrap();

    let manifest = aube_manifest::PackageJson::from_path(&root.join("package.json")).unwrap();
    let graph = parse(&lock, &manifest).unwrap();
    let app = graph.importers.get("packages/app").unwrap();
    let links = |name: &str| app.iter().any(|d| d.name == name);

    // `workspace:*` links regardless of the version.
    assert!(links("@x/proto"), "workspace:* must link the sibling");
    // `link:`-to-a-member binds by name; the `../portal` path tail is the
    // on-disk location, not a version constraint.
    assert!(links("@x/portal"), "link: to a member must link it by name");
    // `^1.0.0` against a member at `1.4.2` satisfies — the common case.
    assert!(
        links("@x/caret"),
        "a satisfiable caret range must link the sibling"
    );
    // `2.0.0` against a sibling at `1.0.0` does NOT satisfy, so it is left
    // for registry resolution — not silently linked to the wrong local
    // copy. (No yarn.lock entry exists either, so it's simply absent.)
    assert!(
        !links("@x/mismatch"),
        "an unsatisfied bare-semver range must not link the sibling"
    );
}

/// Berry emits `version:` unquoted, so scalar-looking values can
/// parse as numbers instead of strings. Our parser must unfold
/// those back to strings instead of failing with "has no version" —
/// real packages with fewer-than-three-component versions do exist
/// (even if rare).
#[test]
fn test_parse_berry_unquoted_numeric_version() {
    let tmp = tempfile::NamedTempFile::new().unwrap();
    let content = r#"__metadata:
  version: 8
  cacheKey: 10c0

"int-version@npm:5":
  version: 5
  resolution: "int-version@npm:5"
  languageName: node
  linkType: hard

"two-part@npm:1.0":
  version: 1.0
  resolution: "two-part@npm:1.0"
  languageName: node
  linkType: hard
"#;
    std::fs::write(tmp.path(), content).unwrap();
    let manifest = make_manifest(&[], &[]);
    let graph = parse(tmp.path(), &manifest).unwrap();

    assert!(graph.packages.contains_key("int-version@5"));
    assert!(graph.packages.contains_key("two-part@1.0"));
    assert_eq!(graph.packages["int-version@5"].version, "5");
    assert_eq!(graph.packages["two-part@1.0"].version, "1.0");
}

/// The same edges as yarn 2 and 3 write them, with no `npm:` and no quotes, and
/// as yarn 4 does. An unquoted `1.10` is a range, not the number 1.1, and yarn 4's
/// `npm:` is no part of one.
#[test]
fn berry_resolves_a_packages_dependencies_as_every_major_writes_them() {
    let bare = "    leaf: 1.10\n    \"@s/leaf\": ^2.0.0\n    alias: \"npm:leaf@^2\"\n    spaced: \"^3.1.0 \"\n";
    let with_protocol = "    leaf: \"npm:1.10\"\n    \"@s/leaf\": \"npm:^2.0.0\"\n    alias: \"npm:leaf@^2\"\n    spaced: \"npm:^3.1.0 \"\n";
    for (meta, edges) in [(4, bare), (6, bare), (8, with_protocol)] {
        let block = |header: &str, name: &str, version: &str| {
            format!("\"{header}\":\n  version: {version}\n  resolution: \"{name}@npm:{version}\"\n")
        };
        let lock = format!(
            "__metadata:\n  version: {meta}\n\n{}{}{}{}{}  dependencies:\n{edges}",
            block("leaf@npm:1.10", "leaf", "1.10.7"),
            block("alias@npm:leaf@^2", "leaf", "2.0.0"),
            block("@s/leaf@npm:^2.0.0", "@s/leaf", "2.1.0"),
            // A published manifest's trailing space survives into the lockfile.
            block("spaced@npm:^3.0.2, spaced@npm:^3.1.0 ", "spaced", "3.1.0"),
            block("parent@npm:1.0.0", "parent", "1.0.0"),
        );
        let tmp = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(tmp.path(), lock).unwrap();
        let graph = parse(tmp.path(), &make_manifest(&[("parent", "1.0.0")], &[])).unwrap();
        let parent = &graph.packages["parent@1.0.0"];
        for (deps, expected) in [
            (&parent.dependencies, ["2.1.0", "2.0.0", "1.10.7", "3.1.0"]),
            (
                &parent.declared_dependencies,
                ["^2.0.0", "npm:leaf@^2", "1.10", "^3.1.0 "],
            ),
        ] {
            let deps: Vec<_> = deps.iter().map(|(n, v)| (n.as_str(), v.as_str())).collect();
            let names = ["@s/leaf", "alias", "leaf", "spaced"];
            let expected: Vec<_> = names.into_iter().zip(expected).collect();
            assert_eq!(deps, expected, "lockfile version {meta}");
        }
        assert_eq!(
            graph.check_required_entries(crate::LockfileKind::YarnBerry),
            crate::DriftStatus::Fresh
        );
    }
}

/// Yarn writes a header of any length; YAML limits an implicit key to 1024
/// characters. A comment that long is not a header.
#[test]
fn berry_reads_a_header_longer_than_a_yaml_key() {
    let header = (0..40)
        .map(|i| format!("resolve@patch:resolve@^1.{i}.0#~builtin<compat/resolve>"))
        .collect::<Vec<_>>()
        .join(", ");
    assert!(header.len() > 1024);
    let comment = format!("# {header}:\n");
    let lock = format!(
        "{comment}{comment}__metadata:\n  version: 6\n\n\"{header}\":\n  version: 1.22.0\n  resolution: \"resolve@patch:resolve@npm%3A1.22.0#~builtin<compat/resolve>::version=1.22.0&hash=07638b\"\n\n\"resolve@npm:^1.20.0\":\n  version: 1.22.0\n  resolution: \"resolve@npm:1.22.0\"\n"
    );
    let tmp = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(tmp.path(), lock).unwrap();
    let graph = parse(tmp.path(), &make_manifest(&[("resolve", "^1.20.0")], &[])).unwrap();
    assert!(graph.packages.contains_key("resolve@1.22.0"));
}

/// A dependency the lockfile states and has no entry for stays in the graph, so
/// the shared check can name it. An optional one is allowed to be absent.
#[test]
fn a_required_dependency_with_no_entry_is_reported_for_either_format() {
    let classic = "parent@1.0.0:\n  version \"1.0.0\"\n  dependencies:\n    gone \"^2.0.0\"\n  optionalDependencies:\n    absent \"1.0.0\"\n";
    let berry = "__metadata:\n  version: 6\n\n\"parent@npm:1.0.0\":\n  version: 1.0.0\n  resolution: \"parent@npm:1.0.0\"\n  dependencies:\n    absent: 1.0.0\n    gone: ^2.0.0\n  dependenciesMeta:\n    absent:\n      optional: true\n";
    for lock in [classic, berry] {
        let read = |lock: &str| {
            let tmp = tempfile::NamedTempFile::new().unwrap();
            std::fs::write(tmp.path(), lock).unwrap();
            let graph = parse(tmp.path(), &make_manifest(&[("parent", "1.0.0")], &[])).unwrap();
            graph.check_required_entries(crate::LockfileKind::Yarn)
        };
        let crate::DriftStatus::Stale { reason } = read(lock) else {
            panic!("the missing entry went unreported:\n{lock}");
        };
        assert!(
            reason.contains("parent@1.0.0") && reason.contains("gone@^2.0.0"),
            "{reason}"
        );
        let without = lock
            .replace("    gone \"^2.0.0\"\n", "")
            .replace("    gone: ^2.0.0\n", "");
        assert_eq!(
            read(&without),
            crate::DriftStatus::Fresh,
            "only `gone` is missing"
        );
    }
}

/// A published package that depends on one of the project's own workspaces gets
/// that folder, as yarn gives it: classic locks nothing for the pair, and berry
/// puts the range on the workspace's header.
#[test]
fn a_packages_dependency_on_a_workspace_is_a_link_to_it() {
    let classic = "parent@1.0.0:\n  version \"1.0.0\"\n  dependencies:\n    member \"^1.0.0\"\n";
    let berry = "__metadata:\n  version: 6\n\n\"member@^1.0.0, member@workspace:pkgs/member\":\n  version: 0.0.0-use.local\n  resolution: \"member@workspace:pkgs/member\"\n\n\"parent@npm:1.0.0\":\n  version: 1.0.0\n  resolution: \"parent@npm:1.0.0\"\n  dependencies:\n    member: ^1.0.0\n";
    for lock in [classic, berry] {
        let root = tempfile::tempdir().unwrap();
        let member = root.path().join("pkgs/member");
        std::fs::create_dir_all(&member).unwrap();
        std::fs::write(
            member.join("package.json"),
            r#"{"name":"member","version":"1.2.0"}"#,
        )
        .unwrap();
        std::fs::write(root.path().join("yarn.lock"), lock).unwrap();
        let mut manifest = make_manifest(&[("parent", "1.0.0")], &[]);
        manifest.workspaces = serde_json::from_str(r#"["pkgs/*"]"#).unwrap();
        let graph = parse(&root.path().join("yarn.lock"), &manifest).unwrap();
        let tail = &graph.packages["parent@1.0.0"].dependencies["member"];
        assert_eq!(
            graph.packages[&format!("member@{tail}")].local_source,
            Some(LocalSource::Link(PathBuf::from("pkgs/member"))),
        );
    }
}

/// Yarn 1 looks for a workspace first, so an entry that was locked before one fits the
/// range counts for nothing. `resolutions` change the range that a workspace has to fit.
#[test]
fn a_workspace_comes_before_the_entry_of_a_yarn_1_lockfile() {
    let lock = "member@^1.0.0:\n  version \"1.2.0\"\n\nparent@1.0.0:\n  version \"1.0.0\"\n  dependencies:\n    member \"^1.0.0\"\n";
    for (version, resolutions, links) in [
        (r#","version":"1.2.0""#, "{}", true),
        (r#","version":"1.3.0""#, "{}", true),
        (r#","version":"2.0.0""#, "{}", false),
        (r#","version":"1.3.0-beta.1""#, "{}", false),
        ("", r#"{"member":"*"}"#, false),
        (r#","version":"1.3.0""#, r#"{"member":"^1.1.0"}"#, true),
        (r#","version":"1.3.0""#, r#"{"**/member":"1.2.0"}"#, false),
        (r#","version":"1.3.0""#, r#"{"other":"1.2.0"}"#, true),
    ] {
        let root = tempfile::tempdir().unwrap();
        let member = root.path().join("pkgs/member");
        std::fs::create_dir_all(&member).unwrap();
        let json = format!(r#"{{"name":"member"{version}}}"#);
        std::fs::write(member.join("package.json"), &json).unwrap();
        std::fs::write(root.path().join("yarn.lock"), lock).unwrap();
        let mut manifest = make_manifest(&[("member", "^1.0.0"), ("parent", "1.0.0")], &[]);
        manifest.workspaces = serde_json::from_str(r#"["pkgs/*"]"#).unwrap();
        let resolutions = (
            "resolutions".to_string(),
            serde_json::from_str(resolutions).unwrap(),
        );
        manifest.extra.extend([resolutions]);
        let graph = parse(&root.path().join("yarn.lock"), &manifest).unwrap();
        let tail = &graph.packages["parent@1.0.0"].dependencies["member"];
        let by_root = graph.importers["."].iter().find(|it| it.name == "member");
        for dep_path in [&by_root.unwrap().dep_path, &format!("member@{tail}")] {
            let source = &graph.packages[dep_path].local_source;
            let link = LocalSource::Link(PathBuf::from("pkgs/member"));
            assert_eq!(source.as_ref(), links.then_some(&link), "{json}");
        }
    }
}

/// Berry's `https:` tarball protocol and `git+ssh:` / `git:`
/// transports both survive parsing with a populated
/// `LocalSource`, rather than falling through to the "unknown
/// protocol" skip path.
///
/// The hazard this guards against: `parse_berry_spec` splits
/// `"foo@https://host/path"` into `res_protocol = "https"` /
/// `res_body = "//host/path"` — the body never starts with
/// `https://`, so a URL-body check would always miss. Parsing the
/// file and verifying the package lands in the graph with the
/// right `LocalSource` catches any future regression of the
/// dispatch match arms.
#[test]
fn test_parse_berry_http_and_git_protocols() {
    let tmp = tempfile::NamedTempFile::new().unwrap();
    let content = r#"__metadata:
  version: 8
  cacheKey: 10c0

"tarball-pkg@https://example.com/pkg-1.0.0.tgz":
  version: 1.0.0
  resolution: "tarball-pkg@https://example.com/pkg-1.0.0.tgz"
  languageName: node
  linkType: hard

"git-pkg@https://github.com/user/repo.git#commit=abcdef0123456789abcdef0123456789abcdef01":
  version: 2.0.0
  resolution: "git-pkg@https://github.com/user/repo.git#commit=abcdef0123456789abcdef0123456789abcdef01"
  languageName: node
  linkType: hard

"ssh-git-pkg@git+ssh://git@github.com/user/other.git#deadbeef":
  version: 3.0.0
  resolution: "ssh-git-pkg@git+ssh://git@github.com/user/other.git#deadbeef"
  languageName: node
  linkType: hard

"scp-pkg@git@git.example.com:acme/scp.git#main":
  version: 2.0.0
  resolution: "scp-pkg@git@git.example.com:acme/scp.git#commit=abcdef0123456789abcdef0123456789abcdef01"
  languageName: node
  linkType: hard

"ui-pkg@https://github.com/user/mono.git#abcdef0123456789abcdef0123456789abcdef01&path=packages/ui%26examples":
  version: 4.0.0
  resolution: "ui-pkg@https://github.com/user/mono.git#abcdef0123456789abcdef0123456789abcdef01&path=packages/ui%26examples"
  languageName: node
  linkType: hard

"core-pkg@git+ssh://git@github.com/user/mono.git#deadbeef&path:/packages/core":
  version: 5.0.0
  resolution: "core-pkg@git+ssh://git@github.com/user/mono.git#deadbeef&path:/packages/core"
  languageName: node
  linkType: hard

"cwd-pkg@https://github.com/user/mono.git#head=main&cwd=packages/ui":
  version: 6.0.0
  resolution: "cwd-pkg@https://github.com/user/mono.git#cwd=packages%2Fui&commit=abcdef0123456789abcdef0123456789abcdef01"
  languageName: node
  linkType: hard
"#;
    std::fs::write(tmp.path(), content).unwrap();
    let scp = ("scp-pkg", "git@git.example.com:acme/scp.git#main");
    let manifest = make_manifest(&[scp], &[]);
    let graph = parse(tmp.path(), &manifest).unwrap();

    // Every package should be present — none silently
    // skipped as "unrecognized protocol". The `.values()` scan
    // below asserts the `LocalSource` shape for each.
    assert_eq!(graph.packages.len(), 7);
    let by_name: BTreeMap<&str, &LockedPackage> = graph
        .packages
        .values()
        .map(|p| (p.name.as_str(), p))
        .collect();

    // `.tgz` on https → remote tarball.
    let tar = by_name["tarball-pkg"];
    assert!(matches!(
        &tar.local_source,
        Some(LocalSource::RemoteTarball(_))
    ));

    // `.git` on https → git source, not tarball.
    let git = by_name["git-pkg"];
    let Some(LocalSource::Git(git)) = &git.local_source else {
        panic!("expected git LocalSource");
    };
    assert_eq!(git.url, "https://github.com/user/repo.git");
    assert_eq!(git.resolved, "abcdef0123456789abcdef0123456789abcdef01");

    // `git+ssh:` prefix → git source.
    let ssh = by_name["ssh-git-pkg"];
    assert!(matches!(&ssh.local_source, Some(LocalSource::Git(_))));

    // SSH's short form has a colon too, but no protocol before it.
    let Some(LocalSource::Git(git)) = &by_name["scp-pkg"].local_source else {
        panic!("expected git LocalSource");
    };
    assert_eq!(git.url, "ssh://git@git.example.com/acme/scp.git");
    assert_eq!(git.resolved, "abcdef0123456789abcdef0123456789abcdef01");
    let root = &graph.importers["."];
    assert_eq!(root[0].name, "scp-pkg");
    assert_eq!(graph.packages[&root[0].dep_path].name, "scp-pkg");

    // A subpath Nub's writer recorded after the commit is read back,
    // through either dispatch arm, and so is Yarn's own `cwd=`.
    for (name, url, commit, subpath) in [
        (
            "ui-pkg",
            "https://github.com/user/mono.git",
            "abcdef0123456789abcdef0123456789abcdef01",
            "packages/ui&examples",
        ),
        (
            "core-pkg",
            "git+ssh://git@github.com/user/mono.git",
            "deadbeef",
            "packages/core",
        ),
        (
            "cwd-pkg",
            "https://github.com/user/mono.git",
            "abcdef0123456789abcdef0123456789abcdef01",
            "packages/ui",
        ),
    ] {
        let Some(LocalSource::Git(git)) = &by_name[name].local_source else {
            panic!("expected git LocalSource for {name}");
        };
        assert_eq!(git.url, url, "{name}");
        assert_eq!(git.resolved, commit, "{name}");
        assert_eq!(git.subpath.as_deref(), Some(subpath), "{name}");
    }
}

#[test]
fn test_parse_berry_portal_and_exec_protocols() {
    let tmp = tempfile::NamedTempFile::new().unwrap();
    let content = r#"__metadata:
  version: 8
  cacheKey: 10c0

"portal-pkg@portal:./packages/portal":
  version: 1.0.0
  resolution: "portal-pkg@portal:./packages/portal"
  dependencies:
    left-pad: "npm:^1.3.0"
  languageName: node
  linkType: soft

"exec-pkg@exec:./scripts/generate-exec.js":
  version: 2.0.0
  resolution: "exec-pkg@exec:./scripts/generate-exec.js"
  languageName: node
  linkType: hard

"left-pad@npm:^1.3.0":
  version: 1.3.0
  resolution: "left-pad@npm:1.3.0"
  languageName: node
  linkType: hard
"#;
    std::fs::write(tmp.path(), content).unwrap();
    let manifest = make_manifest(
        &[
            ("portal-pkg", "portal:./packages/portal"),
            ("exec-pkg", "exec:./scripts/generate-exec.js"),
        ],
        &[],
    );
    let graph = parse(tmp.path(), &manifest).unwrap();

    let portal_key = LocalSource::Portal(PathBuf::from("./packages/portal")).dep_path("portal-pkg");
    let portal = &graph.packages[&portal_key];
    assert!(matches!(
        &portal.local_source,
        Some(LocalSource::Portal(p)) if p == &PathBuf::from("./packages/portal")
    ));
    assert_eq!(
        portal.dependencies.get("left-pad").map(String::as_str),
        Some("1.3.0")
    );

    let exec_key =
        LocalSource::Exec(PathBuf::from("./scripts/generate-exec.js")).dep_path("exec-pkg");
    let exec = &graph.packages[&exec_key];
    assert!(matches!(
        &exec.local_source,
        Some(LocalSource::Exec(p)) if p == &PathBuf::from("./scripts/generate-exec.js")
    ));
    assert_eq!(graph.importers["."].len(), 2);
}

/// Round-trip: parse berry → write berry → parse berry should
/// preserve packages, versions, checksum (via `yarn_checksum`),
/// and transitive edges. This is the core round-trip contract.
#[test]
fn test_write_berry_roundtrip() {
    let tmp = tempfile::NamedTempFile::new().unwrap();
    let content = r#"__metadata:
  version: 8
  cacheKey: 10c0

"foo@npm:^1.0.0":
  version: 1.2.3
  resolution: "foo@npm:1.2.3"
  dependencies:
    bar: "npm:^2.0.0"
  checksum: 10c0/foohash
  languageName: node
  linkType: hard

"bar@npm:^2.0.0":
  version: 2.5.0
  resolution: "bar@npm:2.5.0"
  checksum: 10c0/barhash
  languageName: node
  linkType: hard
"#;
    std::fs::write(tmp.path(), content).unwrap();
    let manifest = make_manifest(&[("foo", "^1.0.0")], &[]);
    let graph = parse(tmp.path(), &manifest).unwrap();

    let out = tempfile::NamedTempFile::new().unwrap();
    write_berry(out.path(), &graph, &manifest).unwrap();

    // Confirm the output is berry-shaped so dispatcher picks the
    // right parser on reparse.
    let written = std::fs::read_to_string(out.path()).unwrap();
    assert!(is_berry(&written));

    let reparsed_manifest = make_manifest(&[("foo", "^1.0.0")], &[]);
    let reparsed = parse(out.path(), &reparsed_manifest).unwrap();

    assert!(reparsed.packages.contains_key("foo@1.2.3"));
    assert!(reparsed.packages.contains_key("bar@2.5.0"));
    assert_eq!(
        reparsed.packages["foo@1.2.3"].yarn_checksum.as_deref(),
        Some("10c0/foohash")
    );
    assert_eq!(
        reparsed.packages["foo@1.2.3"]
            .dependencies
            .get("bar")
            .map(String::as_str),
        Some("2.5.0")
    );
    // The manifest spec `foo@^1.0.0` appears verbatim (with `npm:`
    // prepended) in the block header, so direct-dep lookup
    // succeeds on reparse — which it did NOT for classic, so this
    // is a stronger round-trip guarantee.
    let root = reparsed.importers.get(".").unwrap();
    assert_eq!(root.len(), 1);
    assert_eq!(root[0].dep_path, "foo@1.2.3");
}

#[test]
fn test_write_berry_output_matches_yarn4_layout() {
    // The berry writer reproduces yarn 4's exact on-disk layout — proven
    // byte-identical against real `yarn install` output (tests/conformance
    // berry leg). This guards the specific shape choices that make
    // `yarn install --immutable` zero-churn: metadata version 10, the root
    // `<name>@workspace:.` block sorted in among the packages, unquoted
    // `version`/`checksum`/bare-key scalars, quoted `resolution`/`npm:`
    // values, headers carrying only the declared ranges (not the exact
    // `name@npm:version` resolution).
    let content = r#"__metadata:
  version: 8
  cacheKey: 10c0

"foo@npm:^1.0.0":
  version: 1.2.3
  resolution: "foo@npm:1.2.3"
  dependencies:
    bar: "npm:^2.0.0"
  checksum: 10c0/foohash
  languageName: node
  linkType: hard

"bar@npm:^2.0.0":
  version: 2.5.0
  resolution: "bar@npm:2.5.0"
  checksum: 10c0/barhash
  languageName: node
  linkType: hard
"#;
    let src = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(src.path(), content).unwrap();
    let manifest = make_manifest(&[("foo", "^1.0.0")], &[]);
    let graph = parse(src.path(), &manifest).unwrap();
    let out = tempfile::NamedTempFile::new().unwrap();
    write_berry(out.path(), &graph, &manifest).unwrap();
    let written = std::fs::read_to_string(out.path()).unwrap();

    // metadata version is yarn 4's (10), not the historical 8.
    assert!(
        written.contains("__metadata:\n  version: 10\n  cacheKey: 10c0\n"),
        "metadata must be yarn-4-shaped, got:\n{written}"
    );
    // root workspace block present (manifest name defaults to "root").
    assert!(
        written.contains("\"test@workspace:.\":\n  version: 0.0.0-use.local\n"),
        "root workspace importer block must be emitted, got:\n{written}"
    );
    // version + checksum unquoted; resolution + npm-range values quoted.
    assert!(
        written.contains("  version: 1.2.3\n"),
        "version must be unquoted"
    );
    assert!(
        written.contains("  checksum: 10c0/foohash\n"),
        "checksum must be unquoted"
    );
    assert!(
        written.contains("  resolution: \"foo@npm:1.2.3\"\n"),
        "resolution must be quoted (carries a `:`)"
    );
    assert!(
        written.contains("    bar: \"npm:^2.0.0\"\n"),
        "dep keys bare, npm-range values quoted"
    );
    // header carries the declared range only, not the exact resolution spec.
    assert!(
        written.contains("\"foo@npm:^1.0.0\":\n"),
        "header lists the declared range, got:\n{written}"
    );
    assert!(
        !written.contains("foo@npm:1.2.3, "),
        "the exact resolution spec must not be folded into the header"
    );
    // blocks sorted by descriptor: bar < foo < root@workspace.
    let bar_at = written.find("\"bar@npm").unwrap();
    let foo_at = written.find("\"foo@npm").unwrap();
    let root_at = written.find("\"test@workspace").unwrap();
    assert!(
        bar_at < foo_at && foo_at < root_at,
        "blocks must be sorted by header"
    );
}

/// `__archiveUrl` is where a registry has an archive that isn't at the usual address. The
/// writer keeps it, and takes one from a lockfile that has the address of each archive.
#[test]
fn berry_keeps_the_unusual_address_of_an_archive() {
    let odd = "@acme/odd@npm:1.0.0::__archiveUrl=https%3A%2F%2Fnpm.example.com%2Fdownload%2F%40acme%2Fodd%2F1.0.0";
    let fixed = "fixed@patch:fixed@npm%3A1.0.0%3A%3A__archiveUrl=https%253A%252F%252Fnpm.example.com%252Ffixed#./fixed.patch::version=1.0.0&hash=abc123";
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("yarn.lock");
    let block = |range: &str, resolution: &str| {
        format!(
            "\n\"{range}\":\n  version: 1.0.0\n  resolution: \"{resolution}\"\n  languageName: node\n  linkType: hard\n"
        )
    };
    let header = "__metadata:\n  version: 8\n  cacheKey: 10c0\n";
    let blocks = [block("@acme/odd@npm:^1.0.0", odd), block(fixed, fixed)].concat();
    std::fs::write(&path, format!("{header}{blocks}")).unwrap();
    let manifest = make_manifest(
        &[
            ("@acme/odd", "^1.0.0"),
            ("fixed", fixed.strip_prefix("fixed@").unwrap()),
        ],
        &[],
    );
    let mut graph = parse(&path, &manifest).unwrap();
    let address = |graph: &LockfileGraph, key: &str| graph.packages[key].yarn_archive_url.clone();
    let recorded = "https://npm.example.com/download/@acme/odd/1.0.0";
    assert_eq!(
        address(&graph, "@acme/odd@1.0.0").as_deref(),
        Some(recorded)
    );
    let patched = address(&graph, "fixed@1.0.0");
    assert_eq!(patched.as_deref(), Some("https://npm.example.com/fixed"));

    let resolution = |graph: &LockfileGraph| {
        write_berry(&path, graph, &manifest).unwrap();
        let written = std::fs::read_to_string(&path).unwrap();
        let mut lines = written.lines();
        let line = lines.find(|line| line.starts_with("  resolution: \"@acme/odd@"));
        line.expect(&written).to_string()
    };
    assert_eq!(resolution(&graph), format!("  resolution: \"{odd}\""));

    for (url, kept) in [
        (recorded, true),
        ("https://npm.example.com/@acme/odd/-/odd-1.0.0.tgz", false),
        ("https://npm.example.com/@acme%2fodd/-/odd-1.0.0.tgz", false),
    ] {
        let pkg = graph.packages.get_mut("@acme/odd@1.0.0").unwrap();
        pkg.yarn_archive_url = None;
        pkg.tarball_url = Some(url.to_string());
        let plain = "@acme/odd@npm:1.0.0";
        let expected = if kept { odd } else { plain };
        assert_eq!(
            resolution(&graph),
            format!("  resolution: \"{expected}\""),
            "{url}"
        );
    }
}

#[test]
fn test_write_berry_roundtrips_patch_protocol() {
    let mut packages = BTreeMap::new();
    packages.insert(
        "is-number@7.0.0".to_string(),
        LockedPackage {
            name: "is-number".to_string(),
            version: "7.0.0".to_string(),
            dep_path: "is-number@7.0.0".to_string(),
            yarn_checksum: Some("10c0/patched".to_string()),
            ..Default::default()
        },
    );
    let graph = LockfileGraph {
        importers: {
            let mut m = BTreeMap::new();
            m.insert(
                ".".to_string(),
                vec![crate::DirectDep {
                    name: "is-number".to_string(),
                    dep_path: "is-number@7.0.0".to_string(),
                    dep_type: DepType::Production,
                    specifier: None,
                }],
            );
            m
        },
        packages,
        patched_dependencies: BTreeMap::from([(
            "is-number@7.0.0".to_string(),
            ".yarn/patches/is-number.patch".to_string(),
        )]),
        ..Default::default()
    };
    let manifest = make_manifest(
        &[(
            "is-number",
            "patch:is-number@npm%3A7.0.0#.yarn/patches/is-number.patch::version=7.0.0&hash=abc123",
        )],
        &[],
    );

    let out = tempfile::NamedTempFile::new().unwrap();
    write_berry(out.path(), &graph, &manifest).unwrap();
    let written = std::fs::read_to_string(out.path()).unwrap();
    let full_spec = "is-number@patch:is-number@npm%3A7.0.0#.yarn/patches/is-number.patch::version=7.0.0&hash=abc123";
    assert!(written.contains(full_spec));
    assert!(!written.contains(&format!(
        "is-number@patch:is-number@npm%3A7.0.0#.yarn/patches/is-number.patch, {full_spec}"
    )));

    let reparsed = parse(out.path(), &manifest).unwrap();
    assert_eq!(
        reparsed
            .patched_dependencies
            .get("is-number@7.0.0")
            .map(String::as_str),
        Some(".yarn/patches/is-number.patch")
    );
    assert_eq!(reparsed.importers["."][0].dep_path, "is-number@7.0.0");
}

/// `link:` deps are pure symlinks in berry's model, which means
/// the block must carry `linkType: soft` — writing `hard` makes
/// yarn's own linker try to copy/hardlink the target into the
/// virtual store on the next install. Registry packages (no
/// `local_source`) stay `hard`, the default.
#[test]
fn test_write_berry_link_type_soft_for_link_deps() {
    let mut packages = BTreeMap::new();
    packages.insert(
        "linked-pkg@1.0.0".to_string(),
        LockedPackage {
            name: "linked-pkg".to_string(),
            version: "1.0.0".to_string(),
            dep_path: "linked-pkg@1.0.0".to_string(),
            local_source: Some(LocalSource::Link(PathBuf::from("./vendor/linked-pkg"))),
            ..Default::default()
        },
    );
    packages.insert(
        "regular-pkg@2.0.0".to_string(),
        LockedPackage {
            name: "regular-pkg".to_string(),
            version: "2.0.0".to_string(),
            dep_path: "regular-pkg@2.0.0".to_string(),
            ..Default::default()
        },
    );
    let graph = LockfileGraph {
        importers: {
            let mut m = BTreeMap::new();
            m.insert(".".to_string(), vec![]);
            m
        },
        packages,
        ..Default::default()
    };
    let manifest = make_manifest(&[], &[]);

    let out = tempfile::NamedTempFile::new().unwrap();
    write_berry(out.path(), &graph, &manifest).unwrap();
    let written = std::fs::read_to_string(out.path()).unwrap();

    // The `link:` block gets `soft`; the registry block stays `hard`.
    // Block order is sorted by canonical key, so `linked-pkg`
    // comes before `regular-pkg` and each block's `linkType`
    // appears after its `languageName` line.
    let linked_idx = written.find("linked-pkg@").unwrap();
    let regular_idx = written.find("regular-pkg@").unwrap();
    let linked_block = &written[linked_idx..regular_idx];
    let regular_block = &written[regular_idx..];
    assert!(
        linked_block.contains("linkType: soft"),
        "link: block should be soft-linked:\n{linked_block}"
    );
    assert!(
        regular_block.contains("linkType: hard"),
        "registry block should be hard-linked:\n{regular_block}"
    );
}

#[test]
fn test_write_berry_roundtrips_portal_and_exec_protocols() {
    let portal_source = LocalSource::Portal(PathBuf::from("./packages/portal"));
    let exec_source = LocalSource::Exec(PathBuf::from("./scripts/generate-exec.js"));
    let mut packages = BTreeMap::new();
    packages.insert(
        portal_source.dep_path("portal-pkg"),
        LockedPackage {
            name: "portal-pkg".to_string(),
            version: "1.0.0".to_string(),
            dep_path: portal_source.dep_path("portal-pkg"),
            local_source: Some(portal_source),
            ..Default::default()
        },
    );
    packages.insert(
        exec_source.dep_path("exec-pkg"),
        LockedPackage {
            name: "exec-pkg".to_string(),
            version: "2.0.0".to_string(),
            dep_path: exec_source.dep_path("exec-pkg"),
            local_source: Some(exec_source),
            ..Default::default()
        },
    );
    let graph = LockfileGraph {
        importers: {
            let mut m = BTreeMap::new();
            m.insert(".".to_string(), vec![]);
            m
        },
        packages,
        ..Default::default()
    };
    let manifest = make_manifest(&[], &[]);

    let out = tempfile::NamedTempFile::new().unwrap();
    write_berry(out.path(), &graph, &manifest).unwrap();
    let written = std::fs::read_to_string(out.path()).unwrap();

    assert!(written.contains("portal-pkg@portal:./packages/portal"));
    assert!(written.contains("exec-pkg@exec:./scripts/generate-exec.js"));
    let portal_idx = written.find("portal-pkg@portal:").unwrap();
    let exec_idx = written.find("exec-pkg@exec:").unwrap();
    assert!(
        exec_idx < portal_idx,
        "expected exec block before portal block:\n{written}"
    );
    let portal_block = &written[portal_idx..];
    let exec_block = &written[exec_idx..portal_idx];
    assert!(portal_block.contains("linkType: soft"));
    assert!(exec_block.contains("linkType: hard"));
}

/// Header and `resolution:` both carry spec strings that may
/// contain backslashes (Windows-style `file:` paths) or embedded
/// quotes (patched-package descriptors). The writer must route
/// them through `quote_yaml_scalar` so the emitted YAML is
/// well-formed. We can't easily drive backslashes into the model
/// from a parsed berry file (berry itself doesn't emit them on
/// macOS/Linux), so we construct a package with a `file:` source
/// that contains a backslash directly and assert the output
/// escapes it and round-trips through `yaml_serde::from_str`.
#[test]
fn test_write_berry_escapes_resolution_and_header() {
    let mut packages = BTreeMap::new();
    packages.insert(
        "weird-pkg@1.0.0".to_string(),
        LockedPackage {
            name: "weird-pkg".to_string(),
            version: "1.0.0".to_string(),
            dep_path: "weird-pkg@1.0.0".to_string(),
            // A file: source whose path has a backslash. The
            // header and resolution both become
            // `weird-pkg@file:./a\b/c`; without escaping, the
            // raw backslash in the YAML string would be a
            // malformed escape.
            local_source: Some(LocalSource::Directory(PathBuf::from("./a\\b/c"))),
            ..Default::default()
        },
    );
    let graph = LockfileGraph {
        importers: {
            let mut m = BTreeMap::new();
            m.insert(".".to_string(), vec![]);
            m
        },
        packages,
        ..Default::default()
    };
    let manifest = make_manifest(&[], &[]);

    let out = tempfile::NamedTempFile::new().unwrap();
    write_berry(out.path(), &graph, &manifest).unwrap();
    let written = std::fs::read_to_string(out.path()).unwrap();

    // The emitted file must parse as YAML — any missing escape
    // blows up here instead of corrupting a real install.
    let _doc: yaml_serde::Value = yaml_serde::from_str(&written)
        .unwrap_or_else(|e| panic!("berry writer produced malformed YAML: {e}\n{written}"));
}

/// The berry writer emits the package's `bin:` map (yarn 4 carries it from
/// the manifest into the lockfile). It's modeled on `LockedPackage.bin` but
/// the berry reader never populates it, so a graph built from the registry —
/// where bins are real — must round-trip them through the writer. Empty-key
/// placeholders are skipped so they don't render as `"": …`.
#[test]
fn test_write_berry_emits_bin_map() {
    let mut packages = BTreeMap::new();
    packages.insert(
        "cli-tool@1.0.0".to_string(),
        LockedPackage {
            name: "cli-tool".to_string(),
            version: "1.0.0".to_string(),
            dep_path: "cli-tool@1.0.0".to_string(),
            bin: [
                ("cli-tool".to_string(), "./bin/cli.js".to_string()),
                // Empty-key placeholder (pnpm's hasBin collapse) — must not
                // render as `"": …`.
                (String::new(), "ignored".to_string()),
            ]
            .into_iter()
            .collect(),
            ..Default::default()
        },
    );
    let graph = LockfileGraph {
        importers: {
            let mut m = BTreeMap::new();
            m.insert(".".to_string(), vec![]);
            m
        },
        packages,
        ..Default::default()
    };
    let manifest = make_manifest(&[], &[]);

    let out = tempfile::NamedTempFile::new().unwrap();
    write_berry(out.path(), &graph, &manifest).unwrap();
    let written = std::fs::read_to_string(out.path()).unwrap();

    // `bin:` nested map with the executable, indented like the dep maps.
    assert!(
        written.contains("  bin:\n    cli-tool: ./bin/cli.js\n"),
        "berry writer must emit the bin map, got:\n{written}"
    );
    // Empty-key placeholder is dropped, not rendered as `"": …`.
    assert!(
        !written.contains("\"\":"),
        "empty-key bin placeholder must be skipped, got:\n{written}"
    );
    // Output stays valid YAML.
    let _doc: yaml_serde::Value = yaml_serde::from_str(&written)
        .unwrap_or_else(|e| panic!("berry writer produced malformed YAML: {e}\n{written}"));
}

/// Yarn v1's lockfile parser reads a leading `@` as the start of a
/// scoped-package token and requires the dependency-map key to be a
/// double-quoted string; a bare `@scope/name` key throws `Unknown
/// token … INVALID`. The classic writer must quote scoped keys inside
/// `dependencies:` (matching real yarn, which writes
/// `"@babel/helper-validator-identifier" "^7.x"`) while leaving plain
/// names unquoted. Regression test for the 0.0.34 conformance gate.
fn direct(name: &str, dep_path: &str, range: &str) -> crate::DirectDep {
    crate::DirectDep {
        name: name.to_string(),
        dep_path: dep_path.to_string(),
        dep_type: DepType::Production,
        specifier: Some(range.to_string()),
    }
}

#[test]
fn test_write_classic_quotes_scoped_dependency_keys() {
    let mut packages = BTreeMap::new();
    packages.insert(
        "parent@1.0.0".to_string(),
        LockedPackage {
            name: "parent".to_string(),
            version: "1.0.0".to_string(),
            dep_path: "parent@1.0.0".to_string(),
            dependencies: BTreeMap::from([
                (
                    "@babel/helper".to_string(),
                    "@babel/helper@7.0.0".to_string(),
                ),
                ("js-tokens".to_string(), "js-tokens@4.0.0".to_string()),
            ]),
            ..Default::default()
        },
    );
    packages.insert(
        "@babel/helper@7.0.0".to_string(),
        LockedPackage {
            name: "@babel/helper".to_string(),
            version: "7.0.0".to_string(),
            dep_path: "@babel/helper@7.0.0".to_string(),
            ..Default::default()
        },
    );
    packages.insert(
        "js-tokens@4.0.0".to_string(),
        LockedPackage {
            name: "js-tokens".to_string(),
            version: "4.0.0".to_string(),
            dep_path: "js-tokens@4.0.0".to_string(),
            ..Default::default()
        },
    );
    let graph = LockfileGraph {
        importers: BTreeMap::from([(
            ".".to_string(),
            vec![direct("parent", "parent@1.0.0", "1.0.0")],
        )]),
        packages,
        ..Default::default()
    };
    let manifest = make_manifest(&[("parent", "1.0.0")], &[]);

    let out = tempfile::NamedTempFile::new().unwrap();
    write_classic(out.path(), &graph, &manifest).unwrap();
    let written = std::fs::read_to_string(out.path()).unwrap();

    // Scoped key quoted, bare key not — exactly as yarn v1 emits them.
    assert!(
        written.contains("    \"@babel/helper\" \"7.0.0\"\n"),
        "scoped dep key must be quoted:\n{written}"
    );
    assert!(
        written.contains("    js-tokens \"4.0.0\"\n"),
        "bare dep key must stay unquoted:\n{written}"
    );
    // The unquoted `@…` form that yarn v1 rejects must not appear.
    assert!(
        !written.contains("    @babel/helper "),
        "unquoted scoped dep key would break yarn v1:\n{written}"
    );
}

/// A `file:` local-source package is keyed by the protocol descriptor
/// its consumer declared (`local-utils@file:./local-pkg`), carries a
/// `version` but no `resolved`/`integrity`, and the header uses the
/// manifest's literal range (preserving the `./`) so yarn v1's
/// `--frozen-lockfile` reconciliation against package.json matches.
/// Keying it `name@version` or dropping the `./` makes yarn demand a
/// rewrite. Regression test for the 0.0.34 conformance gate.
#[test]
fn test_write_classic_file_dep_header_and_no_resolved() {
    let source = LocalSource::Directory(PathBuf::from("local-pkg"));
    let local = direct(
        "local-utils",
        &source.dep_path("local-utils"),
        "file:local-pkg",
    );
    let mut packages = BTreeMap::new();
    packages.insert(
        source.dep_path("local-utils"),
        LockedPackage {
            name: "local-utils".to_string(),
            version: "1.0.0".to_string(),
            // A stray integrity must be suppressed for local sources.
            integrity: Some("sha512-should-not-appear".to_string()),
            dep_path: source.dep_path("local-utils"),
            local_source: Some(source),
            ..Default::default()
        },
    );
    let graph = LockfileGraph {
        importers: BTreeMap::from([(".".to_string(), vec![local])]),
        packages,
        ..Default::default()
    };
    // Manifest declares the canonical `file:./local-pkg` range; the
    // header must reproduce it verbatim, leading `./` and all.
    let manifest = make_manifest(&[("local-utils", "file:./local-pkg")], &[]);

    let out = tempfile::NamedTempFile::new().unwrap();
    write_classic(out.path(), &graph, &manifest).unwrap();
    let written = std::fs::read_to_string(out.path()).unwrap();

    assert!(
        written.contains("\"local-utils@file:./local-pkg\":\n"),
        "file: block must be keyed by the declared protocol range:\n{written}"
    );
    assert!(
        written.contains("  version \"1.0.0\"\n"),
        "file: block must carry its version:\n{written}"
    );
    assert!(
        !written.contains("integrity"),
        "file: block must not carry a registry integrity:\n{written}"
    );
    assert!(
        !written.contains("\"local-utils@1.0.0\""),
        "file: block must not be keyed name@version:\n{written}"
    );
}

// A hosted git dep (npm `resolved: git+ssh://…#<40-char-sha>`) must be
// keyed by the ORIGINAL git descriptor the manifest declared
// (`ms@vercel/ms#4ff48cec`), with a codeload `resolved` line — exactly
// what real yarn v1 writes. Keying it by the expanded resolved URL makes
// `yarn install --frozen-lockfile` reject the file (it can't match the
// manifest's range), so the recovered descriptor is load-bearing.
#[test]
fn test_write_classic_git_dep_uses_declared_descriptor_and_codeload_resolved() {
    let git = crate::GitSource {
        url: "ssh://git@github.com/vercel/ms.git".to_string(),
        committish: Some("4ff48cec099f0514c3e9bbca18706c9c21122bfb".to_string()),
        resolved: "4ff48cec099f0514c3e9bbca18706c9c21122bfb".to_string(),
        integrity: None,
        subpath: None,
    };
    let source = LocalSource::Git(git);
    // The manifest declares the GitHub shorthand; the block header must
    // reproduce it, not the expanded ssh url.
    let declared = "vercel/ms#4ff48cec";
    let ms = crate::DirectDep {
        name: "ms".to_string(),
        dep_path: source.dep_path("ms"),
        dep_type: DepType::Production,
        specifier: Some(declared.to_string()),
    };
    let mut packages = BTreeMap::new();
    packages.insert(
        source.dep_path("ms"),
        LockedPackage {
            name: "ms".to_string(),
            version: "4.0.0".to_string(),
            dep_path: source.dep_path("ms"),
            local_source: Some(source),
            ..Default::default()
        },
    );
    let graph = LockfileGraph {
        importers: BTreeMap::from([(".".to_string(), vec![ms])]),
        packages,
        ..Default::default()
    };
    let manifest = make_manifest(&[("ms", declared)], &[]);

    let out = tempfile::NamedTempFile::new().unwrap();
    write_classic(out.path(), &graph, &manifest).unwrap();
    let written = std::fs::read_to_string(out.path()).unwrap();

    assert!(
        written.contains("ms@vercel/ms#4ff48cec:\n"),
        "git block must be keyed by the declared descriptor:\n{written}"
    );
    assert!(
        written.contains(
            "  resolved \"https://codeload.github.com/vercel/ms/tar.gz/\
             4ff48cec099f0514c3e9bbca18706c9c21122bfb\"\n"
        ),
        "git block must carry the codeload resolved URL:\n{written}"
    );
    assert!(
        !written.contains("ssh://git@github.com"),
        "the expanded ssh url must not leak into the block header or resolved:\n{written}"
    );
}

/// Whatever a git dependency asks for, its entry has the commit it was locked to, at
/// the address yarn fetches such a declaration from.
#[test]
fn test_write_classic_pins_a_git_dependency_to_its_commit() {
    let commit = "4ff48cec099f0514c3e9bbca18706c9c21122bfb";
    let archive = format!("https://codeload.github.com/vercel/ms/tar.gz/{commit}");
    for (declared, locked, resolved) in [
        ("vercel/ms#main", commit, archive),
        (
            "vercel/ms#main",
            "4ff48ce",
            "git+https://github.com/vercel/ms.git#4ff48ce".to_string(),
        ),
        (
            "https://github.com/vercel/ms#main",
            commit,
            format!("https://github.com/vercel/ms#{commit}"),
        ),
        (
            "git+https://github.com/vercel/ms.git",
            commit,
            format!("git+https://github.com/vercel/ms.git#{commit}"),
        ),
    ] {
        let source = LocalSource::Git(crate::GitSource {
            url: "https://github.com/vercel/ms.git".to_string(),
            committish: Some("main".to_string()),
            resolved: locked.to_string(),
            integrity: None,
            subpath: None,
        });
        let ms = LockedPackage {
            name: "ms".to_string(),
            version: "2.1.3".to_string(),
            dep_path: source.dep_path("ms"),
            local_source: Some(source),
            ..Default::default()
        };
        let direct = crate::DirectDep {
            name: "ms".to_string(),
            dep_path: ms.dep_path.clone(),
            dep_type: DepType::Production,
            specifier: Some(declared.to_string()),
        };
        let graph = LockfileGraph {
            importers: BTreeMap::from([(".".to_string(), vec![direct])]),
            packages: BTreeMap::from([(ms.dep_path.clone(), ms)]),
            ..Default::default()
        };
        let out = tempfile::NamedTempFile::new().unwrap();
        write_classic(out.path(), &graph, &make_manifest(&[("ms", declared)], &[])).unwrap();
        let written = std::fs::read_to_string(out.path()).unwrap();
        assert!(
            written.contains(&format!("  resolved \"{resolved}\"\n")),
            "{declared} at {locked}:\n{written}"
        );
    }
}

/// Two projects on two refs of a repository keep the commit each has, and a third that
/// spells the first ref as a shorthand gets that commit's archive.
#[test]
fn test_write_classic_gives_each_git_specifier_its_own_commit() {
    let url = "https://github.com/acme/repo.git";
    let (v1, v2) = ("a".repeat(40), "b".repeat(40));
    let [first, second] = [&v1, &v2].map(|commit| {
        let source = LocalSource::Git(crate::GitSource {
            url: url.to_string(),
            committish: None,
            resolved: commit.clone(),
            integrity: None,
            subpath: None,
        });
        LockedPackage {
            name: "repo".to_string(),
            version: "1.0.0".to_string(),
            dep_path: source.dep_path("repo"),
            local_source: Some(source),
            ..Default::default()
        }
    });
    let importer = |package: &LockedPackage, range: &str| {
        vec![crate::DirectDep {
            name: "repo".to_string(),
            dep_path: package.dep_path.clone(),
            dep_type: DepType::Production,
            specifier: Some(range.to_string()),
        }]
    };
    let declared = format!("{url}#v1");
    let graph = LockfileGraph {
        importers: BTreeMap::from([
            (".".to_string(), importer(&first, &declared)),
            ("a".to_string(), importer(&second, &format!("{url}#v2"))),
            ("b".to_string(), importer(&first, "acme/repo#v1")),
        ]),
        packages: [first, second].map(|p| (p.dep_path.clone(), p)).into(),
        ..Default::default()
    };
    let out = tempfile::NamedTempFile::new().unwrap();
    write_classic(
        out.path(),
        &graph,
        &make_manifest(&[("repo", &declared)], &[]),
    )
    .unwrap();
    let written = std::fs::read_to_string(out.path()).unwrap();
    let (_, entries) = written.split_once("\n\n\n").unwrap();
    let expected = format!(
        r#"repo@acme/repo#v1:
  version "1.0.0"
  resolved "https://codeload.github.com/acme/repo/tar.gz/{v1}"

"repo@{url}#v1":
  version "1.0.0"
  resolved "{url}#{v1}"

"repo@{url}#v2":
  version "1.0.0"
  resolved "{url}#{v2}"
"#
    );
    assert_eq!(entries, expected);
}

/// yarn answers one pattern with one version, the first asked for. A package that got
/// another one asks for that exactly. A project can't, and what only its version needs is
/// left out. yarn links a project itself unless it is asked for by its path, and refuses
/// a version that is none.
#[test]
fn test_write_classic_lists_what_yarn_looks_up() {
    let locked = |name: &str, version: &str| LockedPackage {
        name: name.to_string(),
        version: version.to_string(),
        dep_path: format!("{name}@{version}"),
        ..Default::default()
    };
    let project = |name: &str| LockedPackage {
        local_source: Some(LocalSource::Link(format!("packages/{name}").into())),
        ..locked(name, "1.0.0")
    };
    let url = "https://example.com/archive.tgz";
    let archive = LocalSource::RemoteTarball(crate::RemoteTarballSource {
        url: url.to_string(),
        integrity: String::new(),
        git_hosted: false,
    });
    let repo = |commit: &str| {
        let source = LocalSource::Git(crate::GitSource {
            url: "https://git.example.com/repo".to_string(),
            committish: Some("main".to_string()),
            resolved: commit.repeat(40),
            integrity: None,
            subpath: None,
        });
        LockedPackage {
            dep_path: source.dep_path("repo"),
            local_source: Some(source),
            ..locked("repo", "1.0.0")
        }
    };
    let repo_edge = |commit: &str| repo(commit).dep_path["repo@".len()..].to_string();
    let declared = BTreeMap::from([
        ("leaf".to_string(), "^1.0.0".to_string()),
        (
            "repo".to_string(),
            "git+https://git.example.com/repo#main".to_string(),
        ),
    ]);
    let packages = [
        locked("dup", "1.1.0"),
        LockedPackage {
            dependencies: BTreeMap::from([("unasked".to_string(), "1.0.0".to_string())]),
            ..locked("dup", "1.2.0")
        },
        locked("unasked", "1.0.0"),
        LockedPackage {
            alias_of: Some("real".to_string()),
            ..locked("alias", "1.0.0")
        },
        LockedPackage {
            dependencies: BTreeMap::from([
                ("alias".to_string(), "1.0.0".to_string()),
                ("leaf".to_string(), "1.0.0".to_string()),
                ("repo".to_string(), repo_edge("1")),
            ]),
            declared_dependencies: declared.clone(),
            ..locked("parent", "1.0.0")
        },
        LockedPackage {
            dependencies: BTreeMap::from([
                ("leaf".to_string(), "1.1.0".to_string()),
                ("repo".to_string(), repo_edge("2")),
            ]),
            declared_dependencies: declared.clone(),
            ..locked("second", "1.0.0")
        },
        locked("leaf", "1.0.0"),
        locked("leaf", "1.1.0"),
        repo("1"),
        repo("2"),
        LockedPackage {
            local_source: Some(archive),
            ..locked("archive", url)
        },
        LockedPackage {
            local_source: Some(LocalSource::Tarball("vendor/local.tgz".into())),
            integrity: Some("sha512-local".to_string()),
            ..locked("local", "1.0.0")
        },
        // yarn reads its `package.json`, so no entry can ask for the other version.
        LockedPackage {
            local_source: Some(LocalSource::Directory("vendor/folder".into())),
            dependencies: BTreeMap::from([("leaf".to_string(), "1.1.0".to_string())]),
            declared_dependencies: declared.clone(),
            ..locked("folder", "1.0.0")
        },
        project("by-path"),
        project("by-range"),
    ];
    let root = [
        ("dup", "1.1.0", "^1.0.0"),
        ("parent", "1.0.0", "^1.0.0"),
        ("second", "1.0.0", "^1.0.0"),
        ("archive", url, url),
        ("by-path", "1.0.0", "file:packages/by-path"),
        ("folder", "1.0.0", "file:vendor/folder"),
        ("local", "1.0.0", "file:./vendor/local.tgz"),
    ];
    let member = [("dup", "1.2.0", "^1.0.0"), ("by-range", "1.0.0", "^1.0.0")];
    let importer = |deps: &[(&str, &str, &str)]| {
        let deps = deps
            .iter()
            .map(|(name, version, range)| direct(name, &format!("{name}@{version}"), range));
        deps.collect::<Vec<_>>()
    };
    let graph = LockfileGraph {
        importers: BTreeMap::from([
            (".".to_string(), importer(&root)),
            ("packages/by-path".to_string(), importer(&member)),
            ("packages/by-range".to_string(), vec![]),
        ]),
        packages: packages.map(|pkg| (pkg.dep_path.clone(), pkg)).into(),
        ..Default::default()
    };
    let manifest = make_manifest(&root.map(|(name, _, range)| (name, range)), &[]);

    let out = tempfile::NamedTempFile::new().unwrap();
    write_classic(out.path(), &graph, &manifest).unwrap();
    let written = std::fs::read_to_string(out.path()).unwrap();
    let (_, entries) = written.split_once("\n\n\n").unwrap();
    let expected = r#""alias@npm:real@1.0.0":
  version "1.0.0"

"archive@https://example.com/archive.tgz":
  version "0.0.0"
  resolved "https://example.com/archive.tgz"

"by-path@file:packages/by-path":
  version "1.0.0"

dup@^1.0.0:
  version "1.1.0"

"folder@file:vendor/folder":
  version "1.0.0"
  dependencies:
    leaf "^1.0.0"

leaf@1.1.0:
  version "1.1.0"

leaf@^1.0.0:
  version "1.0.0"

"local@file:./vendor/local.tgz":
  version "1.0.0"
  resolved "file:./vendor/local.tgz"
  integrity sha512-local

parent@^1.0.0:
  version "1.0.0"
  dependencies:
    alias "npm:real@1.0.0"
    leaf "^1.0.0"
    repo "git+https://git.example.com/repo#main"

"repo@git+https://git.example.com/repo#<2>":
  version "1.0.0"
  resolved "git+https://git.example.com/repo#<2>"

"repo@git+https://git.example.com/repo#main":
  version "1.0.0"
  resolved "git+https://git.example.com/repo#<1>"

second@^1.0.0:
  version "1.0.0"
  dependencies:
    leaf "1.1.0"
    repo "git+https://git.example.com/repo#<2>"
"#
    .replace("<1>", &"1".repeat(40))
    .replace("<2>", &"2".repeat(40));
    assert_eq!(entries, expected);
}

/// yarn installs no peers: an edge to one is left out, and with it what only that edge
/// asked for. A name a package declares as its dependency too stays.
#[test]
fn test_write_classic_leaves_peers_out() {
    let edges = |names: &[(&str, &str)]| -> BTreeMap<String, String> {
        let edges = names.iter();
        edges
            .map(|(name, range)| (name.to_string(), range.to_string()))
            .collect()
    };
    let locked = |name: &str, version: &str, peers: &str| LockedPackage {
        name: name.to_string(),
        version: version.to_string(),
        dep_path: format!("{name}@{version}{peers}"),
        ..Default::default()
    };
    let widget = |react: &str| LockedPackage {
        dependencies: edges(&[("react", react), ("both", "1.0.0"), ("extra", "1.0.0")]),
        declared_dependencies: edges(&[("both", "^1.0.0")]),
        declared_dependencies_known: true,
        peer_dependencies: edges(&[("react", "*"), ("both", "*"), ("extra", "*")]),
        ..locked("widget", "1.0.0", &format!("(react@{react})"))
    };
    let packages = [
        widget("17.0.0"),
        widget("18.0.0"),
        locked("react", "17.0.0", ""),
        locked("react", "18.0.0", ""),
        locked("both", "1.0.0", ""),
        locked("extra", "1.0.0", ""),
    ];
    let project = |react: &str| {
        vec![
            direct("react", &format!("react@{react}"), react),
            direct("widget", &format!("widget@1.0.0(react@{react})"), "^1.0.0"),
        ]
    };
    let graph = LockfileGraph {
        importers: BTreeMap::from([
            ("a".to_string(), project("17.0.0")),
            ("b".to_string(), project("18.0.0")),
        ]),
        packages: packages.map(|pkg| (pkg.dep_path.clone(), pkg)).into(),
        ..Default::default()
    };
    let out = tempfile::NamedTempFile::new().unwrap();
    write_classic(out.path(), &graph, &make_manifest(&[], &[])).unwrap();
    let written = std::fs::read_to_string(out.path()).unwrap();
    let (_, entries) = written.split_once("\n\n\n").unwrap();
    let expected = r#"both@^1.0.0:
  version "1.0.0"

react@17.0.0:
  version "17.0.0"

react@18.0.0:
  version "18.0.0"

widget@^1.0.0:
  version "1.0.0"
  dependencies:
    both "^1.0.0"
"#;
    assert_eq!(entries, expected);
}

/// A resolution can name the dependencies of one package, and gets the version that
/// those are locked to.
#[test]
fn a_resolution_is_locked_to_what_the_dependencies_it_names_have() {
    let locked = |name: &str, version: &str, leaf: Option<&str>| {
        let edges = |to: Option<&str>| to.map(|to| ("leaf".to_string(), to.to_string()));
        let package = LockedPackage {
            name: name.to_string(),
            version: version.to_string(),
            dep_path: format!("{name}@{version}"),
            dependencies: edges(leaf).into_iter().collect(),
            declared_dependencies: edges(leaf.and(Some("^1.0.0"))).into_iter().collect(),
            declared_dependencies_known: true,
            ..Default::default()
        };
        (package.dep_path.clone(), package)
    };
    let packages = BTreeMap::from([
        locked("@s/old", "1.0.0", Some("1.1.0")),
        locked("new", "1.0.0", Some("1.2.0")),
        locked("leaf", "1.1.0", None),
        locked("leaf", "1.2.0", None),
        locked("leaf", "1.3.0", None),
    ]);
    let deps = [("@s/old", "1.0.0"), ("new", "1.0.0"), ("leaf", "1.3.0")];
    let direct = deps.map(|(name, version)| crate::DirectDep {
        name: name.to_string(),
        dep_path: format!("{name}@{version}"),
        dep_type: DepType::Production,
        specifier: Some(version.to_string()),
    });
    let dir = tempfile::tempdir().unwrap();
    let written = |importer: &str, resolutions: &[(&str, &str)]| {
        let mut manifest = make_manifest(&deps, &[]);
        let project = dir.path().join(importer);
        std::fs::create_dir_all(&project).unwrap();
        let json = serde_json::to_string(&manifest).unwrap();
        std::fs::write(project.join("package.json"), json).unwrap();
        let rules = resolutions.iter();
        let rules = rules.map(|(key, target)| (key.to_string(), (*target).into()));
        let rules = serde_json::Value::Object(rules.collect());
        manifest.extra.insert("resolutions".to_string(), rules);
        let graph = LockfileGraph {
            importers: BTreeMap::from([(importer.to_string(), direct.to_vec())]),
            packages: packages.clone(),
            ..Default::default()
        };
        let path = dir.path().join("yarn.lock");
        write_classic(&path, &graph, &manifest).unwrap();
        std::fs::read_to_string(&path).unwrap()
    };
    for (importer, resolutions, expected) in [
        (".", &[("@s/old/leaf", "1.x")][..], "1.1.0"),
        (".", &[("@s/*/leaf", "1.x")], "1.1.0"),
        (".", &[("**/@s/old/**/leaf", "1.x")], "1.1.0"),
        (".", &[("new/leaf", "1.x")], "1.2.0"),
        // The root's own dependency is not up for resolution.
        (".", &[("leaf", "1.x")], "1.2.0"),
        // The first that names a dependency decides it.
        (".", &[("new/leaf", "^1.2.0"), ("leaf", "1.x")], "1.1.0"),
        // One that names none is looked up as well.
        (".", &[("gone/leaf", "1.x")], "1.3.0"),
        // Below a member a path has to open with `**`.
        ("a", &[("**/@s/old/leaf", "1.x")], "1.1.0"),
        ("a", &[("@s/old/leaf", "1.x")], "1.3.0"),
        ("a", &[("leaf", "1.x")], "1.3.0"),
    ] {
        let written = written(importer, resolutions);
        let mut blocks = written.split("\n\n");
        let block = blocks
            .find(|block| block.contains("leaf@1.x"))
            .expect(&written);
        assert!(
            block.contains(&format!("version \"{expected}\"")),
            "{importer} {resolutions:?}:\n{written}"
        );
    }
}

/// A path is listed as yarn spells it, from the root, whichever project or folder
/// declares it.
#[test]
fn test_write_classic_spells_paths_from_the_root() {
    let folder = |name: &str, dependencies: &[(&str, &str)]| {
        let source = LocalSource::Directory(PathBuf::from(name));
        LockedPackage {
            name: name.to_string(),
            version: "1.0.0".to_string(),
            dep_path: source.dep_path(name),
            dependencies: dependencies
                .iter()
                .map(|(name, _)| {
                    let source = LocalSource::Directory(PathBuf::from(name));
                    let tail = source.dep_path(name).replacen(&format!("{name}@"), "", 1);
                    (name.to_string(), tail)
                })
                .collect(),
            declared_dependencies: dependencies
                .iter()
                .map(|(name, range)| (name.to_string(), range.to_string()))
                .collect(),
            declared_dependencies_known: true,
            local_source: Some(source),
            ..Default::default()
        }
    };
    let packages = [
        folder("outer", &[("inner", "file:../inner")]),
        folder("inner", &[]),
    ];
    let outer = direct("outer", &packages[0].dep_path, "file:../../outer");
    let graph = LockfileGraph {
        importers: BTreeMap::from([("packages/a".to_string(), vec![outer])]),
        packages: packages.map(|pkg| (pkg.dep_path.clone(), pkg)).into(),
        ..Default::default()
    };
    let out = tempfile::NamedTempFile::new().unwrap();
    write_classic(out.path(), &graph, &make_manifest(&[], &[])).unwrap();
    let written = std::fs::read_to_string(out.path()).unwrap();
    let (_, entries) = written.split_once("\n\n\n").unwrap();
    let expected = r#""inner@file:inner":
  version "1.0.0"

"outer@file:outer":
  version "1.0.0"
  dependencies:
    inner "file:inner"
"#;
    assert_eq!(entries, expected);
}

/// A converted lockfile is what yarn 1.22 writes for the same versions: a plain
/// `yarn install` leaves this one as it is.
#[test]
fn test_write_classic_byte_identical_to_yarn() {
    let manifest = make_manifest(
        &[
            ("@types/ms", "^2.1.0"),
            ("jsonfile", "^6.1.0"),
            ("loose-envify", "^1.4.0"),
            ("sv", "npm:semver@^7.6.3"),
        ],
        &[],
    );
    let source = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/yarn-classic.package-lock.json");
    let graph = crate::npm::parse(&source, &manifest).unwrap();
    let out = tempfile::NamedTempFile::new().unwrap();
    write_classic(out.path(), &graph, &manifest).unwrap();
    let yarns = include_str!("../../tests/fixtures/yarn-classic.lock").replace("\r\n", "\n");
    assert_eq!(std::fs::read_to_string(out.path()).unwrap(), yarns);
}

/// yarn locks to a repository only what is declared as one, so a range that an override
/// sent there is refused.
#[test]
fn test_write_classic_git_dep_without_declared_descriptor_is_refused() {
    let git = crate::GitSource {
        url: "ssh://git@github.com/vercel/ms.git".to_string(),
        committish: Some("4ff48cec099f0514c3e9bbca18706c9c21122bfb".to_string()),
        resolved: "4ff48cec099f0514c3e9bbca18706c9c21122bfb".to_string(),
        integrity: None,
        subpath: None,
    };
    let source = LocalSource::Git(git);
    let ms = direct("ms", &source.dep_path("ms"), "^2.0.0");
    let mut packages = BTreeMap::new();
    packages.insert(
        source.dep_path("ms"),
        LockedPackage {
            name: "ms".to_string(),
            version: "4.0.0".to_string(),
            dep_path: source.dep_path("ms"),
            local_source: Some(source),
            ..Default::default()
        },
    );
    let graph = LockfileGraph {
        importers: BTreeMap::from([(".".to_string(), vec![ms])]),
        packages,
        ..Default::default()
    };
    let manifest = make_manifest(&[("ms", "^2.0.0")], &[]);

    let out = tempfile::NamedTempFile::new().unwrap();
    let err = write_classic(out.path(), &graph, &manifest).unwrap_err();
    let msg = err.to_string();
    assert!(
        msg.contains("ms") && msg.contains("git dependency"),
        "the refusal must name the dep and explain the git-conversion limit, got: {msg}"
    );
}

/// yarn can't install a directory of a repository: it would install the root under that
/// package's name.
#[test]
fn test_write_classic_refuses_a_git_directory() {
    for declared in [
        "git+https://git.example.com/mono.git#v1&path:/packages/ui",
        "github:org/mono#v1&path:/packages/ui",
    ] {
        let (url, committish, subpath) = crate::parse_git_spec(declared).unwrap();
        let source = LocalSource::Git(crate::GitSource {
            url,
            committish,
            resolved: "4ff48cec099f0514c3e9bbca18706c9c21122bfb".to_string(),
            integrity: None,
            subpath,
        });
        let ui = LockedPackage {
            name: "ui".to_string(),
            version: "1.0.0".to_string(),
            dep_path: source.dep_path("ui"),
            local_source: Some(source),
            ..Default::default()
        };
        let dependency = direct("ui", &ui.dep_path, declared);
        let graph = LockfileGraph {
            importers: BTreeMap::from([(".".to_string(), vec![dependency])]),
            packages: BTreeMap::from([(ui.dep_path.clone(), ui)]),
            ..Default::default()
        };
        let out = tempfile::NamedTempFile::new().unwrap();
        let manifest = make_manifest(&[("ui", declared)], &[]);
        let message = write_classic(out.path(), &graph, &manifest)
            .unwrap_err()
            .to_string();
        assert!(message.contains("`packages/ui`"), "{message}");
    }
}

// A hosted-git dependency the resolver fetched through a codeload archive
// (or that pnpm v9+ recorded the same way) arrives as a
// `RemoteTarball { git_hosted: true }`, NOT a `LocalSource::Git`. The yarn
// classic writer must still key it by the declared git spec with a
// `resolved "<codeload tarball URL>"` line and the real semver `version` —
// keying it by the tarball URL with `version "0.0.0"` (the old local-source
// fallback) makes `yarn install --frozen-lockfile` reject the file. This is
// the shape the `nub pm use yarn` conversion actually feeds the writer (its
// graph comes from the pnpm reader), so it is the real-world path.
#[test]
fn test_write_classic_git_hosted_tarball_echoes_declared_git_url_resolved() {
    let sha = "1c6264b795492e8fdecbc82cb8802fcfbfc08d26";
    let source = LocalSource::RemoteTarball(crate::RemoteTarballSource {
        url: format!("https://codeload.github.com/vercel/ms/tar.gz/{sha}"),
        // pnpm's codeload resolution carries no integrity; even when one is
        // present, yarn v1 keys off `resolved`, not `integrity`.
        integrity: String::new(),
        git_hosted: true,
    });
    // The manifest declares the full git+https spec; the block header must
    // reproduce it verbatim (what yarn matches against on a frozen install).
    let declared = format!("git+https://github.com/vercel/ms.git#{sha}");
    let ms = crate::DirectDep {
        name: "ms".to_string(),
        dep_path: source.dep_path("ms"),
        dep_type: DepType::Production,
        specifier: Some(declared.clone()),
    };
    let mut packages = BTreeMap::new();
    packages.insert(
        source.dep_path("ms"),
        LockedPackage {
            name: "ms".to_string(),
            version: "2.1.3".to_string(),
            dep_path: source.dep_path("ms"),
            local_source: Some(source),
            ..Default::default()
        },
    );
    let graph = LockfileGraph {
        importers: BTreeMap::from([(".".to_string(), vec![ms])]),
        packages,
        ..Default::default()
    };
    let manifest = make_manifest(&[("ms", &declared)], &[]);

    let out = tempfile::NamedTempFile::new().unwrap();
    write_classic(out.path(), &graph, &manifest).unwrap();
    let written = std::fs::read_to_string(out.path()).unwrap();

    assert!(
        written.contains(&format!("\"ms@{declared}\":\n")),
        "git block must be keyed by the declared git spec, not the tarball URL:\n{written}"
    );
    assert!(
        written.contains("  version \"2.1.3\"\n"),
        "git block must carry the real semver, not `0.0.0`:\n{written}"
    );
    // A `git+https://…#<sha>` URL declaration is echoed VERBATIM as
    // `resolved` (yarn's GitFetcher needs the commit on the URL fragment);
    // a codeload tarball would make yarn fail `Commit hash required`.
    assert!(
        written.contains(&format!("  resolved \"{declared}\"\n")),
        "a git+https URL declaration must echo verbatim as resolved:\n{written}"
    );
}

// End-to-end of the actual `nub pm use yarn` conversion path: parse a real
// pnpm v9 lockfile (where a git dep is recorded as a codeload tarball with
// the declared git spec on the importer `specifier`) and write it as a yarn
// v1 lockfile. The two git deps in the fixture cover both spellings real
// pnpm preserves: a `github:owner/repo#tag` shorthand and a
// `git+https://…#<sha>` URL. The output must match what real yarn 1.x
// writes — declared-spec keys, real versions, codeload `resolved` URLs.
#[test]
fn pnpm_v9_codeload_git_deps_convert_to_accepted_yarn_classic() {
    let pnpm_lock = r#"lockfileVersion: '9.0'

settings:
  autoInstallPeers: true
  excludeLinksFromLockfile: false

importers:

  .:
    dependencies:
      is-number:
        specifier: github:jonschlinkert/is-number#7.0.0
        version: https://codeload.github.com/jonschlinkert/is-number/tar.gz/98e8ff1da1a89f93d1397a24d7413ed15421c139
      ms:
        specifier: git+https://github.com/vercel/ms.git#1c6264b795492e8fdecbc82cb8802fcfbfc08d26
        version: https://codeload.github.com/vercel/ms/tar.gz/1c6264b795492e8fdecbc82cb8802fcfbfc08d26

packages:

  is-number@https://codeload.github.com/jonschlinkert/is-number/tar.gz/98e8ff1da1a89f93d1397a24d7413ed15421c139:
    resolution: {tarball: https://codeload.github.com/jonschlinkert/is-number/tar.gz/98e8ff1da1a89f93d1397a24d7413ed15421c139}
    version: 7.0.0
    engines: {node: '>=0.12.0'}

  ms@https://codeload.github.com/vercel/ms/tar.gz/1c6264b795492e8fdecbc82cb8802fcfbfc08d26:
    resolution: {tarball: https://codeload.github.com/vercel/ms/tar.gz/1c6264b795492e8fdecbc82cb8802fcfbfc08d26}
    version: 2.1.3

snapshots:

  is-number@https://codeload.github.com/jonschlinkert/is-number/tar.gz/98e8ff1da1a89f93d1397a24d7413ed15421c139: {}

  ms@https://codeload.github.com/vercel/ms/tar.gz/1c6264b795492e8fdecbc82cb8802fcfbfc08d26: {}
"#;
    let pnpm_path = tempfile::Builder::new()
        .suffix("-pnpm-lock.yaml")
        .tempfile()
        .unwrap();
    std::fs::write(pnpm_path.path(), pnpm_lock).unwrap();
    let graph = crate::pnpm::parse(pnpm_path.path()).unwrap();

    let manifest = make_manifest(
        &[
            ("is-number", "github:jonschlinkert/is-number#7.0.0"),
            (
                "ms",
                "git+https://github.com/vercel/ms.git#1c6264b795492e8fdecbc82cb8802fcfbfc08d26",
            ),
        ],
        &[],
    );

    let out = tempfile::NamedTempFile::new().unwrap();
    write_classic(out.path(), &graph, &manifest).unwrap();
    let written = std::fs::read_to_string(out.path()).unwrap();

    // `github:` shorthand → declared-spec key, real version, codeload tarball.
    assert!(
        written.contains("\"is-number@github:jonschlinkert/is-number#7.0.0\":\n"),
        "is-number must be keyed by its declared github: spec:\n{written}"
    );
    assert!(
        written.contains(
            "  resolved \"https://codeload.github.com/jonschlinkert/is-number/tar.gz/\
             98e8ff1da1a89f93d1397a24d7413ed15421c139\"\n"
        ),
        "is-number must carry its codeload resolved URL:\n{written}"
    );
    // `git+https://…#<sha>` URL → declared-spec key, and `resolved` echoed
    // verbatim (NOT a codeload tarball — yarn's GitFetcher needs the commit
    // on the URL fragment, else `Invariant Violation: Commit hash required`).
    assert!(
        written.contains(
            "\"ms@git+https://github.com/vercel/ms.git#\
             1c6264b795492e8fdecbc82cb8802fcfbfc08d26\":\n"
        ),
        "ms must be keyed by its declared git+https spec:\n{written}"
    );
    assert!(
        written.contains(
            "  resolved \"git+https://github.com/vercel/ms.git#\
             1c6264b795492e8fdecbc82cb8802fcfbfc08d26\"\n"
        ),
        "ms (git+https URL form) must echo its declared URL verbatim as resolved:\n{written}"
    );
    assert!(
        written.contains("  version \"7.0.0\"\n") && written.contains("  version \"2.1.3\"\n"),
        "both git deps must carry their real semver, not `0.0.0`:\n{written}"
    );
    assert!(
        !written.contains("@https://codeload"),
        "no git dep may be keyed by the codeload tarball URL:\n{written}"
    );
}

/// A yarn v1 yarn.lock is a flat resolution list with no workspace
/// structure — converting a yarn-SOURCE workspace must reconstruct each
/// member importer from the root manifest's `workspaces` globs plus the
/// on-disk member package.json files, or the target PM frozen-rejects
/// (pnpm ERR_PNPM_OUTDATED_LOCKFILE, npm "Missing" members, bun
/// "lockfile had changes"). Regression guard for the yarn-source
/// conversion legs of `tests/conversion/run.sh` (empty-root-importer).
#[test]
fn classic_reconstructs_workspace_members_from_globs_and_disk() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();

    // Root manifest: empty root importer, `packages/*` workspaces — the
    // empty-root-importer fixture shape.
    std::fs::write(
        root.join("package.json"),
        r#"{ "name": "wsroot", "version": "1.0.0", "private": true, "workspaces": ["packages/*"] }"#,
    )
    .unwrap();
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

    // Flat yarn.lock: only the resolved registry deps, exactly what
    // `yarn install` writes for this workspace (no importer mapping).
    let yarn_lock = r#"# THIS IS AN AUTOGENERATED FILE. DO NOT EDIT THIS FILE DIRECTLY.
# yarn lockfile v1

kleur@^4.1.5:
  version "4.1.5"
  resolved "https://registry.yarnpkg.com/kleur/-/kleur-4.1.5.tgz#95106101795f7050c6c650f350c683febddb1780"
  integrity sha512-o+NO+8WrRiQEE4/7nwRJhN1HWpVmJm511pBHUxPLtp0BUISzlBplORYSmTclCnJvQq2tKu/sgl3xVpkc7ZWuQQ==

ms@^2.1.3:
  version "2.1.3"
  resolved "https://registry.yarnpkg.com/ms/-/ms-2.1.3.tgz#574c8138ce1d2b5861f0b44579dbadd60c6615b2"
  integrity sha512-6FlzubTLZG3J2a/NVCAleEhjzq5oxgHyaCU9yYXvcLsvoVaHJq/s5xXI6/XXP6tz7R9xAOtHnSO/tXtF3WRTlA==
"#;
    let lock_path = root.join("yarn.lock");
    std::fs::write(&lock_path, yarn_lock).unwrap();

    let manifest = aube_manifest::PackageJson::from_path(&root.join("package.json")).unwrap();
    let graph = parse(&lock_path, &manifest).unwrap();

    // The empty root importer carries no deps; the two members are
    // reconstructed as their own importers with their child deps.
    assert_eq!(
        graph.importers["."].len(),
        0,
        "root importer must stay empty"
    );
    let pkg_a = graph
        .importers
        .get("packages/pkg-a")
        .expect("packages/pkg-a importer must be reconstructed");
    assert_eq!(pkg_a.len(), 1);
    assert_eq!(pkg_a[0].name, "ms");
    assert_eq!(pkg_a[0].dep_path, "ms@2.1.3");
    assert_eq!(pkg_a[0].dep_type, DepType::Production);

    let pkg_b = graph
        .importers
        .get("packages/pkg-b")
        .expect("packages/pkg-b importer must be reconstructed");
    assert_eq!(pkg_b.len(), 1);
    assert_eq!(pkg_b[0].name, "kleur");
    assert_eq!(pkg_b[0].dep_path, "kleur@4.1.5");
}

/// Yarn 1 has no exclusions among its `workspaces`; Berry does, and reads the field in
/// the projects it finds too. An install finds the projects by the same rule, and a
/// frozen one refuses a lockfile with others.
#[test]
fn a_yarn_lock_covers_the_projects_its_yarn_finds() {
    let dir = tempfile::tempdir().unwrap();
    for (project, manifest) in [
        ("packages/a", r#"{"workspaces": ["../../tools/*"]}"#),
        ("packages/a/node_modules/installed", "{}"),
        ("packages/skip", "{}"),
        ("tools/x", "{}"),
    ] {
        let project = dir.path().join(project);
        std::fs::create_dir_all(&project).unwrap();
        std::fs::write(project.join("package.json"), manifest).unwrap();
    }
    let manifest = serde_json::json!({"workspaces": ["packages/**", "!packages/skip"]});
    let manifest = serde_json::from_value(manifest).unwrap();
    let classic = (
        "# yarn lockfile v1\n",
        &[".", "packages/a", "packages/skip"][..],
    );
    let berry = (
        "__metadata:\n  version: 8\n",
        &[".", "packages/a", "tools/x"][..],
    );
    let path = dir.path().join("yarn.lock");
    let projects_in = |manifest: &aube_manifest::PackageJson| {
        let graph = parse(&path, manifest).unwrap();
        graph.importers.into_keys().collect::<Vec<_>>()
    };
    for (lockfile, projects) in [classic, berry] {
        std::fs::write(&path, lockfile).unwrap();
        assert_eq!(projects_in(&manifest), projects, "{lockfile}");
    }

    // Moved to pnpm, whose list `import` finds beside the old lockfile.
    let yaml = "packages:\n  - packages/a\n";
    std::fs::write(dir.path().join("pnpm-workspace.yaml"), yaml).unwrap();
    for (lockfile, _) in [classic, berry] {
        std::fs::write(&path, lockfile).unwrap();
        let found = projects_in(&Default::default());
        assert_eq!(found, [".", "packages/a"], "{lockfile}");
    }
}

/// Yarn holds each workspace to the ranges it is locked under in every install, and
/// `--immutable` refuses a lockfile where one no longer fits.
#[test]
fn a_workspace_stands_for_the_ranges_its_version_is_in() {
    let dir = tempfile::tempdir().unwrap();
    // Who stands for the range at 2.0.0, and at 2.0.0-beta.1.
    let ranges = [
        ("npm:^1.0.0", "", ""),
        ("npm:^2.0.0", "a root", ""),
        ("npm:*", "a root", ""),
        ("workspace:^1.0.0", "", ""),
        ("workspace:^2.0.0", "a root", ""),
        ("workspace:*", "a root", "a root"),
        ("workspace:^", "a root", "a root"),
        ("workspace:packages/a", "a root", "a root"),
    ];
    let locked = |name: &str, at: &str| {
        let specs = ranges.map(|(range, ..)| format!("{name}@{range}"));
        let specs = specs.join(", ");
        format!(
            "\"{specs}\":\n  version: 0.0.0-use.local\n  \
             resolution: \"{name}@workspace:{at}\"\n  languageName: unknown\n  linkType: soft\n\n"
        )
    };
    let lockfile = format!(
        "__metadata:\n  version: 8\n\n{}{}",
        locked("a", "packages/a"),
        locked("root", ".")
    );
    std::fs::write(dir.path().join("yarn.lock"), lockfile).unwrap();
    for project in ["packages/a", "packages/b"] {
        std::fs::create_dir_all(dir.path().join(project)).unwrap();
    }
    // The lockfile doesn't have these.
    let unlocked = [
        (">=2.0.0", "a", ""),
        ("workspace:~", "a", "a"),
        ("link:../a", "a", "a"),
        ("latest", "", ""),
    ];
    for (range, release, prerelease) in ranges.into_iter().chain(unlocked) {
        for (version, expected) in [("2.0.0", release), ("2.0.0-beta.1", prerelease)] {
            let declared = range.strip_prefix("npm:").unwrap_or(range);
            let a = serde_json::json!({ "name": "a", "version": version });
            let b = serde_json::json!({
                "name": "b", "dependencies": { "a": declared, "root": declared },
            });
            std::fs::write(dir.path().join("packages/a/package.json"), a.to_string()).unwrap();
            std::fs::write(dir.path().join("packages/b/package.json"), b.to_string()).unwrap();
            let root = serde_json::json!({
                "name": "root", "version": version, "workspaces": ["packages/*"],
            });
            let root = serde_json::from_value(root).unwrap();
            let graph = parse(&dir.path().join("yarn.lock"), &root).unwrap();
            let linked = graph.importers["packages/b"].iter();
            let linked: Vec<_> = linked.map(|dep| dep.name.as_str()).collect();
            assert_eq!(linked.join(" "), expected, "{range}, {version}");
        }
    }
}

// ── strict_unsupported_source: gating + classifier ──────────────────────────
//
// These run under the DEFAULT (standalone-aube) embedder — `strict_unsupported_source`
// is false — so they assert the historical lenient behavior is byte-identical
// (the strict/fatal path is exercised in `tests/unsupported_source.rs`, which
// registers a strict profile in its own process).

#[test]
fn lenient_berry_jsr_dep_is_warn_dropped_not_fatal() {
    let tmp = tempfile::NamedTempFile::new().unwrap();
    let content = "__metadata:\n  version: 8\n  cacheKey: 10c0\n\n\"foo@jsr:^1.0.0\":\n  version: 1.0.0\n  resolution: \"foo@jsr:1.0.0\"\n  languageName: node\n  linkType: hard\n";
    std::fs::write(tmp.path(), content).unwrap();
    let manifest = make_manifest(&[("foo", "jsr:^1.0.0")], &[]);
    let graph = parse(tmp.path(), &manifest).expect("default embedder must not fatal");
    // Historical behavior: the jsr block is dropped, so `foo` never lands.
    assert!(!graph.importers["."].iter().any(|d| d.name == "foo"));
}

#[test]
fn classic_git_dep_resolves_to_git_source_under_default_embedder() {
    // Git resolution is a universal reader bug-fix, NOT gated on the strict
    // embedder: under the default (standalone-aube) profile a git block now
    // resolves to a `LocalSource::Git` pinned from its `resolved` URL, instead
    // of the old reclassify to a registry `name@version` that 404s at fetch.
    let tmp = tempfile::NamedTempFile::new().unwrap();
    let sha = "abcdef0123456789abcdef0123456789abcdef01";
    let spec = format!("git+https://github.com/u/r.git#{sha}");
    let content = format!(
        "# yarn lockfile v1\n\n\"foo@{spec}\":\n  version \"1.0.0\"\n  resolved \"{spec}\"\n"
    );
    std::fs::write(tmp.path(), &content).unwrap();
    let manifest = make_manifest(&[("foo", &spec)], &[]);
    let graph = parse(tmp.path(), &manifest).expect("default embedder must not fatal");
    assert!(graph.importers["."].iter().any(|d| d.name == "foo"));
    let pkg = graph
        .packages
        .values()
        .find(|p| p.name == "foo")
        .expect("foo must be in the graph");
    let Some(LocalSource::Git(git)) = &pkg.local_source else {
        panic!("expected git LocalSource, got {:?}", pkg.local_source);
    };
    assert_eq!(git.url, "https://github.com/u/r.git");
    assert_eq!(git.resolved, sha);
}

// The exact yarn.lock yarn@1.22.22 writes for the `git-dep` conformance
// fixture: a `git+https://…#<sha>` URL dep (`ms`) and a `github:owner/repo#ref`
// shorthand (`is-number`). #217 mis-classified both as `Unsupported`, aborting
// the frozen install npm/pnpm/bun all accept (the lockfile-roundtrip nightly
// regression). They must read back as resolvable git sources: the URL form a
// plain `LocalSource::Git` pinned to its SHA, the shorthand the codeload-tarball
// stand-in (`RemoteTarball { git_hosted: true }`), with the pinned SHA the
// `resolved` line carries — NOT the spec range's `7.0.0` tag.
#[test]
fn classic_git_deps_read_back_as_resolvable_git_sources() {
    let tmp = tempfile::NamedTempFile::new().unwrap();
    let content = "\
# THIS IS AN AUTOGENERATED FILE. DO NOT EDIT THIS FILE DIRECTLY.
# yarn lockfile v1


\"is-number@github:jonschlinkert/is-number#7.0.0\":
  version \"7.0.0\"
  resolved \"https://codeload.github.com/jonschlinkert/is-number/tar.gz/98e8ff1da1a89f93d1397a24d7413ed15421c139\"

\"ms@git+https://github.com/vercel/ms.git#1c6264b795492e8fdecbc82cb8802fcfbfc08d26\":
  version \"2.1.3\"
  resolved \"git+https://github.com/vercel/ms.git#1c6264b795492e8fdecbc82cb8802fcfbfc08d26\"

\"cloned@git+https://github.com/org/mono.git#main&path:/packages/ui\":
  version \"1.0.0\"
  resolved \"git+https://github.com/org/mono.git#1c6264b795492e8fdecbc82cb8802fcfbfc08d26\"

\"archived@github:org/mono#main&path:/packages/ui\":
  version \"1.0.0\"
  resolved \"https://codeload.github.com/org/mono/tar.gz/1c6264b795492e8fdecbc82cb8802fcfbfc08d26\"

\"merged@github:org/mono#main\", \"merged@github:org/mono#main&path:/packages/merged\":
  version \"1.0.0\"
  resolved \"https://codeload.github.com/org/mono/tar.gz/1c6264b795492e8fdecbc82cb8802fcfbfc08d26\"
";
    std::fs::write(tmp.path(), content).unwrap();
    let manifest = make_manifest(
        &[
            (
                "ms",
                "git+https://github.com/vercel/ms.git#1c6264b795492e8fdecbc82cb8802fcfbfc08d26",
            ),
            ("is-number", "github:jonschlinkert/is-number#7.0.0"),
        ],
        &[],
    );
    let graph = parse(tmp.path(), &manifest).expect("git deps must parse, not abort");

    let by_name: BTreeMap<&str, &LockedPackage> = graph
        .packages
        .values()
        .map(|p| (p.name.as_str(), p))
        .collect();

    let Some(LocalSource::Git(ms)) = &by_name["ms"].local_source else {
        panic!(
            "ms must be a git source, got {:?}",
            by_name["ms"].local_source
        );
    };
    assert_eq!(ms.url, "https://github.com/vercel/ms.git");
    assert_eq!(ms.resolved, "1c6264b795492e8fdecbc82cb8802fcfbfc08d26");
    assert_eq!(by_name["ms"].version, "2.1.3");

    let Some(LocalSource::RemoteTarball(is_number)) = &by_name["is-number"].local_source else {
        panic!(
            "is-number must be a hosted-git tarball, got {:?}",
            by_name["is-number"].local_source
        );
    };
    assert!(is_number.git_hosted);
    assert_eq!(
        is_number.url,
        "https://codeload.github.com/jonschlinkert/is-number/tar.gz/98e8ff1da1a89f93d1397a24d7413ed15421c139"
    );

    // Yarn 1 records no directory inside the repository, so it comes from the
    // specifier in the block's key, for a clone and for an archive alike.
    for name in ["cloned", "archived"] {
        let Some(LocalSource::Git(git)) = &by_name[name].local_source else {
            panic!("{name} must be a git source, got {:?}", by_name[name]);
        };
        assert_eq!(git.resolved, "1c6264b795492e8fdecbc82cb8802fcfbfc08d26");
        assert_eq!(git.subpath.as_deref(), Some("packages/ui"), "{name}");
    }

    // Yarn merges them into one entry with the root of the repository.
    let merged: Vec<Option<&str>> = graph
        .packages
        .values()
        .filter(|pkg| pkg.name == "merged")
        .map(|pkg| match &pkg.local_source {
            Some(LocalSource::Git(git)) => git.subpath.as_deref(),
            _ => None,
        })
        .collect();
    assert_eq!(merged.len(), 2, "{merged:?}");
    assert!(merged.contains(&None) && merged.contains(&Some("packages/merged")));

    // Both direct deps resolve (their manifest range matches the block spec key).
    for dep in ["ms", "is-number"] {
        assert!(
            graph.importers["."].iter().any(|d| d.name == dep),
            "{dep} must be a resolved direct dep"
        );
    }
}

#[test]
fn classic_local_source_classification() {
    use super::classic::{ClassicSource, classic_local_source};
    let is = |spec: &str, resolved: Option<&str>| classic_local_source(spec, "foo", resolved);
    // Registry-resolvable: semver ranges, dist-tags, and npm-aliases.
    assert!(matches!(is("foo@^1.0.0", None), ClassicSource::Registry));
    assert!(matches!(is("foo@latest", None), ClassicSource::Registry));
    assert!(matches!(
        is("foo@>=1.0.0 <2.0.0", None),
        ClassicSource::Registry
    ));
    assert!(matches!(
        is("foo@npm:@scope/real@1.2.3", None),
        ClassicSource::Registry
    ));
    // Local on-disk sources.
    assert!(matches!(is("foo@link:./x", None), ClassicSource::Local(_)));
    assert!(matches!(
        is("foo@file:./x.tgz", None),
        ClassicSource::Local(_)
    ));
    assert!(matches!(
        is("foo@portal:./x", None),
        ClassicSource::Local(_)
    ));
    for folder in ["/libs/x", "C:/libs/x", r"C:\libs\x"] {
        let expected = ClassicSource::Local(LocalSource::Directory(folder.into()));
        assert_eq!(is(&format!("foo@{folder}"), None), expected);
    }
    // Git deps resolve from the block's `resolved` URL. A `git+…#<sha>` URL
    // → `LocalSource::Git`; a hosted-shorthand's codeload archive →
    // `RemoteTarball { git_hosted: true }`. Both the explicit-protocol and the
    // bare `user/repo#ref` spellings classify the same way.
    let sha = "abcdef0123456789abcdef0123456789abcdef01";
    let git_url = format!("git+https://github.com/u/r.git#{sha}");
    assert!(matches!(
        is(&format!("foo@{git_url}"), Some(git_url.as_str())),
        ClassicSource::Local(LocalSource::Git(_))
    ));
    let codeload = format!("https://codeload.github.com/u/r/tar.gz/{sha}");
    assert!(matches!(
        is("foo@user/repo#7.0.0", Some(codeload.as_str())),
        ClassicSource::Local(LocalSource::RemoteTarball(_))
    ));
    // Yarn clones a repository's web address and downloads a file in it, and
    // writes 40 hex digits after either.
    for (url, clones) in [
        ("https://github.com/u/r", true),
        ("https://GitHub.com/u/r", true),
        ("https://me:token@gitlab.com/u/r/", true),
        ("https://git.example.com:8443/u/r.git", true),
        ("https://git.example.com/u/r", false),
        ("https://github.com/u/r/archive/v1.0.0.tar.gz", false),
    ] {
        let source = is(&format!("foo@{url}"), Some(&format!("{url}#{sha}")));
        let expected = if clones {
            matches!(&source, ClassicSource::Local(LocalSource::Git(git)) if git.resolved == sha)
        } else {
            matches!(&source, ClassicSource::Local(LocalSource::RemoteTarball(t)) if t.url == url)
        };
        assert!(expected, "{url}: {source:?}");
    }
    // A git spec whose `resolved` carries no pinned commit can't be
    // reproduced by a frozen install — it stays `Unsupported`, NOT a silent
    // registry reclassify that 404s at fetch.
    assert!(matches!(
        is("foo@git+https://h/r.git#c", None),
        ClassicSource::Unsupported(_)
    ));
    assert!(matches!(
        is("foo@user/repo#ref", None),
        ClassicSource::Unsupported(_)
    ));
    assert_eq!(
        is("foo@user/repo#semver:^1.2.3", None),
        ClassicSource::Unsupported("git".to_string())
    );
    // A genuinely unresolvable non-git protocol stays `Unsupported` with its
    // own token regardless of `resolved`.
    assert_eq!(
        is("foo@jsr:^1.0.0", None),
        ClassicSource::Unsupported("jsr".to_string())
    );
}

proptest::proptest! {
    /// A registry-shaped range (semver, no protocol `:` and no `/`) must
    /// ALWAYS classify as `Registry` — never a false-positive `Unsupported`
    /// that would turn a valid yarn.lock into an eager fatal under nub.
    #[test]
    fn registry_ranges_never_classify_unsupported(
        range in r"[\^~]?[0-9]{1,3}\.[0-9]{1,3}\.[0-9]{1,3}",
    ) {
        use super::classic::{ClassicSource, classic_local_source};
        let spec = format!("foo@{range}");
        proptest::prop_assert!(matches!(
            classic_local_source(&spec, "foo", None),
            ClassicSource::Registry
        ));
    }
}

proptest::proptest! {
    /// Any URL that names no repository is the tarball Yarn downloaded, with
    /// or without a SHA-1 after it.
    #[test]
    fn a_url_without_a_repository_classifies_as_its_tarball(
        url in r"https?://[a-z]{1,8}\.example(:[0-9]{2,5})?/[a-z0-9@/.-]{0,20}[a-z0-9]",
        sha1 in "[0-9a-f]{40}",
        declared in proptest::bool::ANY,
    ) {
        use super::classic::{ClassicSource, classic_local_source};
        proptest::prop_assume!(!url.ends_with(".git"));
        let resolved = format!("{url}#{sha1}");
        let range = if declared { &resolved } else { &url };
        let expected = LocalSource::RemoteTarball(crate::RemoteTarballSource {
            url: url.clone(),
            integrity: String::new(),
            git_hosted: false,
        });
        proptest::prop_assert_eq!(
            classic_local_source(&format!("foo@{range}"), "foo", Some(&resolved)),
            ClassicSource::Local(expected)
        );
    }
}

/// A berry (v2+) yarn.lock records a `@name@workspace:<path>` block per
/// member, but merges each member's `dependencies` + `devDependencies` into
/// one block field. The reader reconstructs member importers from the on-disk
/// member manifests instead (like the classic reader), so the dev/prod split
/// is exact. Before the fix a frozen install linked only the root and silently
/// skipped every member (the cal.com 114-workspace bug: exit 0, members absent).
#[test]
fn test_berry_member_importer_split_by_dep_type() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    std::fs::write(
        root.join("package.json"),
        r#"{ "name": "root", "private": true, "workspaces": ["packages/*"] }"#,
    )
    .unwrap();
    let app = root.join("packages/app");
    std::fs::create_dir_all(&app).unwrap();
    std::fs::write(
        app.join("package.json"),
        r#"{ "name": "@x/app", "version": "1.0.0",
             "dependencies": { "is-odd": "3.0.1" },
             "devDependencies": { "is-number": "6.0.0" } }"#,
    )
    .unwrap();

    let lock = root.join("yarn.lock");
    std::fs::write(
        &lock,
        r#"__metadata:
  version: 8
  cacheKey: 10c0

"@x/app@workspace:packages/app":
  version: 0.0.0-use.local
  resolution: "@x/app@workspace:packages/app"
  dependencies:
    is-number: "npm:6.0.0"
    is-odd: "npm:3.0.1"
  languageName: unknown
  linkType: soft

"is-number@npm:6.0.0":
  version: 6.0.0
  resolution: "is-number@npm:6.0.0"
  languageName: node
  linkType: hard

"is-odd@npm:3.0.1":
  version: 3.0.1
  resolution: "is-odd@npm:3.0.1"
  dependencies:
    is-number: "npm:^6.0.0"
  languageName: node
  linkType: hard

"root@workspace:.":
  version: 0.0.0-use.local
  resolution: "root@workspace:."
  languageName: unknown
  linkType: soft
"#,
    )
    .unwrap();

    let manifest = aube_manifest::PackageJson::from_path(&root.join("package.json")).unwrap();
    let graph = parse(&lock, &manifest).unwrap();

    let member = graph
        .importers
        .get("packages/app")
        .expect("member importer must be reconstructed from disk");
    let odd = member
        .iter()
        .find(|d| d.name == "is-odd")
        .expect("prod dep");
    let num = member
        .iter()
        .find(|d| d.name == "is-number")
        .expect("dev dep");
    assert_eq!(odd.dep_path, "is-odd@3.0.1");
    assert_eq!(odd.dep_type, DepType::Production);
    // The lockfile merges dep types into one field; reading the manifest keeps
    // the split exact — is-number stays a devDependency.
    assert_eq!(num.dep_type, DepType::Dev);
}

/// A berry member that depends on a workspace SIBLING via `workspace:*` links
/// to the local member: the reconstructed importer carries a DirectDep whose
/// `dep_path` (`name@version`) has NO `packages` entry, the convention the
/// linker keys on to symlink the sibling rather than fetch it.
#[test]
fn test_berry_member_links_workspace_sibling() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    std::fs::write(
        root.join("package.json"),
        r#"{ "name": "root", "private": true, "workspaces": ["packages/*"] }"#,
    )
    .unwrap();
    for (member, body) in [
        (
            "app",
            r#"{ "name": "@x/app", "version": "1.0.0", "dependencies": { "@x/utils": "workspace:*", "@x/lib": "2.0.0", "tools": "npm:@x/utils@^1.0.0" } }"#,
        ),
        ("utils", r#"{ "name": "@x/utils", "version": "1.0.0" }"#),
        ("lib", r#"{ "name": "@x/lib", "version": "2.0.0" }"#),
    ] {
        let mdir = root.join("packages").join(member);
        std::fs::create_dir_all(&mdir).unwrap();
        std::fs::write(mdir.join("package.json"), body).unwrap();
    }
    let lock = root.join("yarn.lock");
    std::fs::write(
        &lock,
        r#"__metadata:
  version: 8
  cacheKey: 10c0

"@x/app@workspace:packages/app":
  version: 0.0.0-use.local
  resolution: "@x/app@workspace:packages/app"
  dependencies:
    "@x/lib": "npm:2.0.0"
    "@x/utils": "workspace:*"
    tools: "npm:@x/utils@^1.0.0"
  languageName: unknown
  linkType: soft

"@x/lib@npm:2.0.0, @x/lib@workspace:packages/lib":
  version: 0.0.0-use.local
  resolution: "@x/lib@workspace:packages/lib"
  languageName: unknown
  linkType: soft

"@x/utils@workspace:*, @x/utils@workspace:packages/utils, tools@npm:@x/utils@^1.0.0":
  version: 0.0.0-use.local
  resolution: "@x/utils@workspace:packages/utils"
  languageName: unknown
  linkType: soft

"root@workspace:.":
  version: 0.0.0-use.local
  resolution: "root@workspace:."
  languageName: unknown
  linkType: soft
"#,
    )
    .unwrap();

    let manifest = aube_manifest::PackageJson::from_path(&root.join("package.json")).unwrap();
    let graph = parse(&lock, &manifest).unwrap();

    let app = graph
        .importers
        .get("packages/app")
        .expect("app member importer must be reconstructed");
    let utils = app
        .iter()
        .find(|d| d.name == "@x/utils")
        .expect("the sibling workspace dep must survive as a DirectDep");
    assert!(
        !graph.packages.contains_key(&utils.dep_path),
        "a workspace-sibling dep must NOT have a packages entry"
    );
    assert!(graph.importers.contains_key("packages/utils"));
    // The linker looks for a sibling called `tools` where there is no such entry.
    let aliased = app.iter().find(|d| d.name == "tools").unwrap();
    assert_eq!(
        graph.packages[&aliased.dep_path].local_source,
        Some(LocalSource::Link("packages/utils".into()))
    );

    // Converted, each sibling is a link carrying the member's own range.
    let pnpm_lock = root.join("pnpm-lock.yaml");
    crate::pnpm::write(&pnpm_lock, &graph, &manifest).unwrap();
    let written = std::fs::read_to_string(&pnpm_lock).unwrap();
    for (name, specifier, dir) in [
        ("'@x/lib'", "2.0.0", "lib"),
        ("'@x/utils'", "workspace:*", "utils"),
        ("tools", "npm:@x/utils@^1.0.0", "utils"),
    ] {
        let entry =
            format!("{name}:\n        specifier: {specifier}\n        version: link:../{dir}\n");
        assert!(
            written.contains(&entry),
            "{name} must convert to {entry:?}:\n{written}"
        );
    }
}

/// A workspace member's own required peers link to what the install holds: a
/// workspace in range, else the root's copy, else the newest version in range
/// that the declared graph reaches. An optional peer, one nothing satisfies,
/// or one only a leftover entry nothing requests satisfies, stays out.
#[test]
fn a_members_own_peers_link_to_what_the_install_holds() {
    let classic = "# yarn lockfile v1\n\nhub@^1.0.0:\n  version \"1.0.0\"\n  dependencies:\n    leaf \"^1.2.0\"\n\nleaf@~1.0.0:\n  version \"1.0.0\"\n\nleaf@^1.2.0:\n  version \"1.5.0\"\n\nrooted@1.1.0:\n  version \"1.1.0\"\n  dependencies:\n    leaf \"~1.0.0\"\n\nrooted@^1.5.0:\n  version \"1.9.0\"\n\nopt@^1.0.0:\n  version \"1.0.0\"\n\nleftover@^1.0.0:\n  version \"1.0.0\"\n";
    let berry = "__metadata:\n  version: 6\n\n\"hub@npm:^1.0.0\":\n  version: 1.0.0\n  resolution: \"hub@npm:1.0.0\"\n  dependencies:\n    leaf: ^1.2.0\n\n\"leaf@npm:~1.0.0\":\n  version: 1.0.0\n  resolution: \"leaf@npm:1.0.0\"\n\n\"leaf@npm:^1.2.0\":\n  version: 1.5.0\n  resolution: \"leaf@npm:1.5.0\"\n\n\"rooted@npm:1.1.0\":\n  version: 1.1.0\n  resolution: \"rooted@npm:1.1.0\"\n  dependencies:\n    leaf: ~1.0.0\n\n\"rooted@npm:^1.5.0\":\n  version: 1.9.0\n  resolution: \"rooted@npm:1.9.0\"\n\n\"opt@npm:^1.0.0\":\n  version: 1.0.0\n  resolution: \"opt@npm:1.0.0\"\n\n\"leftover@npm:^1.0.0\":\n  version: 1.0.0\n  resolution: \"leftover@npm:1.0.0\"\n";
    for (lock, records_specifier) in [(classic, true), (berry, false)] {
        let root = tempfile::tempdir().unwrap();
        for (dir, body) in [
            (
                "pkgs/app",
                r#"{"name":"app","version":"1.0.0","peerDependencies":{"utils":"^1.0.0","leaf":"^1.0.0","rooted":"^1.0.0","opt":"^1.0.0","absent":"^1.0.0","leftover":"^1.0.0"},"peerDependenciesMeta":{"opt":{"optional":true}}}"#,
            ),
            ("pkgs/utils", r#"{"name":"utils","version":"1.0.0"}"#),
        ] {
            std::fs::create_dir_all(root.path().join(dir)).unwrap();
            std::fs::write(root.path().join(dir).join("package.json"), body).unwrap();
        }
        std::fs::write(root.path().join("yarn.lock"), lock).unwrap();
        let mut manifest = make_manifest(&[("rooted", "1.1.0"), ("hub", "^1.0.0")], &[]);
        manifest.workspaces = serde_json::from_str(r#"["pkgs/*"]"#).unwrap();
        let graph = parse(&root.path().join("yarn.lock"), &manifest).unwrap();

        let peers: Vec<(&str, &str, Option<&str>)> = graph.importers["pkgs/app"]
            .iter()
            .map(|d| (d.name.as_str(), d.dep_path.as_str(), d.specifier.as_deref()))
            .collect();
        let range = |r| records_specifier.then_some(r);
        assert_eq!(
            peers,
            [
                ("leaf", "leaf@1.5.0", range("^1.0.0")),
                ("rooted", "rooted@1.1.0", range("^1.0.0")),
                ("utils", "utils@1.0.0", range("^1.0.0")),
            ],
            "{}",
            if records_specifier {
                "classic"
            } else {
                "berry"
            }
        );
    }
}

/// A project and the registry's package of its name and version are two, whichever way another
/// project depends on it: by its name, by another one, or as a peer.
#[test]
fn every_dependency_on_a_project_is_told_from_the_package_of_its_version() {
    let berry = "__metadata:\n  version: 8\n\n\"bar@npm:^1.0.0\":\n  version: 1.0.0\n  resolution: \"bar@npm:1.0.0\"\n\n\"bar@workspace:*, bar@workspace:pkgs/bar, other@workspace:pkgs/bar\":\n  version: 0.0.0-use.local\n  resolution: \"bar@workspace:pkgs/bar\"\n";
    let classic = "# yarn lockfile v1\n\nbar@^1.0.0:\n  version \"1.0.0\"\n";
    for (lock, dependencies) in [
        (berry, r#""bar":"workspace:*","other":"workspace:pkgs/bar""#),
        (classic, r#""bar":"*""#),
    ] {
        let root = tempfile::tempdir().unwrap();
        for (dir, body) in [
            ("app", format!(r#""dependencies":{{{dependencies}}}"#)),
            ("bar", r#""version":"1.0.0""#.to_string()),
            ("peer", r#""peerDependencies":{"bar":"^1.0.0"}"#.to_string()),
        ] {
            let dir_path = root.path().join("pkgs").join(dir);
            std::fs::create_dir_all(&dir_path).unwrap();
            let manifest = format!(r#"{{"name":"{dir}",{body}}}"#);
            std::fs::write(dir_path.join("package.json"), manifest).unwrap();
        }
        std::fs::write(root.path().join("yarn.lock"), lock).unwrap();
        let mut manifest = make_manifest(&[], &[]);
        manifest.workspaces = serde_json::from_str(r#"["pkgs/*"]"#).unwrap();
        let graph = parse(&root.path().join("yarn.lock"), &manifest).unwrap();
        assert!(graph.packages["bar@1.0.0"].local_source.is_none(), "{lock}");
        let folders = |project: &str| {
            let rows = graph.importers[&format!("pkgs/{project}")].iter();
            let folder = |key| match graph.packages.get(key)?.local_source.as_ref()? {
                LocalSource::Link(dir) => dir.to_str(),
                _ => None,
            };
            rows.map(|row| (row.name.as_str(), folder(&row.dep_path)))
                .collect::<Vec<_>>()
        };
        let mut by_app = vec![("bar", Some("pkgs/bar"))];
        if lock == berry {
            by_app.push(("other", Some("pkgs/bar")));
        }
        assert_eq!(folders("app"), by_app, "{lock}");
        assert_eq!(folders("peer"), [("bar", Some("pkgs/bar"))], "{lock}");
    }
}

/// Yarn 1 keeps a name declared in several sections once: in the first of
/// `optionalDependencies`, `dependencies` and `devDependencies`, under the
/// first range that is neither empty nor `*`. typescript-eslint v6's
/// website-eslint declares `@typescript-eslint/types` as 6.0.0 and as a
/// 5.62.0 dev dependency, and its yarn.lock has no 5.62.0.
#[test]
fn a_classic_manifest_keeps_a_repeated_dependency_in_one_section() {
    let root = tempfile::tempdir().unwrap();
    for (dir, body) in [
        (
            "pkgs/site",
            r#"{"name":"site","version":"1.0.0","dependencies":{"types":"6.0.0","both":"^1.0.0","star":"*"},"devDependencies":{"types":"5.62.0","star":"^1.0.0"},"optionalDependencies":{"both":"^1.0.0"}}"#,
        ),
        ("pkgs/types", r#"{"name":"types","version":"6.0.0"}"#),
    ] {
        std::fs::create_dir_all(root.path().join(dir)).unwrap();
        std::fs::write(root.path().join(dir).join("package.json"), body).unwrap();
    }
    std::fs::write(
        root.path().join("yarn.lock"),
        "# yarn lockfile v1\n\nboth@^1.0.0:\n  version \"1.0.0\"\n\nstar@^1.0.0:\n  version \"1.2.0\"\n",
    )
    .unwrap();
    let mut manifest = make_manifest(&[], &[]);
    manifest.workspaces = serde_json::from_str(r#"["pkgs/*"]"#).unwrap();
    let graph = parse(&root.path().join("yarn.lock"), &manifest).unwrap();

    let mut rows: Vec<(&str, &str, DepType, Option<&str>)> = graph.importers["pkgs/site"]
        .iter()
        .map(|d| {
            (
                d.name.as_str(),
                d.dep_path.as_str(),
                d.dep_type,
                d.specifier.as_deref(),
            )
        })
        .collect();
    rows.sort();
    assert_eq!(
        rows,
        [
            ("both", "both@1.0.0", DepType::Optional, Some("^1.0.0")),
            ("star", "star@1.2.0", DepType::Production, Some("^1.0.0")),
            ("types", "types@6.0.0", DepType::Production, Some("6.0.0")),
        ]
    );
    let mut manifests = vec![(".".to_string(), manifest.clone())];
    for member in ["pkgs/site", "pkgs/types"] {
        let path = root.path().join(member).join("package.json");
        let member_manifest = aube_manifest::PackageJson::from_path(&path).unwrap();
        manifests.push((member.to_string(), member_manifest));
    }
    assert_eq!(
        graph.check_drift_workspace_for_kind(
            crate::Projects::unlinked(&manifests),
            &aube_util::overrides::OverrideMap::new(),
            &[],
            &BTreeMap::new(),
            true,
            crate::LockfileKind::Yarn,
        ),
        crate::DriftStatus::Fresh
    );
}

/// A `resolutions` entry that sends a package to a local folder: Yarn 1
/// records the dependency's own pattern with `version "0.0.0"` and no
/// `resolved`, beside the folder's block (typescript-eslint v6 sends its
/// `@swc/core-*` platform packages to `link:./tools/dummypkg`).
#[test]
fn a_classic_resolution_to_a_local_folder_links_the_folder() {
    let tmp = tempfile::NamedTempFile::new().unwrap();
    let content = r#"# yarn lockfile v1

"@s/parent@1.0.0":
  version "1.0.0"
  resolved "https://registry.example.com/@s/parent/-/parent-1.0.0.tgz"
  optionalDependencies:
    "@s/plat" "1.3.55"

"@s/plat@1.3.55":
  version "0.0.0"
  uid ""

"@s/plat@link:./tools/dummy":
  version "0.0.0"
  uid ""
"#;
    std::fs::write(tmp.path(), content).unwrap();
    let mut manifest = make_manifest(&[("@s/parent", "1.0.0")], &[]);
    manifest.extra.insert(
        "resolutions".into(),
        serde_json::json!({ "@s/plat": "link:./tools/dummy" }),
    );
    let graph = parse(tmp.path(), &manifest).unwrap();

    let parent = &graph.packages["@s/parent@1.0.0"];
    let target = format!("@s/plat@{}", parent.optional_dependencies["@s/plat"]);
    assert_eq!(
        graph.packages[&target].local_source,
        Some(LocalSource::Link(PathBuf::from("./tools/dummy")))
    );
    assert!(
        graph
            .packages
            .values()
            .all(|p| p.local_source.is_some() || p.name != "@s/plat"),
        "no registry @s/plat to fetch: {:?}",
        graph.packages.keys().collect::<Vec<_>>()
    );
}

/// Yarn 1 fetches what an entry is resolved to, whatever range it answers. Nub up to 0.11.8
/// wrote no other pattern for an archive that `resolutions` name.
#[test]
fn a_classic_entry_has_the_archive_that_it_is_resolved_to() {
    let tmp = tempfile::NamedTempFile::new().unwrap();
    let content =
        "# yarn lockfile v1\n\nfoo@^1.0.0:\n  version \"0.0.0\"\n  resolved \"file:x.tgz\"\n";
    std::fs::write(tmp.path(), content).unwrap();
    let mut manifest = make_manifest(&[("foo", "^1.0.0")], &[]);
    let rules = serde_json::json!({ "foo": "file:x.tgz" });
    manifest.extra.insert("resolutions".into(), rules);
    let graph = parse(tmp.path(), &manifest).unwrap();
    let sources: Vec<_> = (graph.packages.values())
        .map(|it| it.local_source.clone())
        .collect();
    assert_eq!(sources, [Some(LocalSource::Tarball("x.tgz".into()))]);
}

/// What `.yarnrc.yml` and the workspace patterns say about a Yarn 4 lockfile, which
/// records none of it: a catalog's range, a dependency an extension adds, a patch
/// path written from a member, and the member a `!` pattern leaves out.
#[test]
fn berry_reads_a_lockfile_with_the_projects_settings() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let file = |path: &str, contents: &str| {
        let path = root.join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, contents).unwrap();
    };
    file(
        "package.json",
        r#"{"name":"root","private":true,"workspaces":["packages/*","!packages/left-out"],"dependencies":{"lib":"catalog:"}}"#,
    );
    file(
        ".yarnrc.yml",
        "nodeLinker: node-modules\ncatalog:\n  lib: ^1.0.0\npackageExtensions:\n  \"lib@^1.0.0\":\n    dependencies:\n      extra: ^1.0.0\n  \"lib@^2.0.0\":\n    dependencies:\n      other: ^1.0.0\n",
    );
    file(
        "packages/app/package.json",
        r#"{"name":"app","version":"1.0.0","dependencies":{"beside":"portal:../../beside","linked":"link:./linked","patched":"patch:patched@npm%3A1.0.0#./fix.patch"}}"#,
    );
    file(
        "packages/left-out/package.json",
        r#"{"name":"left-out","version":"1.0.0","dependencies":{"unlocked":"^1.0.0"}}"#,
    );
    file(
        "yarn.lock",
        r#"__metadata:
  version: 8
  cacheKey: 10c0

"app@workspace:packages/app":
  version: 0.0.0-use.local
  resolution: "app@workspace:packages/app"
  dependencies:
    beside: "portal:../../beside"
    linked: "link:./linked"
    patched: "patch:patched@npm%3A1.0.0#./fix.patch"
  languageName: unknown
  linkType: soft

"beside@portal:../../beside::locator=app%40workspace%3Apackages%2Fapp":
  version: 0.0.0-use.local
  resolution: "beside@portal:../../beside::locator=app%40workspace%3Apackages%2Fapp"
  languageName: node
  linkType: soft

"extra@npm:^1.0.0":
  version: 1.0.0
  resolution: "extra@npm:1.0.0"
  languageName: node
  linkType: hard

"lib@npm:^1.0.0":
  version: 1.2.0
  resolution: "lib@npm:1.2.0"
  languageName: node
  linkType: hard

"linked@link:./linked::locator=app%40workspace%3Apackages%2Fapp":
  version: 0.0.0-use.local
  resolution: "linked@link:./linked::locator=app%40workspace%3Apackages%2Fapp"
  languageName: node
  linkType: soft

"patched@npm:1.0.0":
  version: 1.0.0
  resolution: "patched@npm:1.0.0"
  languageName: node
  linkType: hard

"patched@patch:patched@npm%3A1.0.0#./fix.patch::locator=app%40workspace%3Apackages%2Fapp":
  version: 1.0.0
  resolution: "patched@patch:patched@npm%3A1.0.0#./fix.patch::version=1.0.0&hash=abc123&locator=app%40workspace%3Apackages%2Fapp"
  languageName: node
  linkType: hard

"root@workspace:.":
  version: 0.0.0-use.local
  resolution: "root@workspace:."
  dependencies:
    lib: "catalog:"
  languageName: unknown
  linkType: soft
"#,
    );
    let manifest = aube_manifest::PackageJson::from_path(&root.join("package.json")).unwrap();
    let graph = parse(&root.join("yarn.lock"), &manifest).unwrap();

    let importers: Vec<&str> = graph.importers.keys().map(String::as_str).collect();
    assert_eq!(importers, [".", "packages/app"]);
    let lib = graph.importers["."].iter().find(|dep| dep.name == "lib");
    assert_eq!(lib.map(|dep| dep.dep_path.as_str()), Some("lib@1.2.0"));
    let extended: Vec<(&str, &str)> = graph.packages["lib@1.2.0"]
        .dependencies
        .iter()
        .map(|(name, version)| (name.as_str(), version.as_str()))
        .collect();
    assert_eq!(extended, [("extra", "1.0.0")]);
    assert_eq!(
        graph.patched_dependencies["patched@1.0.0"],
        "packages/app/fix.patch"
    );
    for (name, folder) in [
        ("beside", LocalSource::Portal("./beside".into())),
        ("linked", LocalSource::Link("./packages/app/linked".into())),
    ] {
        let dep = graph.importers["packages/app"]
            .iter()
            .find(|dep| dep.name == name);
        let dep = dep.unwrap_or_else(|| panic!("{name} is not installed"));
        let source = graph.packages[&dep.dep_path].local_source.as_ref();
        assert_eq!(source, Some(&folder));
    }
}

/// What `lockfile` has as the `leaf` of each dependency in `direct`, and what it is to be
/// resolved from instead.
fn leaves_with_resolutions(
    lockfile: &str,
    direct: &str,
    resolutions: serde_json::Value,
) -> (String, String) {
    let tmp = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(tmp.path(), lockfile).unwrap();
    let direct: Vec<_> = direct
        .split(' ')
        .map(|it| it.split_once('@').unwrap_or((it, "1.0.0")))
        .collect();
    let mut manifest = make_manifest(&direct, &[]);
    manifest.extra.insert("resolutions".into(), resolutions);
    let graph = parse(tmp.path(), &manifest).unwrap();
    let leaves = graph.importers["."].iter().map(|dep| {
        let package = graph.packages.get(&dep.dep_path);
        let leaf = package.and_then(|it| it.dependencies.get("leaf"));
        format!("{} {}", dep.name, leaf.unwrap_or(&dep.dep_path))
    });
    let unlocked = graph.unlocked_resolutions.iter().map(|it| {
        let entry = it.entry.as_deref().unwrap_or("none");
        let askers: Vec<_> = it.projects.iter().chain(&it.packages).cloned().collect();
        format!("{entry}: {}@{} for {}", it.name, it.range, askers.join(" "))
    });
    let [leaves, unlocked] = [leaves.collect::<Vec<_>>(), unlocked.collect()];
    (leaves.join(", "), unlocked.join(", "))
}

/// Yarn 1 installs what `resolutions` say now, and goes back to the declared range where they
/// say nothing any more. It has one package for each pattern, whatever asks for it.
#[test]
fn a_classic_lockfile_is_read_with_the_resolutions_of_now() {
    use serde_json::json;
    const OLD: &[(&str, &str)] = &[("leaf@^1.0.0, leaf@^1.1.0", "1.1.0")];
    const NEW: &[(&str, &str)] = &[("leaf@3.0.0, leaf@^1.0.0, leaf@^1.1.0", "3.0.0")];
    const BOTH: &[(&str, &str)] = &[
        ("leaf@3.0.0", "3.0.0"),
        ("leaf@^1.0.0, leaf@^1.1.0", "1.1.0"),
    ];
    let (old, new) = ("a 1.1.0, b 1.1.0, c 1.1.0", "a 3.0.0, b 3.0.0, c 3.0.0");
    let every = |entry: &str| format!("{entry} for a@1.0.0 b@1.0.0 c@1.0.0");
    for (about, locked, direct, resolutions, leaves, unlocked) in [
        ("none", OLD, "a b c", json!({}), old, String::new()),
        (
            "locked",
            NEW,
            "a b c",
            json!({ "leaf": "3.0.0" }),
            new,
            String::new(),
        ),
        (
            "new",
            OLD,
            "a b c",
            json!({ "leaf": "3.0.0" }),
            old,
            every("leaf: leaf@3.0.0"),
        ),
        (
            "changed",
            NEW,
            "a b c",
            json!({ "leaf": "2.0.0" }),
            new,
            every("leaf: leaf@2.0.0"),
        ),
        (
            "met already",
            OLD,
            "a b c",
            json!({ "leaf": "~1.1.0" }),
            old,
            String::new(),
        ),
        (
            "a folder",
            OLD,
            "a b c",
            json!({ "leaf": "file:./mine" }),
            old,
            every("leaf: leaf@file:./mine"),
        ),
        (
            "a tag",
            OLD,
            "a b c",
            json!({ "leaf": "latest" }),
            old,
            String::new(),
        ),
        (
            "for nothing here",
            OLD,
            "a b c",
            json!({ "other": "9.0.0", "other/leaf": "9.0.0" }),
            old,
            String::new(),
        ),
        (
            "for one of two with a pattern",
            OLD,
            "a b c",
            json!({ "a/leaf": "3.0.0" }),
            old,
            "a/leaf: leaf@3.0.0 for a@1.0.0 b@1.0.0".into(),
        ),
        // Yarn wrote this one, and left the pattern of `a` and `b` where it was.
        (
            "locked for one of two",
            BOTH,
            "a b c",
            json!({ "a/leaf": "3.0.0" }),
            old,
            String::new(),
        ),
        (
            "locked for something else",
            BOTH,
            "a b c d",
            json!({ "leaf": "3.0.0" }),
            "a 3.0.0, b 3.0.0, c 3.0.0, d 3.0.0",
            String::new(),
        ),
        (
            "removed",
            NEW,
            "a b c",
            json!({}),
            new,
            "none: leaf@^1.0.0 for a@1.0.0 b@1.0.0, none: leaf@^1.1.0 for c@1.0.0".into(),
        ),
        (
            "changed to the declared range",
            NEW,
            "a b c",
            json!({ "leaf": "^1.0.0" }),
            new,
            every("leaf: leaf@^1.0.0"),
        ),
        (
            "changed to one package",
            NEW,
            "a b c",
            json!({ "a/leaf": "3.0.0" }),
            new,
            "none: leaf@^1.1.0 for c@1.0.0".into(),
        ),
        (
            "changed to one package's declared range",
            NEW,
            "a b c",
            json!({ "a/leaf": "^1.0.0" }),
            new,
            "a/leaf: leaf@^1.0.0 for a@1.0.0 b@1.0.0, none: leaf@^1.1.0 for c@1.0.0".into(),
        ),
        (
            "one package's declared range beside another version for all",
            NEW,
            "a c",
            json!({ "a/leaf": "^1.0.0", "leaf": "3.0.0" }),
            "a 3.0.0, c 3.0.0",
            "a/leaf: leaf@^1.0.0 for a@1.0.0".into(),
        ),
        // Yarn 1 writes the same for these two as for the second entry alone.
        (
            "the same, and one of the others asks for that range",
            NEW,
            "a b c",
            json!({ "a/leaf": "^1.0.0", "leaf": "3.0.0" }),
            new,
            String::new(),
        ),
        (
            "the same, and the entry for all has the range",
            NEW,
            "a b c",
            json!({ "b/leaf": "3.0.0", "leaf": "^1.0.0" }),
            new,
            String::new(),
        ),
        (
            "for one of two, locked for something else",
            BOTH,
            "a b c d",
            json!({ "a/leaf": "3.0.0" }),
            "a 1.1.0, b 1.1.0, c 1.1.0, d 3.0.0",
            String::new(),
        ),
        (
            "was for one package, and the project asks for the same",
            BOTH,
            "a leaf@^1.0.0",
            json!({ "leaf": "3.0.0" }),
            "a 3.0.0, leaf leaf@3.0.0",
            String::new(),
        ),
        (
            "a prerelease",
            &[("leaf@^1.0.0, leaf@^1.1.0", "1.2.0-beta.1")],
            "a b c",
            json!({}),
            "a 1.2.0-beta.1, b 1.2.0-beta.1, c 1.2.0-beta.1",
            String::new(),
        ),
        (
            "no entry of its own",
            &[("leaf@3.0.0", "3.0.0")],
            "a",
            json!({ "leaf": "3.0.0" }),
            "a 3.0.0",
            String::new(),
        ),
        (
            "the project asks for the same",
            OLD,
            "a leaf@^1.0.0",
            json!({ "leaf": "3.0.0" }),
            "a 1.1.0, leaf leaf@1.1.0",
            "leaf: leaf@3.0.0 for . a@1.0.0".into(),
        ),
        (
            "the project asks for another",
            &[("leaf@^1.0.0, leaf@1.1.0", "1.1.0")],
            "a leaf@1.1.0",
            json!({ "leaf": "3.0.0" }),
            "a 1.1.0, leaf leaf@1.1.0",
            "leaf: leaf@3.0.0 for a@1.0.0".into(),
        ),
    ] {
        let mut lockfile = "# yarn lockfile v1\n".to_string();
        for (name, range) in [
            ("a", "^1.0.0"),
            ("b", "^1.0.0"),
            ("c", "^1.1.0"),
            ("d", "3.0.0"),
        ] {
            lockfile += &format!(
                "\n{name}@1.0.0:\n  version \"1.0.0\"\n  dependencies:\n    leaf \"{range}\"\n"
            );
        }
        for (patterns, version) in locked {
            lockfile += &format!(
                "\n{patterns}:\n  version \"{version}\"\n  \
                 resolved \"https://registry.example.com/leaf/-/leaf-{version}.tgz\"\n"
            );
        }
        let read = leaves_with_resolutions(&lockfile, direct, resolutions);
        assert_eq!(read, (leaves.to_string(), unlocked), "{about}");
    }
}

/// Yarn 4 locks a dependency under what one of `resolutions` has for it, and under nothing else.
#[test]
fn a_berry_lockfile_is_read_with_the_resolutions_of_now() {
    use serde_json::json;
    const OLD: &[(&str, &str)] = &[("leaf@npm:^1.0.0, leaf@npm:^1.1.0", "1.1.0")];
    const NEW: &[(&str, &str)] = &[("leaf@npm:3.0.0", "3.0.0")];
    let old = "a 1.1.0, c 1.1.0";
    for (about, locked, direct, resolutions, expected) in [
        (
            "locked",
            NEW,
            "a c",
            json!({ "leaf": "3.0.0" }),
            Ok("a 3.0.0, c 3.0.0"),
        ),
        (
            "new",
            OLD,
            "a c",
            json!({ "leaf": "3.0.0" }),
            Err("leaf: leaf@3.0.0 for a@1.0.0 c@1.0.0"),
        ),
        (
            "met already",
            OLD,
            "a c",
            json!({ "leaf": "~1.1.0" }),
            Err("leaf: leaf@~1.1.0 for a@1.0.0 c@1.0.0"),
        ),
        (
            "for one package",
            OLD,
            "a c",
            json!({ "a/leaf": "3.0.0" }),
            Err("a/leaf: leaf@3.0.0 for a@1.0.0"),
        ),
        (
            "for one range",
            OLD,
            "a c",
            json!({ "leaf@^1.1.0": "3.0.0" }),
            Err("leaf@^1.1.0: leaf@3.0.0 for c@1.0.0"),
        ),
        (
            "for nothing here",
            OLD,
            "a c",
            json!({ "leaf@^1.5.0": "3.0.0", "other/leaf": "3.0.0" }),
            Ok(old),
        ),
        (
            "no key that Yarn reads",
            OLD,
            "a c",
            json!({ "**/leaf": "3.0.0", "a/**/leaf": "3.0.0" }),
            Ok(old),
        ),
        (
            "for the project",
            OLD,
            "a c leaf@^1.0.0",
            json!({ "leaf": "3.0.0" }),
            Err("leaf: leaf@3.0.0 for . a@1.0.0 c@1.0.0"),
        ),
    ] {
        let mut lockfile = "__metadata:\n  version: 8\n".to_string();
        let mut entry = |keys: &str, resolution: &str, version: &str, dependencies: &str| {
            lockfile += &format!(
                "\n\"{keys}\":\n  version: {version}\n  resolution: \"{resolution}\"\n\
                 {dependencies}  languageName: node\n  linkType: hard\n"
            );
        };
        for (name, range) in [("a", "^1.0.0"), ("c", "^1.1.0")] {
            let dependencies = format!("  dependencies:\n    leaf: \"npm:{range}\"\n");
            let key = format!("{name}@npm:1.0.0");
            entry(&key, &key, "1.0.0", &dependencies);
        }
        for (keys, version) in locked {
            entry(keys, &format!("leaf@npm:{version}"), version, "");
        }
        let (leaves, unlocked) = leaves_with_resolutions(&lockfile, direct, resolutions);
        match expected {
            Ok(expected) => assert_eq!((&*leaves, &*unlocked), (expected, ""), "{about}"),
            Err(expected) => assert_eq!(unlocked, expected, "{about}"),
        }
    }
}
