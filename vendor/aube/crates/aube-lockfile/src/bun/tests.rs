use super::{jsonc::strip_jsonc, parse, raw::is_integrity_hash, source::split_ident, write};
use crate::{DepType, DirectDep, LocalSource, LockedPackage, LockfileGraph};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

#[test]
fn test_split_ident() {
    assert_eq!(
        split_ident("foo@1.2.3"),
        Some(("foo".to_string(), "1.2.3".to_string()))
    );
    assert_eq!(
        split_ident("@scope/pkg@1.0.0"),
        Some(("@scope/pkg".to_string(), "1.0.0".to_string()))
    );
}

#[test]
fn test_is_integrity_hash() {
    // Real SRI hashes at their exact base64 lengths.
    assert!(is_integrity_hash(&format!("sha512-{}", "A".repeat(88))));
    assert!(is_integrity_hash(&format!("sha256-{}", "A".repeat(44))));
    assert!(is_integrity_hash(&format!("sha1-{}", "A".repeat(28))));
    // base64 body with +, /, and = padding is still valid.
    let mixed = format!("{}+/==", "A".repeat(84));
    assert_eq!(mixed.len(), 88);
    assert!(is_integrity_hash(&format!("sha512-{mixed}")));

    // Github dir-id whose owner is literally a hash algo name —
    // the extra `-` and the wrong length must disqualify it.
    assert!(!is_integrity_hash("sha1-myrepo-abc123"));
    assert!(!is_integrity_hash("sha256-owner-repo-deadbee"));
    // Unknown algo prefix.
    assert!(!is_integrity_hash("foo-bar"));
    // Correct algo prefix but the wrong body length.
    assert!(!is_integrity_hash("sha512-tooshort"));
    // Right length but contains a forbidden `-` (base64 has no `-`).
    let with_dash = format!("sha512-{}-{}", "A".repeat(43), "A".repeat(44));
    assert_eq!(with_dash.len(), "sha512-".len() + 88);
    assert!(!is_integrity_hash(&with_dash));
    // No dash at all.
    assert!(!is_integrity_hash("opaquestring"));
}

#[test]
fn test_strip_jsonc_trailing_comma() {
    let input = r#"{ "a": 1, "b": 2, }"#;
    let out = strip_jsonc(input);
    let v: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert_eq!(v["a"], 1);
    assert_eq!(v["b"], 2);
}

#[test]
fn test_strip_jsonc_line_comment() {
    let input = "{ // comment\n  \"a\": 1 }";
    let out = strip_jsonc(input);
    let v: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert_eq!(v["a"], 1);
}

#[test]
fn test_strip_jsonc_respects_strings() {
    // Make sure we don't strip things that look like comments inside strings
    let input = r#"{ "url": "http://example.com/path" }"#;
    let out = strip_jsonc(input);
    let v: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert_eq!(v["url"], "http://example.com/path");
}

#[test]
fn strip_jsonc_preserves_utf8_string_value() {
    let input = "{ \"name\": \"café\" }";
    let out = strip_jsonc(input);
    assert_eq!(out.len(), input.len());
    let v: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert_eq!(v["name"], "café");
}

#[test]
fn strip_jsonc_preserves_offsets_for_nonascii_in_comments() {
    let input = "{ // café\n  \"a\": 1 }";
    let out = strip_jsonc(input);
    assert_eq!(out.len(), input.len());
}

/// `strip_jsonc` must preserve byte offsets so a `serde_json` error
/// on the stripped buffer maps 1:1 onto the original file — that's
/// the only reason `parse()` can hand `raw_content` to miette's
/// `NamedSource` and trust the span.
#[test]
fn test_strip_jsonc_preserves_byte_offsets() {
    let cases = [
        "{ \"a\": 1 }",                    // no-op
        "{ // line\n  \"a\": 1 }",         // line comment
        "{ /* block */ \"a\": 1 }",        // block comment
        "{ /* multi\nline */ \"a\": 1 }",  // block spans newline
        "{ \"a\": 1, \"b\": 2, }",         // trailing comma
        "{ \"a\": \"// not a comment\" }", // comment inside string
        "{ \"a\": 1 /* trailing",          // unterminated block
    ];
    for input in cases {
        let out = strip_jsonc(input);
        assert_eq!(
            out.len(),
            input.len(),
            "length mismatch stripping {input:?} -> {out:?}"
        );
        // Every `\n` must land at the same byte offset so line
        // numbers stay stable between the raw and cleaned buffers.
        let raw_nls: Vec<usize> = input.match_indices('\n').map(|(i, _)| i).collect();
        let out_nls: Vec<usize> = out.match_indices('\n').map(|(i, _)| i).collect();
        assert_eq!(raw_nls, out_nls, "newline drift stripping {input:?}");
    }
}

/// Build a placeholder SRI hash of the right shape (88-char base64
/// body for sha512). Tests need real SRI lengths now that
/// `is_integrity_hash` validates them — bogus stand-ins like
/// `sha512-aaa` would be rejected and integrity dropped.
fn fake_sri(tag: char) -> String {
    format!("sha512-{}", tag.to_string().repeat(88))
}

#[test]
fn test_parse_simple() {
    let tmp = tempfile::NamedTempFile::new().unwrap();
    let sri_foo = fake_sri('a');
    let sri_nested = fake_sri('b');
    let sri_bar = fake_sri('c');
    let content = r#"{
  "lockfileVersion": 1,
  "workspaces": {
    "": {
      "name": "test",
      "dependencies": {
        "foo": "^1.0.0",
      },
      "devDependencies": {
        "bar": "^2.0.0",
      },
    },
  },
  "packages": {
    "foo": ["foo@1.2.3", "", { "dependencies": { "nested": "^3.0.0" } }, "SRI_FOO"],
    "nested": ["nested@3.1.0", "", {}, "SRI_NESTED"],
    "bar": ["bar@2.5.0", "", {}, "SRI_BAR"],
  }
}"#
    .replace("SRI_FOO", &sri_foo)
    .replace("SRI_NESTED", &sri_nested)
    .replace("SRI_BAR", &sri_bar);
    std::fs::write(tmp.path(), &content).unwrap();
    let graph = parse(tmp.path()).unwrap();

    assert_eq!(graph.packages.len(), 3);
    assert!(graph.packages.contains_key("foo@1.2.3"));
    assert!(graph.packages.contains_key("nested@3.1.0"));
    assert!(graph.packages.contains_key("bar@2.5.0"));

    let foo = &graph.packages["foo@1.2.3"];
    assert_eq!(foo.integrity.as_deref(), Some(sri_foo.as_str()));
    assert_eq!(
        foo.dependencies.get("nested").map(String::as_str),
        Some("3.1.0")
    );

    let root = graph.importers.get(".").unwrap();
    assert_eq!(root.len(), 2);
    assert!(
        root.iter()
            .any(|d| d.name == "foo" && d.dep_type == DepType::Production)
    );
    assert!(
        root.iter()
            .any(|d| d.name == "bar" && d.dep_type == DepType::Dev)
    );
}

/// bun installs a root-workspace `peerDependencies` entry that is not
/// listed in `optionalPeers` — a required root peer is linked into the
/// root `node_modules` like a regular dep. The importer-build pass only
/// walked `dependencies` / `devDependencies` / `optionalDependencies`,
/// so a required root peer was dropped from `importers["."]` and never
/// linked: the package sits in `packages:` but `node_modules/<peer>`
/// goes missing, breaking downstream type-checks/builds that import it.
///
/// Shape taken from elysiajs/elysia's committed bun.lock, whose root
/// peer `openapi-types` (required — absent from `optionalPeers`) went
/// unlinked, found by differential corpus testing against elysia.
#[test]
fn test_parse_links_required_root_workspace_peer() {
    let tmp = tempfile::NamedTempFile::new().unwrap();
    let sri_cookie = fake_sri('a');
    let sri_openapi = fake_sri('b');
    let sri_typebox = fake_sri('c');
    let content = r#"{
  "lockfileVersion": 1,
  "workspaces": {
    "": {
      "name": "elysia",
      "dependencies": {
        "cookie": "^1.1.1"
      },
      "peerDependencies": {
        "@sinclair/typebox": ">= 0.34.0 < 1",
        "openapi-types": ">= 12.0.0",
        "typescript": ">= 5.0.0"
      },
      "optionalPeers": [
        "typescript"
      ]
    }
  },
  "packages": {
    "cookie": ["cookie@1.1.1", "", {}, "SRI_COOKIE"],
    "openapi-types": ["openapi-types@12.1.3", "", {}, "SRI_OPENAPI"],
    "@sinclair/typebox": ["@sinclair/typebox@0.34.0", "", {}, "SRI_TYPEBOX"]
  }
}"#
    .replace("SRI_COOKIE", &sri_cookie)
    .replace("SRI_OPENAPI", &sri_openapi)
    .replace("SRI_TYPEBOX", &sri_typebox);
    std::fs::write(tmp.path(), &content).unwrap();
    let graph = parse(tmp.path()).unwrap();

    let root = graph.importers.get(".").unwrap();

    // Required root peers (not in optionalPeers) are linked as direct
    // deps; `typescript` is in optionalPeers and has no package entry,
    // so it stays unlinked — matching bun.
    let openapi = root
        .iter()
        .find(|d| d.name == "openapi-types")
        .expect("required root peer openapi-types must be linked as a direct dep");
    assert_eq!(openapi.dep_path, "openapi-types@12.1.3");
    assert!(
        root.iter().any(|d| d.name == "@sinclair/typebox"),
        "required root peer @sinclair/typebox must be linked"
    );
    assert!(
        !root.iter().any(|d| d.name == "typescript"),
        "optional root peer typescript must not be force-linked"
    );
}

#[test]
fn test_parse_bun_lifecycle_deps_as_dep_path_tails() {
    let tmp = tempfile::NamedTempFile::new().unwrap();
    let sri_bufferutil = fake_sri('a');
    let sri_node_gyp_build = fake_sri('b');
    let sri_electron = fake_sri('c');
    let sri_electron_get = fake_sri('d');
    let content = r#"{
  "lockfileVersion": 1,
  "workspaces": {
    "": {
      "dependencies": {
        "bufferutil": "4.0.9",
        "electron": "39.2.7"
      }
    }
  },
  "packages": {
    "bufferutil": ["bufferutil@4.0.9", "", { "dependencies": { "node-gyp-build": "^4.3.0" } }, "SRI_BUFFERUTIL"],
    "node-gyp-build": ["node-gyp-build@4.8.4", "", { "bin": { "node-gyp-build": "bin.js" } }, "SRI_NODE_GYP_BUILD"],
    "electron": ["electron@39.2.7", "", { "dependencies": { "@electron/get": "^2.0.0" } }, "SRI_ELECTRON"],
    "@electron/get": ["@electron/get@2.0.3", "", {}, "SRI_ELECTRON_GET"]
  }
}"#
        .replace("SRI_BUFFERUTIL", &sri_bufferutil)
        .replace("SRI_NODE_GYP_BUILD", &sri_node_gyp_build)
        .replace("SRI_ELECTRON", &sri_electron)
        .replace("SRI_ELECTRON_GET", &sri_electron_get);
    std::fs::write(tmp.path(), &content).unwrap();
    let graph = parse(tmp.path()).unwrap();

    let bufferutil = &graph.packages["bufferutil@4.0.9"];
    assert_eq!(
        bufferutil
            .dependencies
            .get("node-gyp-build")
            .map(String::as_str),
        Some("4.8.4")
    );

    let electron = &graph.packages["electron@39.2.7"];
    assert_eq!(
        electron
            .dependencies
            .get("@electron/get")
            .map(String::as_str),
        Some("2.0.3")
    );

    let root = graph.importers.get(".").unwrap();
    assert!(
        root.iter()
            .any(|d| d.name == "bufferutil" && d.dep_path == "bufferutil@4.0.9")
    );
    assert!(
        root.iter()
            .any(|d| d.name == "electron" && d.dep_path == "electron@39.2.7")
    );
}

#[test]
fn test_parse_multi_version_nested() {
    // bun keys nested packages using "parent/child" paths.
    // Here `bar` exists hoisted at 2.0.0 and nested under `foo` at 1.0.0.
    let tmp = tempfile::NamedTempFile::new().unwrap();
    let sri_top_bar = fake_sri('a');
    let sri_foo = fake_sri('b');
    let sri_nested_bar = fake_sri('c');
    let content = r#"{
  "lockfileVersion": 1,
  "workspaces": {
    "": {
      "dependencies": { "foo": "^1.0.0", "bar": "^2.0.0" }
    }
  },
  "packages": {
    "bar": ["bar@2.0.0", "", {}, "SRI_TOP_BAR"],
    "foo": ["foo@1.0.0", "", { "dependencies": { "bar": "^1.0.0" } }, "SRI_FOO"],
    "foo/bar": ["bar@1.0.0", "", {}, "SRI_NESTED_BAR"]
  }
}"#
    .replace("SRI_TOP_BAR", &sri_top_bar)
    .replace("SRI_FOO", &sri_foo)
    .replace("SRI_NESTED_BAR", &sri_nested_bar);
    std::fs::write(tmp.path(), &content).unwrap();
    let graph = parse(tmp.path()).unwrap();

    assert!(graph.packages.contains_key("bar@2.0.0"));
    assert!(graph.packages.contains_key("bar@1.0.0"));
    assert!(graph.packages.contains_key("foo@1.0.0"));

    // foo's transitive must be the nested bar@1.0.0
    let foo = &graph.packages["foo@1.0.0"];
    assert_eq!(
        foo.dependencies.get("bar").map(String::as_str),
        Some("1.0.0")
    );

    // Root direct bar is the hoisted 2.0.0
    let root = graph.importers.get(".").unwrap();
    let bar = root.iter().find(|d| d.name == "bar").unwrap();
    assert_eq!(bar.dep_path, "bar@2.0.0");
}

#[test]
fn test_parse_scoped() {
    let tmp = tempfile::NamedTempFile::new().unwrap();
    let sri = fake_sri('s');
    let content = r#"{
  "lockfileVersion": 1,
  "workspaces": {
    "": {
      "dependencies": { "@scope/pkg": "^1.0.0" }
    }
  },
  "packages": {
    "@scope/pkg": ["@scope/pkg@1.0.0", "", {}, "SRI"]
  }
}"#
    .replace("SRI", &sri);
    std::fs::write(tmp.path(), &content).unwrap();
    let graph = parse(tmp.path()).unwrap();
    assert!(graph.packages.contains_key("@scope/pkg@1.0.0"));
    let root = graph.importers.get(".").unwrap();
    assert_eq!(root[0].name, "@scope/pkg");
}

/// bun.lock uses a 3-tuple `[ident, { meta }, "owner-repo-commit"]`
/// for GitHub / git deps (no `resolved` slot and no integrity). A
/// naive positional parse would mistake the trailing commit-id
/// string for the metadata object — make sure we recognize the
/// object by type rather than position.
#[test]
fn test_parse_github_dep() {
    let tmp = tempfile::NamedTempFile::new().unwrap();
    let sri_dep = fake_sri('d');
    let content = r#"{
  "lockfileVersion": 1,
  "workspaces": {
    "": {
      "dependencies": { "vfs": "github:collinstevens/vfs#0b6ea53" }
    }
  },
  "packages": {
    "vfs": ["vfs@github:collinstevens/vfs#0b6ea53abcdef", { "dependencies": { "dep": "^1.0.0" } }, "collinstevens-vfs-0b6ea53"],
    "dep": ["dep@1.0.0", "", {}, "SRI_DEP"]
  }
}"#
        .replace("SRI_DEP", &sri_dep);
    std::fs::write(tmp.path(), &content).unwrap();
    let graph = parse(tmp.path()).unwrap();

    // The vfs package parsed with its github: version and picked up
    // the transitive dep declared in the metadata slot.
    let vfs = graph.packages.values().find(|p| p.name == "vfs").unwrap();
    assert_eq!(
        vfs.dependencies.get("dep").map(String::as_str),
        Some("1.0.0")
    );
    // No SRI-shaped hash on the github entry → integrity stays None.
    assert!(vfs.integrity.is_none());

    // The adjacent registry dep's integrity must still round-trip —
    // proves the type-based introspection doesn't break the normal
    // 4-tuple path when mixed with a 3-tuple github entry.
    let dep = &graph.packages["dep@1.0.0"];
    assert_eq!(dep.integrity.as_deref(), Some(sri_dep.as_str()));

    let root = graph.importers.get(".").unwrap();
    assert!(root.iter().any(|d| d.name == "vfs"));
}

#[test]
fn test_parse_prefixless_local_tarball() {
    let tmp = tempfile::NamedTempFile::new().unwrap();
    let sri = fake_sri('t');
    let content = r#"{
  "lockfileVersion": 1,
  "workspaces": {
    "": {
      "dependencies": { "local-helper": "file:tarballs/local-helper-1.0.0.tgz" }
    }
  },
  "packages": {
    "local-helper": ["local-helper@tarballs/local-helper-1.0.0.tgz", {}, "SRI"]
  }
}"#
    .replace("SRI", &sri);
    std::fs::write(tmp.path(), &content).unwrap();

    let graph = parse(tmp.path()).unwrap();
    let pkg = graph.packages.values().next().unwrap();
    assert!(
        matches!(pkg.local_source, Some(LocalSource::Tarball(_))),
        "prefixless bun tarball ident must be LocalSource::Tarball, got {:?}",
        pkg.local_source
    );
}

/// Round-trip the same multi-version shape the npm writer test
/// uses: two versions of `bar`, one hoisted, one nested under
/// `foo`. The writer's bun-key form (`foo/bar` instead of
/// `node_modules/foo/node_modules/bar`) must round-trip through
/// the bun parser without losing the nested version.
#[test]
fn test_write_roundtrip_multi_version() {
    let tmp = tempfile::NamedTempFile::new().unwrap();
    let sri_top = fake_sri('t');
    let sri_foo = fake_sri('f');
    let sri_nested = fake_sri('n');
    let content = r#"{
  "lockfileVersion": 1,
  "workspaces": {
    "": {
      "dependencies": { "foo": "^1.0.0", "bar": "^2.0.0" }
    }
  },
  "packages": {
    "bar": ["bar@2.0.0", "", {}, "SRI_TOP"],
    "foo": ["foo@1.0.0", "", { "dependencies": { "bar": "^1.0.0" } }, "SRI_FOO"],
    "foo/bar": ["bar@1.0.0", "", {}, "SRI_NESTED"]
  }
}"#
    .replace("SRI_TOP", &sri_top)
    .replace("SRI_FOO", &sri_foo)
    .replace("SRI_NESTED", &sri_nested);
    std::fs::write(tmp.path(), &content).unwrap();
    let graph = parse(tmp.path()).unwrap();

    let manifest = aube_manifest::PackageJson {
        name: Some("test".to_string()),
        version: Some("1.0.0".to_string()),
        dependencies: [
            ("foo".to_string(), "^1.0.0".to_string()),
            ("bar".to_string(), "^2.0.0".to_string()),
        ]
        .into_iter()
        .collect(),
        ..Default::default()
    };

    let out = tempfile::NamedTempFile::new().unwrap();
    write(out.path(), &graph, &manifest).unwrap();
    let reparsed = parse(out.path()).unwrap();

    assert!(reparsed.packages.contains_key("bar@2.0.0"));
    assert!(reparsed.packages.contains_key("bar@1.0.0"));
    assert!(reparsed.packages.contains_key("foo@1.0.0"));
    assert_eq!(
        reparsed.packages["bar@2.0.0"].integrity.as_deref(),
        Some(sri_top.as_str())
    );
    assert_eq!(
        reparsed.packages["bar@1.0.0"].integrity.as_deref(),
        Some(sri_nested.as_str())
    );
    // foo's nested bar dep still resolves to 1.0.0 (nested)
    // rather than snapping to the hoisted 2.0.0.
    assert_eq!(
        reparsed.packages["foo@1.0.0"]
            .dependencies
            .get("bar")
            .map(String::as_str),
        Some("1.0.0")
    );
}

/// Byte-parity with a real `bun install`-generated lockfile — the
/// fixture at `tests/fixtures/bun-native.lock` was produced by
/// bun 1.3 against a `{ chalk, picocolors, semver }` manifest. A
/// parse → write round-trip must reproduce the exact bytes;
/// anything less means `aube install --no-frozen-lockfile` churns
/// someone's bun.lock in git when nothing in the graph moved.
/// Covers the format fixes (`configVersion`, no workspace
/// `version`, trailing commas, single-line package arrays) plus
/// the data-model fixes that ride with them (declared-range
/// preservation in `declared_dependencies`, `bin:` map
/// round-trip).
#[test]
fn test_write_byte_identical_to_native_bun() {
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/bun-native.lock");
    // Normalize line endings — Windows' `core.autocrlf=true` can
    // rewrite the checked-out fixture to CRLF even with
    // `.gitattributes eol=lf`; compare against LF form explicitly.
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
            "bun writer drifted from native bun output.\n\n--- expected ---\n{original}\n--- got ---\n{written}"
        );
    }
}

/// What bun 1.5.0 wrote for a workspace: projects on their own version of the
/// root's dependency and of one another's, one that links a sibling, one with a
/// peer the root serves, and two named like a package the root installs or that
/// one depends on.
#[test]
fn test_write_byte_identical_for_a_workspace() {
    let original = written_by_bun("bun-native-workspace.lock");

    // The lockfile records what each `package.json` declares.
    let project = tempfile::tempdir().unwrap();
    let recorded: serde_json::Value = serde_json::from_str(&strip_jsonc(&original)).unwrap();
    for (path, manifest) in recorded["workspaces"].as_object().unwrap() {
        let dir = project.path().join(path);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("package.json"), manifest.to_string()).unwrap();
    }
    let lock_path = project.path().join("bun.lock");
    std::fs::write(&lock_path, &original).unwrap();

    let graph = parse(&lock_path).unwrap();
    let version = |project: &str, name: &str| {
        let deps = graph.importers[project].iter();
        let dep = deps.clone().find(|dep| dep.name == name).unwrap();
        graph.packages[&dep.dep_path].version.as_str()
    };
    for (project, semver) in [
        (".", "7.8.6"),
        ("packages/app", "6.3.2"),
        ("packages/lib", "5.7.3"),
        ("packages/number", "6.0.0"),
        ("packages/odd", "6.3.2"),
    ] {
        assert_eq!(version(project, "semver"), semver, "{project}");
    }
    assert_writes_back(project.path(), &graph, &original);
}

fn written_by_bun(fixture: &str) -> String {
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
    std::fs::read_to_string(fixtures.join(fixture))
        .unwrap()
        .replace("\r\n", "\n")
}

fn assert_writes_back(project: &Path, graph: &LockfileGraph, original: &str) {
    let lock_path = project.join("bun.lock");
    let manifest = aube_manifest::PackageJson::from_path(&project.join("package.json")).unwrap();
    write(&lock_path, graph, &manifest).unwrap();
    let written = std::fs::read_to_string(&lock_path).unwrap();
    assert!(
        written == original,
        "--- expected ---\n{original}\n--- got ---\n{written}"
    );
}

/// Bun 1.5.0's lockfile for a root and a member with the same declarations, at
/// another version in each section. An optional declaration replaces one of the
/// others in the root alone. The member shares the version of the range that
/// counts with the root, and has an entry of its own for the version of another of
/// its sections. That one is what Bun's frozen install gives it.
#[test]
fn a_name_in_several_sections_is_read_and_written_as_bun_does() {
    let original = written_by_bun("bun-native-repeated-names.lock");
    let project = tempfile::tempdir().unwrap();
    let mut manifests = Vec::new();
    for (importer, head) in [
        (".", r#""name":"x","workspaces":["packages/*"]"#),
        ("packages/a", r#""name":"a","version":"1.0.0""#),
    ] {
        let manifest = format!(
            r#"{{{head},
            "dependencies": {{"is-number": "5.0.0", "ms": "2.0.0", "picocolors": "1.0.0"}},
            "devDependencies": {{"is-number": "6.0.0", "isarray": "1.0.0", "ms": "2.1.2"}},
            "optionalDependencies": {{"is-number": "7.0.0", "isarray": "2.0.5", "picocolors": "1.1.1"}}}}"#
        );
        let dir = project.path().join(importer);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("package.json"), &manifest).unwrap();
        manifests.push((
            importer.to_string(),
            serde_json::from_str::<aube_manifest::PackageJson>(&manifest).unwrap(),
        ));
    }
    let lock_path = project.path().join("bun.lock");
    std::fs::write(&lock_path, &original).unwrap();

    let graph = parse(&lock_path).unwrap();
    for (importer, expected) in [
        (".", ["6.0.0", "2.0.5", "2.1.2", "1.1.1"]),
        ("packages/a", ["7.0.0", "1.0.0", "2.0.0", "1.0.0"]),
    ] {
        let installed: BTreeMap<&str, &str> = graph.importers[importer]
            .iter()
            .map(|dep| {
                let version = graph.packages[&dep.dep_path].version.as_str();
                (dep.name.as_str(), version)
            })
            .collect();
        let names = ["is-number", "isarray", "ms", "picocolors"];
        let expected = BTreeMap::from_iter(names.into_iter().zip(expected));
        assert_eq!(installed, expected, "{importer}");
    }
    let drift = graph.check_drift_workspace_for_kind(
        crate::Projects::unlinked(&manifests),
        &Default::default(),
        &[],
        &BTreeMap::new(),
        true,
        crate::LockfileKind::Bun,
    );
    assert_eq!(drift, crate::DriftStatus::Fresh);
    assert_writes_back(project.path(), &graph, &original);
}

/// RT-1: the top-level metadata blocks must round-trip
/// byte-identically in bun's native order — `trustedDependencies →
/// patchedDependencies → overrides → catalog` (between `workspaces`
/// and `packages`). The pre-existing byte-identity fixture carries no
/// top-level metadata blocks, so a wrong block order slipped through.
///
/// Scope note: this asserts byte-identity for the four blocks bun and
/// nub render identically (block *order* — B-7). The named-`catalogs`
/// multi-line render and the empty-`packages` collapse are their own
/// rendering concerns, covered by the two byte-identity tests below
/// (`test_write_byte_identical_named_catalogs_multiline` and
/// `test_write_byte_identical_empty_packages_collapses`).
#[test]
fn test_write_byte_identical_top_level_block_order() {
    let tmp = tempfile::NamedTempFile::new().unwrap();
    let sri = fake_sri('a');
    // Hand-authored in bun 1.3.x's exact JSONC style: 2-space indent,
    // trailing commas on nested-object members, blocks in bun's order,
    // a non-empty `packages` section.
    let original = format!(
        r#"{{
  "lockfileVersion": 1,
  "configVersion": 1,
  "workspaces": {{
    "": {{
      "name": "root",
      "dependencies": {{
        "lodash": "^4.17.21",
      }},
    }},
  }},
  "trustedDependencies": [
    "esbuild",
    "sharp",
  ],
  "patchedDependencies": {{
    "lodash@4.17.21": "patches/lodash@4.17.21.patch",
  }},
  "overrides": {{
    "lodash": "^4.17.21",
  }},
  "catalog": {{
    "react": "^18.2.0",
  }},
  "packages": {{
    "lodash": ["lodash@4.17.21", "", {{}}, "{sri}"],
  }}
}}
"#
    );
    std::fs::write(tmp.path(), &original).unwrap();
    let graph = parse(tmp.path()).unwrap();

    let manifest = aube_manifest::PackageJson {
        name: Some("root".to_string()),
        dependencies: [("lodash".to_string(), "^4.17.21".to_string())]
            .into_iter()
            .collect(),
        ..Default::default()
    };
    let out = tempfile::NamedTempFile::new().unwrap();
    write(out.path(), &graph, &manifest).unwrap();
    let written = std::fs::read_to_string(out.path()).unwrap();

    assert_eq!(
        written, original,
        "top-level block order/rendering drifted from bun's native output"
    );

    // Named `catalogs` still round-trips through parse (the byte-render
    // of its inner object is a separate, tracked drift) — guard the
    // data path here so the block isn't silently dropped.
    let with_catalogs = r#"{
  "lockfileVersion": 1,
  "workspaces": { "": { "name": "root" } },
  "catalogs": {
    "evens": { "date-fns": "^2.30.0" }
  },
  "packages": {}
}"#;
    std::fs::write(tmp.path(), with_catalogs).unwrap();
    let graph2 = parse(tmp.path()).unwrap();
    assert_eq!(
        graph2.catalogs["evens"]["date-fns"].specifier, "^2.30.0",
        "named catalogs must survive parse"
    );
    let out2 = tempfile::NamedTempFile::new().unwrap();
    write(out2.path(), &graph2, &manifest).unwrap();
    let reparsed = parse(out2.path()).unwrap();
    assert_eq!(
        reparsed.catalogs["evens"]["date-fns"].specifier, "^2.30.0",
        "named catalogs must survive a write→reparse round-trip"
    );
}

/// R-1: a named `catalogs` block must render byte-identically to bun's
/// native writer — the inner per-catalog object is MULTI-LINE (one dep
/// per indented line, trailing comma on each, including the last), not
/// nub's earlier inline `{ "k": v }` form. bun's writer
/// (`bun.lock.zig`) emits the catalog name, then each dep on its own
/// 6-space-indented line, then a 4-space-dedented `},`, then the outer
/// 2-space `},`. Any lockfile carrying named catalogs would otherwise
/// round-trip to a byte sequence bun never produces (a gratuitous diff
/// against `bun install`'s own output).
#[test]
fn test_write_byte_identical_named_catalogs_multiline() {
    let tmp = tempfile::NamedTempFile::new().unwrap();
    // Hand-authored in bun 1.3.x's exact JSONC style. Two deps in the
    // named catalog so the multi-line, one-per-line rendering (and the
    // trailing comma on the last dep) is exercised.
    let original = r#"{
  "lockfileVersion": 1,
  "configVersion": 1,
  "workspaces": {
    "": {
      "name": "root",
    },
  },
  "catalogs": {
    "evens": {
      "date-fns": "^2.30.0",
      "lodash": "^4.17.21",
    },
  },
  "packages": {}
}
"#;
    std::fs::write(tmp.path(), original).unwrap();
    let graph = parse(tmp.path()).unwrap();
    let manifest = aube_manifest::PackageJson {
        name: Some("root".to_string()),
        ..Default::default()
    };
    let out = tempfile::NamedTempFile::new().unwrap();
    write(out.path(), &graph, &manifest).unwrap();
    let written = std::fs::read_to_string(out.path()).unwrap();
    assert_eq!(
        written, original,
        "named-catalogs block must render multi-line, byte-identical to bun"
    );
}

/// R-2: an EMPTY `packages` block must collapse to `"packages": {}` on
/// a single line, matching bun's writer (which emits `"packages": {`
/// then a bare closing `}` via its `first` guard when no entries are
/// written) — never nub's earlier multi-line `"packages": {\n  }`. A
/// dependency-free root is the canonical trigger.
#[test]
fn test_write_byte_identical_empty_packages_collapses() {
    let tmp = tempfile::NamedTempFile::new().unwrap();
    let original = r#"{
  "lockfileVersion": 1,
  "configVersion": 1,
  "workspaces": {
    "": {
      "name": "root",
    },
  },
  "packages": {}
}
"#;
    std::fs::write(tmp.path(), original).unwrap();
    let graph = parse(tmp.path()).unwrap();
    let manifest = aube_manifest::PackageJson {
        name: Some("root".to_string()),
        ..Default::default()
    };
    let out = tempfile::NamedTempFile::new().unwrap();
    write(out.path(), &graph, &manifest).unwrap();
    let written = std::fs::read_to_string(out.path()).unwrap();
    assert_eq!(
        written, original,
        "empty packages block must collapse to `{{}}`, byte-identical to bun"
    );
}

/// RT-2: a non-default registry URL in npm tuple slot 1 must survive a
/// round-trip. bun writes the full registry/tarball URL at slot 1 for
/// a scoped/private-registry dep (`""` only for the default registry);
/// dropping it re-routes the next resolve to the default npm registry
/// (404 / name-squat risk). The pre-existing fixture only has
/// default-registry (`""`) entries, so the data-loss slipped through.
#[test]
fn test_write_byte_identical_non_default_registry_url() {
    let tmp = tempfile::NamedTempFile::new().unwrap();
    let sri = fake_sri('a');
    // `@acme/widget` resolves from a private registry — its full
    // tarball URL sits in slot 1. `picocolors` is a default-registry
    // dep with the empty slot, so both branches are exercised.
    let original = format!(
        r#"{{
  "lockfileVersion": 1,
  "configVersion": 1,
  "workspaces": {{
    "": {{
      "name": "root",
      "dependencies": {{
        "@acme/widget": "^1.0.0",
        "picocolors": "^1.1.1",
      }},
    }},
  }},
  "packages": {{
    "@acme/widget": ["@acme/widget@1.0.0", "https://npm.acme.internal/@acme/widget/-/widget-1.0.0.tgz", {{}}, "{sri}"],

    "picocolors": ["picocolors@1.1.1", "", {{}}, "{sri}"],
  }}
}}
"#
    );
    std::fs::write(tmp.path(), &original).unwrap();
    let graph = parse(tmp.path()).unwrap();

    // The private-registry URL must land on the model, not be dropped.
    assert_eq!(
        graph.packages["@acme/widget@1.0.0"].tarball_url.as_deref(),
        Some("https://npm.acme.internal/@acme/widget/-/widget-1.0.0.tgz"),
        "non-default registry URL dropped on parse"
    );
    // The default-registry dep keeps the empty slot (None on the model).
    assert_eq!(
        graph.packages["picocolors@1.1.1"].tarball_url, None,
        "default-registry empty slot must parse to None, not a literal empty URL"
    );

    let manifest = aube_manifest::PackageJson {
        name: Some("root".to_string()),
        dependencies: [
            ("@acme/widget".to_string(), "^1.0.0".to_string()),
            ("picocolors".to_string(), "^1.1.1".to_string()),
        ]
        .into_iter()
        .collect(),
        ..Default::default()
    };
    let out = tempfile::NamedTempFile::new().unwrap();
    write(out.path(), &graph, &manifest).unwrap();
    let written = std::fs::read_to_string(out.path()).unwrap();

    assert_eq!(
        written, original,
        "non-default registry URL or default empty-slot drifted on re-emit"
    );
}

/// RT-3: a package carrying both `bin` and `os`/`cpu` must emit them in
/// bun's meta-object order — `os → cpu → libc → bin` (bin LAST). The
/// pre-existing fixtures never had a single entry with both, so the
/// wrong `bin`-before-platform-filters order slipped through.
#[test]
fn test_write_byte_identical_bin_after_platform_filters() {
    let tmp = tempfile::NamedTempFile::new().unwrap();
    let sri = fake_sri('a');
    // `esbuild` ships a `bin` AND platform filters — bun renders
    // `os`, then `cpu`, then `bin` last on the meta object.
    let original = format!(
        r#"{{
  "lockfileVersion": 1,
  "configVersion": 1,
  "workspaces": {{
    "": {{
      "name": "root",
      "dependencies": {{
        "esbuild": "^0.21.0",
      }},
    }},
  }},
  "packages": {{
    "esbuild": ["esbuild@0.21.0", "", {{ "os": [ "linux", "darwin", ], "cpu": [ "x64", "arm64", ], "bin": {{ "esbuild": "bin/esbuild" }} }}, "{sri}"],
  }}
}}
"#
    );
    std::fs::write(tmp.path(), &original).unwrap();
    let graph = parse(tmp.path()).unwrap();

    let manifest = aube_manifest::PackageJson {
        name: Some("root".to_string()),
        dependencies: [("esbuild".to_string(), "^0.21.0".to_string())]
            .into_iter()
            .collect(),
        ..Default::default()
    };
    let out = tempfile::NamedTempFile::new().unwrap();
    write(out.path(), &graph, &manifest).unwrap();
    let written = std::fs::read_to_string(out.path()).unwrap();

    assert_eq!(
        written, original,
        "per-package meta field order (os/cpu/libc then bin) drifted from bun's output"
    );
}

/// What bun 1.5.0 wrote for packages that declare each of these.
#[test]
fn platforms_are_recorded_as_bun_records_them() {
    use super::platform::{CPU, OS, recorded, recorded_libc};
    let list = |names: &[&str]| names.iter().map(|n| n.to_string()).collect::<Vec<_>>();

    for (declared, expected) in [
        (&["darwin"][..], json!("darwin")),
        (&["darwin", "linux"], json!(["linux", "darwin"])),
        (&["linux", "!darwin"], json!("linux")),
        (&["linux", "netbsd"], json!("linux")),
        (&["netbsd"], json!("none")),
        (&["!win32"], json!("!win32")),
        (&["!win32", "!aix"], json!(["!aix", "!win32"])),
        // The refused names are written unless the allowed ones are fewer.
        (
            &["darwin", "linux", "win32", "freebsd"],
            json!(["!aix", "!sunos", "!android", "!openbsd"]),
        ),
        (
            &["darwin", "linux", "win32", "freebsd", "openbsd"],
            json!(["!aix", "!sunos", "!android"]),
        ),
        // Every platform is allowed.
        (&[], json!(null)),
        (&["any"], json!(null)),
        (&["!netbsd"], json!(null)),
        (OS, json!(null)),
    ] {
        let recorded = recorded(OS, &list(declared)).unwrap_or_default();
        assert_eq!(recorded, expected, "os {declared:?}");
    }
    for (declared, expected) in [
        (&["arm64", "x64"][..], json!(["x64", "arm64"])),
        (&["!arm", "!ia32"], json!(["!arm", "!ia32"])),
        (&["riscv64"], json!("none")),
    ] {
        let recorded = recorded(CPU, &list(declared)).unwrap_or_default();
        assert_eq!(recorded, expected, "cpu {declared:?}");
    }
    for (declared, expected) in [
        (&["glibc"][..], json!("glibc")),
        (&["!musl"], json!("glibc")),
        (&["glibc", "musl"], json!(null)),
        (&[], json!(null)),
    ] {
        let recorded = recorded_libc(&list(declared)).unwrap_or_default();
        assert_eq!(recorded, expected, "libc {declared:?}");
    }
}

/// bun takes a package's platforms from the registry alone, and goes by what an entry
/// says, so a required archive has none, whatever its manifest declares. An optional one
/// does, in bun's form, or a frozen install would download those of every system.
#[test]
fn an_archives_platforms_are_recorded_only_if_it_is_optional() {
    let sri = fake_sri('a');
    let lock = |archive_meta: &str| {
        format!(
            r#"{{
  "lockfileVersion": 1,
  "configVersion": 1,
  "workspaces": {{
    "": {{
      "name": "root",
      "dependencies": {{
        "archive": "./archive.tgz",
        "registry": "1.0.0",
      }},
    }},
  }},
  "packages": {{
    "archive": ["archive@./archive.tgz", {archive_meta}, "{sri}"],

    "registry": ["registry@1.0.0", "", {{ "os": "linux", "cpu": "x64", "libc": "glibc" }}, "{sri}"],
  }}
}}
"#
        )
    };
    let manifest = aube_manifest::PackageJson {
        name: Some("root".to_string()),
        dependencies: [("archive", "./archive.tgz"), ("registry", "1.0.0")]
            .map(|(name, spec)| (name.to_string(), spec.to_string()))
            .into(),
        ..Default::default()
    };
    let file = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(file.path(), lock(r#"{ "os": ["linux"] }"#)).unwrap();
    let mut graph = parse(file.path()).unwrap();
    for (optional, archive_meta) in [(false, "{}"), (true, r#"{ "os": "linux" }"#)] {
        for pkg in graph.packages.values_mut() {
            pkg.optional = optional;
        }
        write(file.path(), &graph, &manifest).unwrap();
        let written = std::fs::read_to_string(file.path()).unwrap();
        assert_eq!(written, lock(archive_meta), "optional: {optional}");
    }
}

/// Bun lists what a package's tarball ships below the package, and marks what its
/// `bundleDependencies` name. It installs none of that, but would anywhere else.
#[test]
fn what_a_tarball_ships_stays_below_its_package() {
    let sri = fake_sri('a');
    let lock = |entries: &[(&str, &str)]| {
        let entries = entries.iter().map(|(key, meta)| {
            let (key, version) = key.split_once(' ').unwrap();
            let name = super::source::bun_key_to_alias_name(key);
            format!(r#"    "{key}": ["{name}@{version}", "", {meta}, "{sri}"],"#)
        });
        let entries: Vec<String> = entries.collect();
        format!(
            r#"{{
  "lockfileVersion": 1,
  "configVersion": 1,
  "workspaces": {{
    "": {{
      "name": "root",
      "dependencies": {{
        "bundler": "1.0.0",
        "deep": "1.1.0",
        "y": "2.0.0",
        "z": "2.0.0",
      }},
    }},
  }},
  "packages": {{
{}
  }}
}}
"#,
            entries.join("\n\n")
        )
    };
    const LISTS_ALL: &str =
        r#"{ "dependencies": { "@s/in": "^1.0.0", "deep": "^1.0.0", "z": "^1.0.0" } }"#;
    const OF_DEEP: &str = r#"{ "dependencies": { "y": "^1.0.0", "z": "^3.0.0" } }"#;
    const NEEDS_Y_2: &str = r#"{ "dependencies": { "y": "^2.0.0" } }"#;
    let of_bun = [
        ("bundler 1.0.0", LISTS_ALL),
        ("deep 1.1.0", OF_DEEP),
        ("y 2.0.0", "{}"),
        ("z 2.0.0", "{}"),
        (
            "bundler/@s/in 1.0.0",
            r#"{ "bundled": true, "bin": { "in": "in.js" } }"#,
        ),
        (
            "bundler/deep 1.1.0",
            r#"{ "dependencies": { "y": "^1.0.0", "z": "^3.0.0" }, "bundled": true }"#,
        ),
        ("bundler/y 1.0.0", "{}"),
        ("bundler/z 1.0.0", NEEDS_Y_2),
        ("deep/y 1.0.0", "{}"),
        ("deep/z 3.0.0", "{}"),
        ("bundler/deep/z 3.0.0", "{}"),
        ("bundler/z/y 2.0.0", "{}"),
    ];
    let manifest = json!({
        "name": "root",
        "dependencies": { "bundler": "1.0.0", "deep": "1.1.0", "y": "2.0.0", "z": "2.0.0" },
    });
    let read = |text: &str| {
        let file = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(file.path(), text).unwrap();
        parse(file.path()).unwrap()
    };
    let bun_s = lock(&of_bun);
    let mut graph = read(&bun_s);
    assert_eq!(written(&graph, manifest.clone()), bun_s, "read and written");

    let mut marked_elsewhere = of_bun;
    marked_elsewhere[1].1 =
        r#"{ "dependencies": { "y": "^1.0.0", "z": "^3.0.0" }, "bundled": true }"#;
    assert_eq!(
        written(&read(&lock(&marked_elsewhere)), manifest.clone()),
        bun_s,
        "with a mark that Nub once put on the project's own copy"
    );

    // As a resolve has it, which knows the names and reaches none of the packages.
    let bundler = graph.packages.get_mut("bundler@1.0.0").unwrap();
    for name in ["@s/in", "deep"] {
        bundler.dependencies.remove(name).unwrap();
        bundler.bundled_dependencies.push(name.to_string());
    }
    bundler.bun_bundled.clear();
    graph.packages.remove("@s/in@1.0.0").unwrap();
    let unrecorded = [
        ("bundler 1.0.0", r#"{ "dependencies": { "z": "^1.0.0" } }"#),
        ("deep 1.1.0", OF_DEEP),
        ("y 2.0.0", "{}"),
        ("z 2.0.0", "{}"),
        ("bundler/z 1.0.0", NEEDS_Y_2),
        ("deep/y 1.0.0", "{}"),
        ("deep/z 3.0.0", "{}"),
    ];
    assert_eq!(
        written(&graph, manifest.clone()),
        lock(&unrecorded),
        "without Bun's entries nothing names what is shipped"
    );
    // As npm's lockfile has it where the tarball lacks a package that is listed.
    let mut unshipped = graph.clone();
    let bundler = unshipped.packages.get_mut("bundler@1.0.0").unwrap();
    bundler.dependencies.insert("y".into(), "1.0.0".into());
    let declared = &mut bundler.declared_dependencies;
    declared.insert("y".into(), "^1.0.0".into());
    bundler.bundled_dependencies.push("y".into());
    bundler.bundled_packages = Some(Vec::new());
    let mut with_y = unrecorded.to_vec();
    with_y[0].1 = r#"{ "dependencies": { "y": "^1.0.0", "z": "^1.0.0" } }"#;
    with_y.insert(4, ("bundler/y 1.0.0", "{}"));
    with_y.push(("bundler/z/y 2.0.0", "{}"));
    assert_eq!(
        written(&unshipped, manifest.clone()),
        lock(&with_y),
        "what the tarball lacks is listed and placed like any other"
    );
    graph.overlay_metadata_from(&read(&bun_s));
    assert_eq!(written(&graph, manifest), bun_s, "over Bun's lockfile");
}

/// A resolve reads a local archive again, and with it the version, which `bun.lock` lacks.
#[test]
fn a_rewrite_keeps_what_bun_has_below_an_archive() {
    let sri = fake_sri('a');
    let lock = format!(
        r#"{{
  "lockfileVersion": 1,
  "configVersion": 1,
  "workspaces": {{
    "": {{
      "name": "root",
      "dependencies": {{
        "archive": "./archive.tgz",
      }},
    }},
  }},
  "packages": {{
    "archive": ["archive@./archive.tgz", {{ "dependencies": {{ "y": "^1.0.0" }}, "bin": {{ "it": "it.js" }} }}, "{sri}"],

    "archive/y": ["y@1.0.0", "", {{ "bundled": true }}, "{sri}"],
  }}
}}
"#
    );
    let manifest = json!({ "name": "root", "dependencies": { "archive": "./archive.tgz" } });
    let file = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(file.path(), &lock).unwrap();
    let locked = parse(file.path()).unwrap();

    let rewritten = |integrity: Option<String>| {
        let mut graph = locked.clone();
        graph.packages.retain(|_, pkg| pkg.name == "archive");
        let archive = graph.packages.values_mut().next().unwrap();
        archive.version = "1.2.3".into();
        archive.version_unrecorded = false;
        archive.integrity = integrity;
        archive.dependencies.clear();
        archive.extra_meta.clear();
        archive.bin.clear();
        archive.bundled_dependencies = vec!["y".into()];
        archive.bun_bundled.clear();
        graph.overlay_metadata_from(&locked);
        written(&graph, manifest.clone())
    };
    assert_eq!(rewritten(Some(sri.clone())), lock);
    for integrity in [Some(fake_sri('b')), None] {
        let changed = rewritten(integrity);
        for gone in ["archive/y", "it.js"] {
            assert!(!changed.contains(gone), "{gone}: {changed}");
        }
    }
}

/// `configVersion` must echo back whatever was parsed, not a
/// hardcoded `1`. Regression guard for a future bun release that
/// bumps the field — without this, aube would silently downgrade
/// every re-emit and drift against bun's own output.
#[test]
fn test_write_roundtrips_config_version() {
    let project = tempfile::TempDir::new().unwrap();
    let pj = project.path().join("package.json");
    std::fs::write(&pj, r#"{"name":"root","dependencies":{}}"#).unwrap();
    let lock_path = project.path().join("bun.lock");
    std::fs::write(
        &lock_path,
        r#"{
  "lockfileVersion": 1,
  "configVersion": 42,
  "workspaces": {
    "": { "name": "root" }
  },
  "packages": {}
}"#,
    )
    .unwrap();

    let graph = parse(&lock_path).unwrap();
    assert_eq!(graph.bun_config_version, Some(42));

    let manifest = aube_manifest::PackageJson::from_path(&pj).unwrap();
    write(&lock_path, &graph, &manifest).unwrap();
    let written = std::fs::read_to_string(&lock_path).unwrap();
    assert!(
        written.contains("\"configVersion\": 42,"),
        "configVersion must round-trip verbatim, got:\n{written}"
    );

    // Bun reads and writes a lockfile from before the field as 0.
    let older = written.replace("  \"configVersion\": 42,\n", "");
    std::fs::write(&lock_path, older).unwrap();
    let graph = parse(&lock_path).unwrap();
    write(&lock_path, &graph, &manifest).unwrap();
    let written = std::fs::read_to_string(&lock_path).unwrap();
    assert!(written.contains("\"configVersion\": 0,"), "{written}");
}

/// Hand-authored bun.lock with two workspace entries (root and
/// `packages/app`) round-trips through the parser with both
/// importers populated, and the writer regenerates both
/// workspace entries from the on-disk manifests.
#[test]
fn test_parse_and_write_multi_workspace() {
    use tempfile::TempDir;
    let sri_foo = fake_sri('a');
    let sri_bar = fake_sri('b');

    let project = TempDir::new().unwrap();
    let project_dir = project.path();
    std::fs::write(
        project_dir.join("package.json"),
        r#"{"name":"root","version":"1.0.0","dependencies":{"foo":"^1.0.0"}}"#,
    )
    .unwrap();
    std::fs::create_dir_all(project_dir.join("packages/app")).unwrap();
    std::fs::write(
        project_dir.join("packages/app/package.json"),
        r#"{"name":"app","version":"2.0.0","dependencies":{"bar":"^3.0.0"}}"#,
    )
    .unwrap();

    let lock_path = project_dir.join("bun.lock");
    let content = r#"{
  "lockfileVersion": 1,
  "workspaces": {
    "": {
      "name": "root",
      "version": "1.0.0",
      "dependencies": { "foo": "^1.0.0" }
    },
    "packages/app": {
      "name": "app",
      "version": "2.0.0",
      "dependencies": { "bar": "^3.0.0" }
    }
  },
  "packages": {
    "foo": ["foo@1.2.3", "", {}, "SRI_FOO"],
    "bar": ["bar@3.1.0", "", {}, "SRI_BAR"]
  }
}"#
    .replace("SRI_FOO", &sri_foo)
    .replace("SRI_BAR", &sri_bar);
    std::fs::write(&lock_path, content).unwrap();

    let graph = parse(&lock_path).unwrap();

    // Both importers are populated with their own direct deps.
    let root = graph.importers.get(".").expect("root importer");
    assert_eq!(root.len(), 1);
    assert_eq!(root[0].name, "foo");
    assert_eq!(root[0].dep_path, "foo@1.2.3");

    let app = graph
        .importers
        .get("packages/app")
        .expect("packages/app importer");
    assert_eq!(app.len(), 1);
    assert_eq!(app[0].name, "bar");
    assert_eq!(app[0].dep_path, "bar@3.1.0");

    // Now write the graph back out and re-parse. The non-root
    // workspace entry must survive the round-trip. Write into the
    // same project dir so the writer can find
    // `packages/app/package.json` alongside the lockfile.
    let manifest =
        aube_manifest::PackageJson::from_path(&project_dir.join("package.json")).unwrap();
    std::fs::remove_file(&lock_path).unwrap();
    write(&lock_path, &graph, &manifest).unwrap();

    let reparsed = parse(&lock_path).unwrap();
    assert!(reparsed.importers.contains_key("."));
    assert!(reparsed.importers.contains_key("packages/app"));
    let app = &reparsed.importers["packages/app"];
    assert_eq!(app.len(), 1);
    assert_eq!(app[0].name, "bar");
    assert_eq!(app[0].dep_path, "bar@3.1.0");
    // And the raw text keeps the workspace block by key.
    let raw = std::fs::read_to_string(&lock_path).unwrap();
    assert!(raw.contains("\"packages/app\""));
    assert!(raw.contains("\"name\": \"app\""));
}

/// Non-root workspace entries must carry `version`, `bin`, and
/// `optionalPeers` (bun's compact form of
/// `peerDependenciesMeta[name].optional`). Root stays minimal —
/// bun's own output omits those three on the root entry because
/// the adjacent project `package.json` is authoritative.
#[test]
fn test_write_workspace_entry_carries_version_bin_and_optional_peers() {
    use tempfile::TempDir;

    let project = TempDir::new().unwrap();
    let project_dir = project.path();
    std::fs::write(
        project_dir.join("package.json"),
        r#"{
  "name": "root",
  "version": "1.0.0",
  "bin": "./bin.mjs",
  "peerDependencies": { "kysely": "*" },
  "peerDependenciesMeta": { "kysely": { "optional": true } }
}"#,
    )
    .unwrap();
    std::fs::create_dir_all(project_dir.join("packages/drifti")).unwrap();
    std::fs::write(
        project_dir.join("packages/drifti/package.json"),
        r#"{
  "name": "@redact/drifti",
  "version": "0.0.1",
  "bin": { "drifti": "./dist/cli/bin.mjs" },
  "peerDependencies": {
    "@electric-sql/pglite": "*",
    "kysely": "*"
  },
  "peerDependenciesMeta": {
    "kysely": { "optional": true },
    "@electric-sql/pglite": { "optional": true },
    "not-optional": { "optional": false }
  }
}"#,
    )
    .unwrap();

    let mut importers = BTreeMap::new();
    importers.insert(".".to_string(), vec![]);
    importers.insert("packages/drifti".to_string(), vec![]);
    let graph = LockfileGraph {
        importers,
        ..Default::default()
    };

    let manifest =
        aube_manifest::PackageJson::from_path(&project_dir.join("package.json")).unwrap();
    let lock_path = project_dir.join("bun.lock");
    write(&lock_path, &graph, &manifest).unwrap();

    let raw = std::fs::read_to_string(&lock_path).unwrap();
    let v: serde_json::Value = serde_json::from_str(&strip_jsonc(&raw)).unwrap();
    let drifti = &v["workspaces"]["packages/drifti"];
    assert_eq!(drifti["name"], "@redact/drifti");
    assert_eq!(drifti["version"], "0.0.1");
    assert_eq!(drifti["bin"]["drifti"], "./dist/cli/bin.mjs");
    // Sorted alphabetically even though package.json lists keys
    // out of order, and the `optional: false` entry is excluded.
    // bun has each name on its own line.
    let optional_peers = r#"
      "optionalPeers": [
        "@electric-sql/pglite",
        "kysely",
      ],
"#;
    assert!(raw.contains(optional_peers), "{raw}");

    // So is each command, which is in one line only under `packages`.
    let bin = r#"
      "bin": {
        "drifti": "./dist/cli/bin.mjs",
      },
"#;
    assert!(raw.contains(bin), "{raw}");

    // The root's entry has everything but its version and commands.
    let root = &v["workspaces"][""];
    assert!(
        root.get("version").is_none(),
        "root carried version: {root}"
    );
    assert!(root.get("bin").is_none(), "root carried bin: {root}");
    assert_eq!(root["optionalPeers"], serde_json::json!(["kysely"]));
}

/// Workspace-link packages must appear in `packages:` as
/// `[name@workspace:path]` so `bun install --frozen-lockfile`
/// can wire up the workspace dep without re-reading every
/// workspace package.json. Dropping them produces a lockfile
/// that errors with "Cannot find package" on the next install.
#[test]
fn test_write_emits_workspace_link_packages() {
    use crate::LocalSource;
    use std::path::PathBuf;

    let tmp_dir = tempfile::TempDir::new().unwrap();
    let project_dir = tmp_dir.path();
    std::fs::write(
        project_dir.join("package.json"),
        r#"{"name":"root","version":"1.0.0"}"#,
    )
    .unwrap();
    std::fs::create_dir_all(project_dir.join("packages/app")).unwrap();
    std::fs::write(
        project_dir.join("packages/app/package.json"),
        r#"{"name":"my-app","version":"0.1.0"}"#,
    )
    .unwrap();

    let mut packages = BTreeMap::new();
    packages.insert(
        "my-app@0.1.0".to_string(),
        LockedPackage {
            name: "my-app".to_string(),
            version: "0.1.0".to_string(),
            dep_path: "my-app@0.1.0".to_string(),
            local_source: Some(LocalSource::Link(PathBuf::from("packages/app"))),
            ..Default::default()
        },
    );
    let mut importers = BTreeMap::new();
    importers.insert(".".to_string(), vec![]);
    importers.insert("packages/app".to_string(), vec![]);
    let graph = LockfileGraph {
        importers,
        packages,
        ..Default::default()
    };

    let manifest =
        aube_manifest::PackageJson::from_path(&project_dir.join("package.json")).unwrap();
    let lock_path = project_dir.join("bun.lock");
    write(&lock_path, &graph, &manifest).unwrap();

    let raw = std::fs::read_to_string(&lock_path).unwrap();
    let v: serde_json::Value = serde_json::from_str(&strip_jsonc(&raw)).unwrap();
    let pkgs = v["packages"].as_object().unwrap();
    let entry = pkgs
        .get("my-app")
        .expect("workspace-link package missing from `packages`");
    let arr = entry.as_array().expect("entry must be a JSON array");
    assert_eq!(arr.len(), 1, "no-deps workspace entry must be `[ident]`");
    assert_eq!(arr[0].as_str(), Some("my-app@workspace:packages/app"));
    let ws = v["workspaces"].as_object().unwrap();
    assert!(ws.contains_key("packages/app"));
}

/// An edge between two projects is under `workspaces`, and the entries under
/// `packages` are the projects' paths alone, as bun writes them.
#[test]
fn test_write_preserves_workspace_to_workspace_dep_edge() {
    use crate::LocalSource;
    use std::path::PathBuf;
    use tempfile::TempDir;

    let project = TempDir::new().unwrap();
    let project_dir = project.path();
    std::fs::write(
        project_dir.join("package.json"),
        r#"{"name":"root","version":"1.0.0"}"#,
    )
    .unwrap();
    std::fs::create_dir_all(project_dir.join("packages/app")).unwrap();
    std::fs::create_dir_all(project_dir.join("packages/lib")).unwrap();
    std::fs::write(
        project_dir.join("packages/app/package.json"),
        r#"{"name":"app","version":"0.1.0","dependencies":{"lib":"workspace:*"}}"#,
    )
    .unwrap();
    std::fs::write(
        project_dir.join("packages/lib/package.json"),
        r#"{"name":"lib","version":"0.1.0"}"#,
    )
    .unwrap();

    let mut packages = BTreeMap::new();
    packages.insert(
        "app@workspace:packages/app".to_string(),
        LockedPackage {
            name: "app".to_string(),
            version: "workspace:packages/app".to_string(),
            dep_path: "app@workspace:packages/app".to_string(),
            local_source: Some(LocalSource::Link(PathBuf::from("packages/app"))),
            dependencies: [("lib".to_string(), "workspace:packages/lib".to_string())].into(),
            declared_dependencies: [("lib".to_string(), "workspace:*".to_string())].into(),
            ..Default::default()
        },
    );
    packages.insert(
        "lib@workspace:packages/lib".to_string(),
        LockedPackage {
            name: "lib".to_string(),
            version: "workspace:packages/lib".to_string(),
            dep_path: "lib@workspace:packages/lib".to_string(),
            local_source: Some(LocalSource::Link(PathBuf::from("packages/lib"))),
            ..Default::default()
        },
    );
    let mut importers = BTreeMap::new();
    importers.insert(".".to_string(), vec![]);
    importers.insert("packages/app".to_string(), vec![]);
    importers.insert("packages/lib".to_string(), vec![]);
    let graph = LockfileGraph {
        importers,
        packages,
        ..Default::default()
    };

    let manifest =
        aube_manifest::PackageJson::from_path(&project_dir.join("package.json")).unwrap();
    let lock_path = project_dir.join("bun.lock");
    write(&lock_path, &graph, &manifest).unwrap();

    let raw = std::fs::read_to_string(&lock_path).unwrap();
    let v: serde_json::Value = serde_json::from_str(&strip_jsonc(&raw)).unwrap();
    assert_eq!(
        v["workspaces"]["packages/app"]["dependencies"]["lib"],
        "workspace:*"
    );
    assert_eq!(
        v["packages"],
        serde_json::json!({
            "app": ["app@workspace:packages/app"],
            "lib": ["lib@workspace:packages/lib"],
        })
    );
}

/// What bun 1.5.0 wrote for the folders it links, with their commands: one in the project,
/// one outside that isn't there any more, one that `bun link` registered under a name, and
/// the workspace's root, on which a member depends.
#[test]
fn linked_folders_are_written_as_bun_writes_them() {
    let original = r#"{
  "lockfileVersion": 1,
  "configVersion": 1,
  "workspaces": {
    "": {
      "name": "app",
      "dependencies": {
        "local": "link:./local",
        "registered": "link:registered",
      },
    },
    "packages/m": {
      "name": "m",
      "version": "1.0.0",
      "dependencies": {
        "app": "workspace:*",
        "shared": "link:../../../shared",
      },
    },
  },
  "packages": {
    "app": ["app@root:", { "bin": { "app": "a.js" } }],

    "local": ["local@link:./local", { "bin": "cli.js" }],

    "m": ["m@workspace:packages/m"],

    "registered": ["registered@link:registered", {}],

    "shared": ["shared@link:../shared", { "binDir": "./bin" }],
  }
}
"#;
    let project = tempfile::tempdir().unwrap();
    let recorded: serde_json::Value = serde_json::from_str(&strip_jsonc(original)).unwrap();
    for (path, manifest) in recorded["workspaces"].as_object().unwrap() {
        let dir = project.path().join(path);
        std::fs::create_dir_all(&dir).unwrap();
        let mut manifest = manifest.clone();
        if path.is_empty() {
            manifest["bin"] = serde_json::json!({ "app": "a.js" });
        }
        std::fs::write(dir.join("package.json"), manifest.to_string()).unwrap();
    }
    std::fs::create_dir(project.path().join("local")).unwrap();
    let local = r#"{ "name": "local", "version": "1.0.0", "bin": "cli.js" }"#;
    std::fs::write(project.path().join("local/package.json"), local).unwrap();
    let lock_path = project.path().join("bun.lock");
    std::fs::write(&lock_path, original).unwrap();
    let mut graph = parse(&lock_path).unwrap();
    assert_writes_back(project.path(), &graph, original);

    // A fresh resolve keys a link by its path, and leaves the root without a package.
    for deps in graph.importers.values_mut() {
        for dep in deps {
            let mut package = graph.packages.remove(&dep.dep_path).unwrap();
            let link = package.local_source.clone().unwrap();
            dep.dep_path = match dep.name.as_str() {
                "app" => "app@1.0.0".to_string(),
                name => link.dep_path(name),
            };
            if dep.name != "app" {
                package.version = "1.0.0".to_string();
                package.dep_path = dep.dep_path.clone();
                if dep.name == "local" {
                    package.extra_meta.clear();
                }
                graph.packages.insert(dep.dep_path.clone(), package);
            }
        }
    }
    assert_writes_back(project.path(), &graph, original);
}

/// Parse → write → parse round-trip preserves a workspace entry
/// in `packages:`. Bun emits `[ident]` (and optionally `[ident,
/// { meta }]` when the workspace declares deps); both shapes must
/// survive without churning to the registry-package 4-tuple form.
#[test]
fn test_roundtrip_workspace_entry_in_packages_section() {
    use tempfile::TempDir;
    let project = TempDir::new().unwrap();
    let project_dir = project.path();
    std::fs::write(
        project_dir.join("package.json"),
        r#"{"name":"root","version":"1.0.0"}"#,
    )
    .unwrap();
    std::fs::create_dir_all(project_dir.join("packages/app")).unwrap();
    std::fs::write(
        project_dir.join("packages/app/package.json"),
        r#"{"name":"app","version":"0.1.0"}"#,
    )
    .unwrap();

    let lock_path = project_dir.join("bun.lock");
    let content = r#"{
  "lockfileVersion": 1,
  "workspaces": {
    "": { "name": "root", "version": "1.0.0" },
    "packages/app": { "name": "app", "version": "0.1.0" }
  },
  "packages": {
    "app": ["app@workspace:packages/app"]
  }
}"#;
    std::fs::write(&lock_path, content).unwrap();

    let graph = parse(&lock_path).unwrap();
    let manifest =
        aube_manifest::PackageJson::from_path(&project_dir.join("package.json")).unwrap();
    std::fs::remove_file(&lock_path).unwrap();
    write(&lock_path, &graph, &manifest).unwrap();

    let raw = std::fs::read_to_string(&lock_path).unwrap();
    let v: serde_json::Value = serde_json::from_str(&strip_jsonc(&raw)).unwrap();
    let arr = v["packages"]["app"]
        .as_array()
        .expect("workspace entry survived as array");
    assert_eq!(arr.len(), 1);
    assert_eq!(arr[0].as_str(), Some("app@workspace:packages/app"));
}

/// `bun.lock` names a package by the ones it is nested in. One can be there again below
/// itself, as `p@1` is here. Two versions that need each other in turn would be so without
/// an end: Bun installs no such packages, and the file isn't written.
#[test]
fn test_write_refuses_versions_that_nest_without_an_end() {
    let write = |root: &[&str], packages: &[(&str, &str)]| {
        let split = |spec: &str| {
            let (name, version) = spec.split_once('@').unwrap();
            (name.to_string(), version.to_string())
        };
        let mut graph = LockfileGraph::default();
        for (spec, needs) in packages {
            let (name, version) = split(spec);
            let package = LockedPackage {
                name,
                version,
                dep_path: spec.to_string(),
                dependencies: needs.split_whitespace().map(split).collect(),
                ..Default::default()
            };
            graph.packages.insert(spec.to_string(), package);
        }
        let direct = root.iter().map(|spec| DirectDep {
            name: split(spec).0,
            dep_path: spec.to_string(),
            dep_type: DepType::Production,
            specifier: None,
        });
        graph.importers.insert(".".into(), direct.collect());
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("bun.lock");
        let manifest = aube_manifest::PackageJson::default();
        super::write(&path, &graph, &manifest).map(|()| std::fs::read_to_string(&path).unwrap())
    };

    let nested = [
        ("p@1.0.0", "q@1.0.0"),
        ("q@1.0.0", "p@2.0.0"),
        ("p@2.0.0", "r@1.0.0"),
        ("r@1.0.0", "p@1.0.0"),
        ("q@0.0.0", ""),
        ("r@0.0.0", ""),
    ];
    let written = write(&["p@1.0.0", "q@0.0.0", "r@0.0.0"], &nested).unwrap();
    assert!(written.contains(r#""p/q/p/r/p": ["p@1.0.0""#), "{written}");

    let endless = [
        ("a@1.0.0", "b@1.0.0"),
        ("b@1.0.0", "a@2.0.0"),
        ("a@2.0.0", "b@2.0.0"),
        ("b@2.0.0", "a@1.0.0"),
    ];
    let refused = write(&["a@1.0.0"], &endless).unwrap_err().to_string();
    let cycle = "b@1.0.0 > a@2.0.0 > b@2.0.0 > a@1.0.0 > b@1.0.0";
    assert!(refused.ends_with(cycle), "{refused}");
}

/// Where a project declares another version of the root's dependency, the
/// root's keeps the top-level entry, its dependencies are walked, and the
/// project's own is nested under the project.
#[test]
fn test_write_nests_a_projects_own_version() {
    use tempfile::TempDir;

    let project = TempDir::new().unwrap();
    let project_dir = project.path();
    std::fs::write(
        project_dir.join("package.json"),
        r#"{"name":"root","dependencies":{"foo":"^1.0.0"}}"#,
    )
    .unwrap();
    std::fs::create_dir_all(project_dir.join("packages/app")).unwrap();
    std::fs::write(
        project_dir.join("packages/app/package.json"),
        r#"{"name":"app","dependencies":{"foo":"^2.0.0"}}"#,
    )
    .unwrap();

    let mut packages = BTreeMap::new();
    packages.insert(
        "foo@1.0.0".to_string(),
        LockedPackage {
            name: "foo".to_string(),
            version: "1.0.0".to_string(),
            dep_path: "foo@1.0.0".to_string(),
            dependencies: [("bar".to_string(), "2.0.0".to_string())]
                .into_iter()
                .collect(),
            ..Default::default()
        },
    );
    packages.insert(
        "foo@2.0.0".to_string(),
        LockedPackage {
            name: "foo".to_string(),
            version: "2.0.0".to_string(),
            dep_path: "foo@2.0.0".to_string(),
            ..Default::default()
        },
    );
    packages.insert(
        "bar@2.0.0".to_string(),
        LockedPackage {
            name: "bar".to_string(),
            version: "2.0.0".to_string(),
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
            specifier: None,
        }],
    );
    importers.insert(
        "packages/app".to_string(),
        vec![DirectDep {
            name: "foo".to_string(),
            dep_path: "foo@2.0.0".to_string(),
            dep_type: DepType::Production,
            specifier: None,
        }],
    );
    let graph = LockfileGraph {
        importers,
        packages,
        ..Default::default()
    };

    let manifest =
        aube_manifest::PackageJson::from_path(&project_dir.join("package.json")).unwrap();
    let lock_path = project_dir.join("bun.lock");
    write(&lock_path, &graph, &manifest).unwrap();

    let raw = std::fs::read_to_string(&lock_path).unwrap();
    let v: serde_json::Value = serde_json::from_str(&strip_jsonc(&raw)).unwrap();
    assert_eq!(v["packages"]["foo"][0], "foo@1.0.0");
    assert_eq!(v["packages"]["app/foo"][0], "foo@2.0.0");
    // Only the root's `foo` depends on it.
    assert_eq!(v["packages"]["bar"][0], "bar@2.0.0");

    let reparsed = parse(&lock_path).unwrap();
    assert_eq!(reparsed.importers["."][0].dep_path, "foo@1.0.0");
    assert_eq!(reparsed.importers["packages/app"][0].dep_path, "foo@2.0.0");
}

/// What each project asks for is placed where Bun 1.5.0 hoists it, and spelled so
/// that it reads back as the same.
#[test]
fn test_write_places_what_projects_ask_for_as_bun_does() {
    type Rows<'a> = &'a [(&'a str, &'a str)];
    let place = |projects: &[(&str, &str, Rows)], packages: &[(&str, Rows)]| -> Vec<String> {
        let dir = tempfile::tempdir().unwrap();
        let mut graph = LockfileGraph::default();
        for (path, manifest, resolved) in projects {
            std::fs::create_dir_all(dir.path().join(path)).unwrap();
            std::fs::write(dir.path().join(path).join("package.json"), manifest).unwrap();
            let manifest: serde_json::Value = serde_json::from_str(manifest).unwrap();
            let deps = resolved.iter().map(|(name, to)| DirectDep {
                name: name.to_string(),
                dep_path: format!("{name}@{to}"),
                dep_type: match manifest["devDependencies"].get(name) {
                    Some(_) => DepType::Dev,
                    None => DepType::Production,
                },
                specifier: ["dependencies", "devDependencies", "peerDependencies"]
                    .iter()
                    .find_map(|section| Some(manifest[section].get(name)?.as_str()?.to_string())),
            });
            graph.importers.insert(path.to_string(), deps.collect());
        }
        for (dep_path, dependencies) in packages {
            let (name, version) = dep_path.split_once('@').unwrap();
            let source = match version.split_once(':') {
                Some(("dir", path)) => Some(LocalSource::Directory(path.into())),
                Some((_, path)) => Some(LocalSource::Tarball(path.into())),
                None => None,
            };
            let package = LockedPackage {
                name: name.to_string(),
                version: source.as_ref().map_or(version, |_| "1.0.0").to_string(),
                dep_path: dep_path.to_string(),
                local_source: source,
                dependencies: { dependencies.iter() }
                    .map(|(name, version)| (name.to_string(), version.to_string()))
                    .collect(),
                ..Default::default()
            };
            graph.packages.insert(dep_path.to_string(), package);
        }
        let lock = dir.path().join("bun.lock");
        let root = aube_manifest::PackageJson::from_path(&dir.path().join("package.json"));
        write(&lock, &graph, &root.unwrap()).unwrap();
        let written = strip_jsonc(&std::fs::read_to_string(&lock).unwrap());
        let written: serde_json::Value = serde_json::from_str(&written).unwrap();
        let entries = written["packages"].as_object().unwrap().iter();
        let entries = entries.filter(|(_, it)| !it[0].as_str().unwrap().contains("@workspace:"));
        entries
            .map(|(key, it)| format!("{key}: {}", it[0].as_str().unwrap()))
            .collect()
    };

    // The root's copy serves a peer in any range, an earlier project's one in range.
    let peers = place(
        &[
            (
                ".",
                r#"{"dependencies":{"own":"^1.0.0"}}"#,
                &[("own", "1.0.0")],
            ),
            (
                "a",
                r#"{"name":"a","dependencies":{"leaf":"^1.0.0"}}"#,
                &[("leaf", "1.0.0")],
            ),
            (
                "b",
                r#"{"name":"b","peerDependencies":{"leaf":"^2.0.0","own":"^2.0.0"}}"#,
                &[("leaf", "2.0.0"), ("own", "2.0.0")],
            ),
            (
                "c",
                r#"{"name":"c","peerDependencies":{"leaf":"^1.0.0"}}"#,
                &[("leaf", "1.1.0")],
            ),
        ],
        &[
            ("leaf@1.0.0", &[]),
            ("leaf@1.1.0", &[]),
            ("leaf@2.0.0", &[]),
            ("own@1.0.0", &[]),
            ("own@2.0.0", &[]),
        ],
    );
    assert_eq!(
        peers,
        ["leaf: leaf@1.0.0", "own: own@1.0.0", "b/leaf: leaf@2.0.0"]
    );

    // The root's dev dependencies hoist theirs first.
    let sections = place(
        &[(
            ".",
            r#"{"dependencies":{"alpha":"1.0.0"},"devDependencies":{"zeta":"1.0.0"}}"#,
            &[("alpha", "1.0.0"), ("zeta", "1.0.0")],
        )],
        &[
            ("alpha@1.0.0", &[("leaf", "2.0.0")]),
            ("zeta@1.0.0", &[("leaf", "1.0.0")]),
            ("leaf@1.0.0", &[]),
            ("leaf@2.0.0", &[]),
        ],
    );
    let expected = ["alpha: alpha@1.0.0", "leaf: leaf@1.0.0", "zeta: zeta@1.0.0"];
    assert_eq!(
        sections,
        [&expected[..], &["alpha/leaf: leaf@2.0.0"]].concat()
    );

    // Two projects of one name, which bun itself refuses, stay apart.
    let twins = place(
        &[
            (".", "{}", &[]),
            (
                "x",
                r#"{"name":"a","dependencies":{"leaf":"^1.0.0"}}"#,
                &[("leaf", "1.0.0")],
            ),
            (
                "y",
                r#"{"name":"a","dependencies":{"leaf":"^2.0.0"}}"#,
                &[("leaf", "2.0.0")],
            ),
        ],
        &[("leaf@1.0.0", &[]), ("leaf@2.0.0", &[])],
    );
    assert_eq!(twins, ["leaf: leaf@1.0.0", "./a/leaf: leaf@2.0.0"]);

    // An archive is spelled from the project its entry is read against.
    let archives = place(
        &[
            (".", "{}", &[]),
            (
                "a",
                r#"{"name":"a","dependencies":{"foo":"file:../one.tgz"}}"#,
                &[("foo", "file:one.tgz")],
            ),
            (
                "b",
                r#"{"name":"b","dependencies":{"foo":"file:../two.tgz"}}"#,
                &[("foo", "file:two.tgz")],
            ),
            (
                "deep/c",
                r#"{"name":"c","dependencies":{"foo":"file:../../two.tgz"}}"#,
                &[("foo", "file:two.tgz")],
            ),
        ],
        &[("foo@file:one.tgz", &[]), ("foo@file:two.tgz", &[])],
    );
    let expected = ["foo: foo@../one.tgz", "b/foo: foo@../two.tgz"];
    assert_eq!(
        archives,
        [&expected[..], &["c/foo: foo@../../two.tgz"]].concat()
    );

    // A folder is below each that depends on it, but not inside itself. What it depends on
    // is hoisted.
    let folders = place(
        &[
            (
                ".",
                r#"{"dependencies":{"one":"file:./one"}}"#,
                &[("one", "dir:one")],
            ),
            (
                "a",
                r#"{"name":"a","dependencies":{"one":"file:../one"}}"#,
                &[("one", "dir:one")],
            ),
        ],
        &[
            ("leaf@1.0.0", &[]),
            ("one@dir:one", &[("leaf", "1.0.0"), ("two", "dir:two")]),
            ("two@dir:two", &[("one", "dir:one")]),
        ],
    );
    let expected = [
        "leaf: leaf@1.0.0",
        "one: one@file:one",
        "a/one: one@file:one",
    ];
    let below = ["one/two: two@file:two", "a/one/two: two@file:two"];
    assert_eq!(folders, [&expected[..], &below].concat());
}

/// When a workspace directory path (e.g. `packages/app`) happens
/// to share its first segment with a literal npm package name,
/// the parser must not wrongly resolve a workspace dep to that
/// package's nested entry. Here there's an npm package literally
/// named `packages` with a nested `bar@9.9.9`, and the workspace
/// `packages/app` depends on `bar`. The workspace's `bar` must
/// resolve to the hoisted `bar@1.0.0`, not to `packages/bar`'s
/// `9.9.9`.
#[test]
fn test_parse_workspace_path_does_not_alias_npm_package() {
    let tmp = tempfile::NamedTempFile::new().unwrap();
    let sri = fake_sri('a');
    let content = r#"{
  "lockfileVersion": 1,
  "workspaces": {
    "": { "dependencies": { "packages": "^1.0.0" } },
    "packages/app": {
      "name": "app",
      "dependencies": { "bar": "^1.0.0" }
    }
  },
  "packages": {
    "bar": ["bar@1.0.0", "", {}, "SRI"],
    "packages": ["packages@1.0.0", "", { "dependencies": { "bar": "^9.0.0" } }, "SRI"],
    "packages/bar": ["bar@9.9.9", "", {}, "SRI"]
  }
}"#
    .replace("SRI", &sri);
    std::fs::write(tmp.path(), &content).unwrap();
    let graph = parse(tmp.path()).unwrap();

    let app = graph
        .importers
        .get("packages/app")
        .expect("packages/app importer");
    let bar = app.iter().find(|d| d.name == "bar").expect("bar dep");
    assert_eq!(
        bar.dep_path, "bar@1.0.0",
        "workspace `bar` must resolve to hoisted 1.0.0, not packages/bar@9.9.9"
    );
}

/// Bun scopes non-hoisted direct deps under the workspace package
/// name, not the workspace directory path. A workspace at
/// `packages/z-app` named `z-app` can therefore depend on
/// `z-app/tslib` while another workspace gets the hoisted `tslib`.
#[test]
fn test_parse_workspace_dep_prefers_workspace_name_scope() {
    let tmp = tempfile::NamedTempFile::new().unwrap();
    let sri = fake_sri('a');
    let content = r#"{
  "lockfileVersion": 1,
  "workspaces": {
    "": { "name": "root" },
    "packages/a-other": {
      "name": "a-other",
      "dependencies": { "tslib": "2.8.1" }
    },
    "packages/z-app": {
      "name": "z-app",
      "dependencies": { "tslib": "2.4.0" }
    }
  },
  "packages": {
    "a-other": ["a-other@workspace:packages/a-other"],
    "tslib": ["tslib@2.8.1", "", {}, "SRI"],
    "z-app": ["z-app@workspace:packages/z-app"],
    "z-app/tslib": ["tslib@2.4.0", "", {}, "SRI"]
  }
}"#
    .replace("SRI", &sri);
    std::fs::write(tmp.path(), &content).unwrap();
    let graph = parse(tmp.path()).unwrap();

    let other = graph
        .importers
        .get("packages/a-other")
        .expect("packages/a-other importer");
    let hoisted_tslib = other.iter().find(|d| d.name == "tslib").expect("tslib dep");
    assert_eq!(
        hoisted_tslib.dep_path, "tslib@2.8.1",
        "sibling workspace must still resolve to the hoisted tslib"
    );

    let app = graph
        .importers
        .get("packages/z-app")
        .expect("packages/z-app importer");
    let tslib = app.iter().find(|d| d.name == "tslib").expect("tslib dep");
    assert_eq!(
        tslib.dep_path, "tslib@2.4.0",
        "workspace dep must resolve to z-app/tslib, not hoisted tslib"
    );
}

#[test]
fn test_parse_rebases_workspace_scoped_local_tarball() {
    let tmp = tempfile::NamedTempFile::new().unwrap();
    let sri = fake_sri('a');
    let content = r#"{
  "lockfileVersion": 1,
  "workspaces": {
    "": { "name": "root" },
    "packages/app": {
      "name": "app",
      "dependencies": { "local-tar": "file:../../vendor/local-tar-1.0.0.tgz" }
    }
  },
  "packages": {
    "app": ["app@workspace:packages/app"],
    "app/local-tar": ["local-tar@../../vendor/local-tar-1.0.0.tgz", {}, "SRI"]
  }
}"#
    .replace("SRI", &sri);
    std::fs::write(tmp.path(), &content).unwrap();
    let graph = parse(tmp.path()).unwrap();

    let local_tar = graph
        .packages
        .values()
        .find(|p| p.name == "local-tar")
        .expect("local-tar package");
    assert_eq!(local_tar.version, "vendor/local-tar-1.0.0.tgz");
    assert_eq!(
        local_tar.local_source,
        Some(LocalSource::Tarball(PathBuf::from(
            "vendor/local-tar-1.0.0.tgz"
        )))
    );
}

/// bun writes a `file:` directory from the workspace root and a tarball as
/// the declaring manifest spells it, under the member's scope or hoisted.
#[test]
fn test_parse_reads_each_local_path_from_the_base_bun_wrote_it_against() {
    let tmp = tempfile::NamedTempFile::new().unwrap();
    let content = r#"{
  "lockfileVersion": 1,
  "workspaces": {
    "": {
      "name": "root",
      "dependencies": { "root-tar": "file:../out/root-tar-1.0.0.tgz" }
    },
    "apps/a": {
      "name": "a",
      "dependencies": {
        "out-dir": "file:../../../outside/out-dir",
        "sibling": "file:../sibling",
        "hoisted-tar": "file:../../vendor/hoisted-tar-1.0.0.tgz",
        "own-tar": "file:./own-tar-1.0.0.tgz"
      },
      "peerDependencies": { "peer-tar": "file:./peer-tar-1.0.0.tgz" }
    }
  },
  "packages": {
    "a": ["a@workspace:apps/a"],
    "a/out-dir": ["out-dir@file:../outside/out-dir", {}],
    "a/sibling": ["sibling@file:apps/sibling", {}],
    "a/own-tar": ["own-tar@./own-tar-1.0.0.tgz", {}],
    "hoisted-tar": ["hoisted-tar@../../vendor/hoisted-tar-1.0.0.tgz", {}],
    "peer-tar": ["peer-tar@./peer-tar-1.0.0.tgz", {}],
    "root-tar": ["root-tar@../out/root-tar-1.0.0.tgz", {}]
  }
}"#;
    std::fs::write(tmp.path(), content).unwrap();
    let graph = parse(tmp.path()).unwrap();
    let source = |name: &str| {
        graph
            .packages
            .values()
            .find(|p| p.name == name)
            .unwrap_or_else(|| panic!("{name} missing"))
            .local_source
            .clone()
    };
    let dir = |p: &str| Some(LocalSource::Directory(PathBuf::from(p)));
    let tar = |p: &str| Some(LocalSource::Tarball(PathBuf::from(p)));
    assert_eq!(source("out-dir"), dir("../outside/out-dir"));
    assert_eq!(source("sibling"), dir("apps/sibling"));
    assert_eq!(source("own-tar"), tar("apps/a/own-tar-1.0.0.tgz"));
    assert_eq!(source("hoisted-tar"), tar("vendor/hoisted-tar-1.0.0.tgz"));
    assert_eq!(source("peer-tar"), tar("apps/a/peer-tar-1.0.0.tgz"));
    assert_eq!(source("root-tar"), tar("../out/root-tar-1.0.0.tgz"));
}

/// bun 1.3 locks a folder or an archive whose manifest has no name without one.
#[test]
fn test_parse_names_a_nameless_package_after_the_dependency() {
    let tmp = tempfile::NamedTempFile::new().unwrap();
    let content = r#"{
  "lockfileVersion": 1,
  "workspaces": {
    "": {
      "name": "root",
      "dependencies": {
        "@acme/folder": "file:./vendor/folder",
        "archive": "file:./vendor/archive@1.0.0.tgz",
        "remote": "https://example.com/remote.tgz"
      }
    },
    "apps/a": {
      "name": "a",
      "dependencies": { "archive": "file:../../vendor/other.tgz" }
    }
  },
  "packages": {
    "@acme/folder": ["@file:vendor/folder", {}],
    "a": ["a@workspace:apps/a"],
    "a/archive": ["@../../vendor/other.tgz", {}],
    "archive": ["@./vendor/archive@1.0.0.tgz", {}],
    "remote": ["@https://example.com/remote.tgz", {}]
  }
}"#;
    std::fs::write(tmp.path(), content).unwrap();
    let graph = parse(tmp.path()).unwrap();
    let source = |importer: &str, name: &str| {
        let mut rows = graph.importers[importer].iter();
        let row = rows.find(|row| row.name == name).unwrap();
        let package = &graph.packages[&row.dep_path];
        assert_eq!(package.name, name);
        package.local_source.as_ref().unwrap().specifier()
    };
    assert_eq!(source(".", "@acme/folder"), "file:vendor/folder");
    assert_eq!(source(".", "archive"), "file:./vendor/archive@1.0.0.tgz");
    assert_eq!(source(".", "remote"), "https://example.com/remote.tgz");
    assert_eq!(source("apps/a", "archive"), "file:vendor/other.tgz");
}

/// bun spells an archive as the project that declares it, so two can be spelled alike.
/// Each stays its own package, and rewriting the lockfile changes no spelling.
#[test]
fn test_roundtrip_keeps_each_projects_archives() {
    let dir = tempfile::tempdir().unwrap();
    let manifests = [
        (
            ".",
            r#"{ "name": "root", "dependencies": { "own": "file:./own.tgz" },
                "peerDependencies": { "pin": "file:pin.tgz" } }"#,
        ),
        (
            "apps/a",
            r#"{ "name": "a", "dependencies": { "foo": "file:./foo.tgz", "bar": "../../bar.tgz",
                "pin": "file:pin.tgz", "same": "file:./same.tgz", "far": "file:/out/far.tgz" } }"#,
        ),
        (
            "apps/b",
            r#"{ "name": "b", "dependencies": { "foo": "file:./foo.tgz" } }"#,
        ),
    ];
    for (project, manifest) in manifests {
        std::fs::create_dir_all(dir.path().join(project)).unwrap();
        std::fs::write(dir.path().join(project).join("package.json"), manifest).unwrap();
    }
    let packages = serde_json::json!({
        "a": ["a@workspace:apps/a"],
        "b": ["b@workspace:apps/b"],
        "bar": ["bar@../../bar.tgz", {}],
        "far": ["far@/out/far.tgz", {}],
        "foo": ["foo@./foo.tgz", {}],
        "own": ["own@./own.tgz", {}],
        "pin": ["pin@./pin.tgz", {}],
        "same": ["same@./same.tgz", {}],
        "b/foo": ["foo@./foo.tgz", {}],
    });
    let workspaces = manifests.map(|(project, manifest)| {
        let path = project.trim_start_matches('.').to_string();
        (path, serde_json::from_str(manifest).unwrap())
    });
    let lockfile = serde_json::json!({
        "lockfileVersion": 1,
        "workspaces": serde_json::Map::from_iter(workspaces),
        "overrides": { "pin": "file:./pin.tgz", "same": "file:./same.tgz" },
        "packages": packages,
    });
    let path = dir.path().join("bun.lock");
    std::fs::write(&path, lockfile.to_string()).unwrap();

    let graph = parse(&path).unwrap();
    for (project, dep, archive) in [
        (".", "own", "./own.tgz"),
        ("apps/a", "bar", "bar.tgz"),
        ("apps/a", "foo", "apps/a/foo.tgz"),
        ("apps/a", "pin", "./pin.tgz"),
        ("apps/a", "same", "apps/a/same.tgz"),
        ("apps/b", "foo", "apps/b/foo.tgz"),
    ] {
        let mut deps = graph.importers[project].iter();
        let dep = deps.find(|d| d.name == dep).unwrap();
        assert_eq!(
            graph.packages[&dep.dep_path].local_source,
            Some(LocalSource::Tarball(PathBuf::from(archive)))
        );
    }
    let far = graph.packages.values().find(|p| p.name == "far").unwrap();
    let far = far.local_source.as_ref().and_then(LocalSource::path);
    assert!(far.unwrap().starts_with(".."), "{far:?}");

    let manifest = aube_manifest::PackageJson::from_path(&dir.path().join("package.json")).unwrap();
    write(&path, &graph, &manifest).unwrap();
    let written = strip_jsonc(&std::fs::read_to_string(&path).unwrap());
    let written: serde_json::Value = serde_json::from_str(&written).unwrap();
    assert_eq!(written["packages"], packages);
}

/// Two manifests spelling one path can mean different archives. bun installs
/// a concrete dependency's over a peer's and, within each, the root's, else
/// the one from the member whose name sorts first.
#[test]
fn test_parse_picks_buns_archive_when_manifests_spell_one_path() {
    let read = |root_fields: &str| {
        let tmp = tempfile::NamedTempFile::new().unwrap();
        let content = format!(
            r#"{{
  "lockfileVersion": 1,
  "workspaces": {{
    "": {{ "name": "root"{root_fields} }},
    "apps/a": {{ "name": "z", "dependencies": {{ "foo": "file:./foo.tgz" }} }},
    "apps/b": {{ "name": "a", "dependencies": {{ "foo": "file:./foo.tgz" }} }}
  }},
  "packages": {{ "foo": ["foo@./foo.tgz", {{}}] }}
}}"#
        );
        std::fs::write(tmp.path(), content).unwrap();
        let graph = parse(tmp.path()).unwrap();
        let foo = graph.packages.values().find(|p| p.name == "foo").unwrap();
        foo.local_source.clone().unwrap()
    };
    assert_eq!(
        read(""),
        LocalSource::Tarball(PathBuf::from("apps/b/foo.tgz"))
    );
    assert_eq!(
        read(r#", "dependencies": { "foo": "file:./foo.tgz" }"#),
        LocalSource::Tarball(PathBuf::from("./foo.tgz"))
    );
    assert_eq!(
        read(r#", "peerDependencies": { "foo": "file:./foo.tgz" }"#),
        LocalSource::Tarball(PathBuf::from("apps/b/foo.tgz"))
    );
}

/// An archive can stay for a member's optional peer when no manifest names it any more.
/// Bun 1.3 reads the path from the member then, and Bun 1.5 from the root.
#[test]
fn test_parse_finds_the_archive_of_a_members_optional_peer() {
    for (path, in_root, expected) in [
        ("./foo.tgz", false, "apps/a/foo.tgz"),
        ("../../foo.tgz", true, "foo.tgz"),
        ("./foo.tgz", true, "./foo.tgz"),
    ] {
        let project = tempfile::TempDir::new().unwrap();
        let root = project.path();
        for member in ["apps/0", "apps/a"] {
            std::fs::create_dir_all(root.join(member)).unwrap();
            std::fs::write(root.join(member).join("foo.tgz"), "").unwrap();
        }
        if in_root {
            std::fs::write(root.join("foo.tgz"), "").unwrap();
        }
        let content = format!(
            r#"{{
  "lockfileVersion": 1,
  "workspaces": {{
    "": {{ "name": "root" }},
    "apps/0": {{ "name": "0" }},
    "apps/a": {{ "name": "a", "peerDependencies": {{ "foo": "*" }}, "optionalPeers": ["foo"] }}
  }},
  "packages": {{ "foo": ["foo@{path}", {{}}] }}
}}"#
        );
        std::fs::write(root.join("bun.lock"), content).unwrap();
        let graph = parse(&root.join("bun.lock")).unwrap();
        let foo = graph.packages.values().find(|p| p.name == "foo").unwrap();
        let expected = LocalSource::Tarball(PathBuf::from(expected));
        assert_eq!(foo.local_source, Some(expected), "{path}, {in_root}");
        assert_eq!(graph.importers["apps/a"][0].dep_path, foo.dep_path);
    }
}

/// A freshly resolved local package needs bun's local form, or bun looks for
/// it on the registry.
#[test]
fn test_write_renders_a_fresh_local_package_in_buns_form() {
    let project = tempfile::TempDir::new().unwrap();
    let root = project.path();
    std::fs::create_dir_all(root.join("apps/a")).unwrap();
    std::fs::write(
        root.join("package.json"),
        r#"{"name":"root","workspaces":["apps/a"]}"#,
    )
    .unwrap();
    std::fs::write(
        root.join("apps/a/package.json"),
        r#"{"name":"a","version":"1.0.0","dependencies":{
            "out-dir":"file:../../../outside/out-dir",
            "tar":"file:../../vendor/tar-1.0.0.tgz"},
            "peerDependencies":{"peer-tar":"file:./peer-tar-1.0.0.tgz"}}"#,
    )
    .unwrap();
    let local = |name: &str, source: LocalSource| LockedPackage {
        name: name.to_string(),
        version: "1.0.0".to_string(),
        dep_path: source.dep_path(name),
        local_source: Some(source),
        ..Default::default()
    };
    let packages = [
        local(
            "out-dir",
            LocalSource::Directory(PathBuf::from("../outside/out-dir")),
        ),
        local(
            "tar",
            LocalSource::Tarball(PathBuf::from("vendor/tar-1.0.0.tgz")),
        ),
        local(
            "peer-tar",
            LocalSource::Tarball(PathBuf::from("apps/a/peer-tar-1.0.0.tgz")),
        ),
    ];
    let direct = packages
        .iter()
        .map(|p| DirectDep {
            name: p.name.clone(),
            dep_path: p.dep_path.clone(),
            dep_type: DepType::Production,
            specifier: None,
        })
        .collect();
    let graph = LockfileGraph {
        importers: BTreeMap::from([(".".to_string(), vec![]), ("apps/a".to_string(), direct)]),
        packages: packages
            .into_iter()
            .map(|p| (p.dep_path.clone(), p))
            .collect(),
        ..Default::default()
    };
    let lock_path = root.join("bun.lock");
    let manifest = aube_manifest::PackageJson::from_path(&root.join("package.json")).unwrap();
    write(&lock_path, &graph, &manifest).unwrap();

    let written = std::fs::read_to_string(&lock_path).unwrap();
    for entry in [
        r#""a/out-dir": ["out-dir@file:../outside/out-dir", {}]"#,
        r#""tar": ["tar@../../vendor/tar-1.0.0.tgz", {}]"#,
        r#""peer-tar": ["peer-tar@./peer-tar-1.0.0.tgz", {}]"#,
    ] {
        assert!(written.contains(entry), "missing {entry} in:\n{written}");
    }
    let reread = parse(&lock_path).unwrap();
    let tar = reread.packages.values().find(|p| p.name == "tar").unwrap();
    assert_eq!(
        tar.local_source,
        Some(LocalSource::Tarball(PathBuf::from("vendor/tar-1.0.0.tgz")))
    );
}

/// A tarball URL is written as bun writes it, after a read of bun's own entry
/// and after a fresh resolve, which has the real version and not the name the
/// package gives itself.
#[test]
fn test_write_renders_a_tarball_url_in_buns_form() {
    let sri = fake_sri('u');
    let entry =
        |name: &str| format!(r#""packed": ["{name}@https://example.com/real.tgz", {{}}, "{sri}"]"#);
    let content = format!(
        r#"{{
  "lockfileVersion": 1,
  "workspaces": {{
    "": {{
      "name": "root",
      "dependencies": {{ "packed": "https://example.com/real.tgz" }},
    }},
  }},
  "packages": {{
    {},
  }}
}}"#,
        entry("real")
    );
    let tmp = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(tmp.path(), content).unwrap();
    let manifest = aube_manifest::PackageJson {
        name: Some("root".to_string()),
        dependencies: BTreeMap::from([(
            "packed".to_string(),
            "https://example.com/real.tgz".to_string(),
        )]),
        ..Default::default()
    };
    let mut graph = parse(tmp.path()).unwrap();
    let source = graph.packages.values().next().unwrap().local_source.clone();
    let rewrite = |graph: &LockfileGraph| {
        write(tmp.path(), graph, &manifest).unwrap();
        std::fs::read_to_string(tmp.path()).unwrap()
    };

    let written = rewrite(&graph);
    assert!(written.contains(&entry("real")), "{written}");

    let pkg = graph.packages.values_mut().next().unwrap();
    pkg.version = "1.2.3".to_string();
    pkg.alias_of = None;
    let written = rewrite(&graph);
    assert!(written.contains(&entry("packed")), "{written}");
    let reread = parse(tmp.path()).unwrap();
    assert_eq!(
        reread.packages.values().next().unwrap().local_source,
        source
    );
}

/// pnpm records the version each catalog entry stands for, and its frozen install
/// refuses a project that is locked to another.
#[test]
fn a_catalog_entry_has_the_version_its_projects_are_locked_to() {
    let tmp = tempfile::NamedTempFile::new().unwrap();
    let content = r#"{
  "lockfileVersion": 1,
  "workspaces": {
    "": { "name": "root" },
    "packages/a": { "name": "a", "dependencies": { "ms": "catalog:", "semver": "catalog:old" } },
  },
  "catalog": { "ms": "^2.0.0", "unused": "^1.0.0" },
  "catalogs": { "old": { "semver": "^6.0.0" } },
  "packages": {
    "ms": ["ms@2.1.3", "", {}, "sha512-a"],
    "semver": ["semver@6.3.1", "", {}, "sha512-b"],
  }
}"#;
    std::fs::write(tmp.path(), content).unwrap();
    let catalogs = parse(tmp.path()).unwrap().catalogs;
    assert_eq!(catalogs["default"]["ms"].version, "2.1.3");
    assert_eq!(catalogs["old"]["semver"].version, "6.3.1");
    assert_eq!(catalogs["default"]["unused"].version, "^1.0.0");
}

/// Top-level `overrides` / `patchedDependencies` / `trustedDependencies`
/// and the unnamed `catalog` / named `catalogs` blocks must round-trip
/// verbatim — bun preserves all five on re-emit, so aube dropping any
/// of them is a real-repo churn source on every install. Keep this
/// test format-agnostic (no SRI hashes, no packages) so it only
/// exercises the metadata-preservation path.
#[test]
fn test_roundtrip_top_level_metadata() {
    let tmp = tempfile::NamedTempFile::new().unwrap();
    let content = r#"{
  "lockfileVersion": 1,
  "workspaces": {
    "": { "name": "root" }
  },
  "overrides": {
    "lodash": { ".": "^4.17.21", "debug": "^4.0.0" }
  },
  "patchedDependencies": {
    "lodash@4.17.21": "patches/lodash@4.17.21.patch"
  },
  "trustedDependencies": ["sharp", "esbuild"],
  "catalog": {
    "react": "^18.2.0"
  },
  "catalogs": {
    "evens": { "date-fns": "^2.30.0" }
  },
  "packages": {}
}"#;
    std::fs::write(tmp.path(), content).unwrap();
    let graph = parse(tmp.path()).unwrap();

    assert_eq!(
        graph.overrides.get("lodash").map(String::as_str),
        Some("^4.17.21")
    );
    assert_eq!(
        graph.overrides.get("lodash>debug").map(String::as_str),
        Some("^4.0.0")
    );
    assert_eq!(
        graph
            .patched_dependencies
            .get("lodash@4.17.21")
            .map(String::as_str),
        Some("patches/lodash@4.17.21.patch")
    );
    assert_eq!(
        graph.trusted_dependencies,
        Some(vec!["sharp".to_string(), "esbuild".to_string()]),
        "trustedDependencies must preserve bun's original order on parse"
    );
    assert_eq!(graph.catalogs["default"]["react"].specifier, "^18.2.0");
    assert_eq!(graph.catalogs["evens"]["date-fns"].specifier, "^2.30.0");

    let manifest = aube_manifest::PackageJson {
        name: Some("root".to_string()),
        ..Default::default()
    };
    let out = tempfile::NamedTempFile::new().unwrap();
    write(out.path(), &graph, &manifest).unwrap();
    let written = std::fs::read_to_string(out.path()).unwrap();

    // Every round-tripped block must appear in the re-emitted
    // lockfile — the exact rendering is implementation-defined
    // but a substring check is enough to catch regression.
    assert!(
        written.contains("\"overrides\""),
        "overrides dropped:\n{written}"
    );
    assert!(
        written.contains("\"patchedDependencies\""),
        "patchedDependencies dropped:\n{written}"
    );
    assert!(
        written.contains("\"trustedDependencies\""),
        "trustedDependencies dropped:\n{written}"
    );
    // trustedDependencies must round-trip in insertion order
    // (bun writes [sharp, esbuild] — alphabetized emit would
    // produce a gratuitous diff against bun's own output).
    let sharp_at = written
        .find("\"sharp\"")
        .expect("sharp in trustedDependencies");
    let esbuild_at = written
        .find("\"esbuild\"")
        .expect("esbuild in trustedDependencies");
    assert!(
        sharp_at < esbuild_at,
        "trustedDependencies reordered on write — expected sharp before esbuild:\n{written}"
    );
    assert!(
        written.contains("\"catalog\""),
        "catalog dropped:\n{written}"
    );
    assert!(
        written.contains("\"catalogs\""),
        "catalogs dropped:\n{written}"
    );

    let reparsed = parse(out.path()).unwrap();
    assert_eq!(reparsed.overrides, graph.overrides);
    assert_eq!(reparsed.patched_dependencies, graph.patched_dependencies);
    assert_eq!(reparsed.trusted_dependencies, graph.trusted_dependencies);
    assert_eq!(reparsed.catalogs["default"]["react"].specifier, "^18.2.0");
}

/// Bun goes by the registry for a new entry alone, and an older one can lack what the
/// registry says today. Its patches stay in their order as well.
#[test]
fn an_entry_stays_as_the_lockfile_has_it() {
    let sri = fake_sri('a');
    let content = format!(
        r#"{{
  "lockfileVersion": 1,
  "configVersion": 1,
  "workspaces": {{
    "": {{
      "name": "root",
      "dependencies": {{
        "a": "1.0.0",
        "b": "1.0.0",
      }},
    }},
  }},
  "patchedDependencies": {{
    "z@1.0.0": "patches/z.patch",
    "a@1.0.0": "patches/a.patch",
  }},
  "packages": {{
    "a": ["a@1.0.0", "", {{ "optionalDependencies": {{ "gone": "1.0.0" }}, "peerDependencies": {{ "p": "*" }} }}, "{sri}"],

    "b": ["b@1.0.0", "", {{ "dependencies": {{ "a": "1.0.0" }} }}, "{sri}"],

    "b/a": ["a@1.0.0", "", {{ "peerDependencies": {{ "p": "*" }} }}, "{sri}"],
  }}
}}
"#
    );
    let file = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(file.path(), &content).unwrap();
    let mut graph = parse(file.path()).unwrap();
    let manifest = serde_json::json!({
        "name": "root",
        "dependencies": { "a": "1.0.0", "b": "1.0.0" },
        "patchedDependencies": { "a@1.0.0": "patches/a.patch", "z@1.0.0": "patches/z.patch" },
    });

    let a = graph.packages.get_mut("a@1.0.0").unwrap();
    a.has_install_script = true;
    a.deprecated = Some("no longer kept up".to_string());
    a.extra_meta
        .insert("deprecated".into(), "no longer kept up".into());
    assert_eq!(written(&graph, manifest.clone()), content);

    // Once the entry is another one, it is what the graph has, but for the deprecation.
    let address = "https://npm.example.com/a-1.0.0.tgz";
    type Edit<'a> = &'a dyn Fn(&mut LockedPackage);
    let edits: [(&str, Edit); 5] = [
        ("integrity", &|a| a.integrity = Some(fake_sri('b'))),
        ("address", &|a| a.tarball_url = Some(address.to_string())),
        ("optional dependency", &|a| {
            let (name, range) = ("b".to_string(), "1.0.0".to_string());
            for section in [&mut a.dependencies, &mut a.declared_dependencies] {
                section.insert(name.clone(), range.clone());
            }
            a.optional_dependencies.insert(name, range);
        }),
        ("peer", &|a| {
            a.peer_dependencies.insert("q".to_string(), "*".to_string());
        }),
        ("optional peer", &|a| {
            let meta = crate::PeerDepMeta { optional: true };
            a.peer_dependencies_meta.insert("p".to_string(), meta);
        }),
    ];
    for (what, edit) in edits {
        let mut graph = graph.clone();
        edit(graph.packages.get_mut("a@1.0.0").unwrap());
        let changed = written(&graph, manifest.clone());
        assert!(
            changed.contains(r#""hasInstallScript": true"#),
            "{what}: {changed}"
        );
        assert!(!changed.contains("no longer kept up"), "{what}: {changed}");
    }
}

/// Writes `graph` for the root manifest `manifest` and returns the lockfile.
fn written(graph: &LockfileGraph, manifest: serde_json::Value) -> String {
    let file = tempfile::NamedTempFile::new().unwrap();
    write(
        file.path(),
        graph,
        &serde_json::from_value(manifest).unwrap(),
    )
    .unwrap();
    std::fs::read_to_string(file.path()).unwrap()
}

/// Blocks that Bun 1.5.0 wrote, with the rules it applies.
#[test]
fn overrides_with_a_range_or_a_parent_are_grouped_as_bun_does() {
    let blocks = [
        (
            r#"  "overrides": {
    "a-first": "1.0.0",
    "is-even": {
      "is-odd": "0.1.1",
    },
    "is-number@^6.0.0": {
      ".": "7.0.0",
    },
    "is-odd": "3.0.0",
  },
"#,
            vec![
                ("a-first", "1.0.0"),
                ("is-even>is-odd", "0.1.1"),
                ("is-number@^6.0.0", "7.0.0"),
                ("is-odd", "3.0.0"),
            ],
        ),
        (
            r#"  "overrides": {
    "is-odd": {
      ".": "3.0.0",
      "is-number": "7.0.0",
    },
  },
"#,
            vec![("is-odd", "3.0.0"), ("is-odd>is-number", "7.0.0")],
        ),
        (
            r#"  "overrides": {
    "is-odd": "3.0.0",
    "is-odd@^3": {
      "is-number": "7.0.0",
    },
  },
"#,
            vec![("is-odd@^3>is-number", "7.0.0"), ("is-odd", "3.0.0")],
        ),
    ];
    for (block, rules) in blocks {
        let file = tempfile::NamedTempFile::new().unwrap();
        let lockfile = format!(
            "{{\n  \"lockfileVersion\": 3,\n  \"workspaces\": {{ \"\": {{ \"name\": \"fx\" }} }},\n{block}  \"packages\": {{}}\n}}\n"
        );
        std::fs::write(file.path(), lockfile).unwrap();
        let graph = parse(file.path()).unwrap();
        let rules = rules
            .into_iter()
            .map(|(key, spec)| (key.to_string(), spec.to_string()));
        assert_eq!(
            graph.overrides,
            rules.collect::<aube_util::overrides::OverrideMap>()
        );
        let written = written(&graph, serde_json::json!({ "name": "fx" }));
        assert!(written.contains(block), "{written}");
    }
}

/// As Bun 1.5.0 does: 3 is for groups alone, and 2 and 3 fail on an archive without a
/// hash from anywhere but npm's registry.
#[test]
fn the_lockfile_version_follows_the_overrides() {
    let version = |recorded, rule: &str, registry: &str, integrity: Option<&str>| {
        let pkg = LockedPackage {
            name: "dep".into(),
            version: "1.0.0".into(),
            dep_path: "dep@1.0.0".into(),
            tarball_url: Some(format!("{registry}/dep/-/dep-1.0.0.tgz")),
            integrity: integrity.map(str::to_string),
            ..Default::default()
        };
        let dep = DirectDep {
            name: "dep".into(),
            dep_path: pkg.dep_path.clone(),
            dep_type: DepType::Production,
            specifier: Some("1.0.0".into()),
        };
        let graph = LockfileGraph {
            bun_lockfile_version: recorded,
            overrides: [(rule.to_string(), "7.0.0".to_string())].into(),
            importers: BTreeMap::from([(".".to_string(), vec![dep])]),
            packages: BTreeMap::from([(pkg.dep_path.clone(), pkg)]),
            ..Default::default()
        };
        let manifest = serde_json::json!({ "name": "fx", "dependencies": { "dep": "1.0.0" } });
        let written = written(&graph, manifest);
        // Bun leaves npm's registry out.
        let named = !registry.contains("npmjs");
        assert_eq!(written.contains(registry), named, "{written}");
        let line = written.lines().nth(1).unwrap();
        line.trim_start_matches("  \"lockfileVersion\": ")
            .to_string()
    };
    let (npm, own) = ("https://registry.npmjs.org", "https://npm.example.com");
    let sri = fake_sri('d');
    for (recorded, rule, registry, integrity, expected) in [
        (None, "a", npm, Some(sri.as_str()), "1,"),
        (Some(2), "a", own, None, "2,"),
        (Some(3), "a", own, Some(&sri), "2,"),
        (Some(3), "a", own, None, "1,"),
        (None, "a@^6", own, Some(&sri), "3,"),
        (Some(2), "b>a", npm, None, "3,"),
        (Some(3), "b>a", own, None, "1,"),
    ] {
        let written = version(recorded, rule, registry, integrity);
        assert_eq!(
            written, expected,
            "{recorded:?} with {rule}, from {registry}: {integrity:?}"
        );
    }
}

/// An override can replace the one dependency that names a catalog entry, and
/// can take its version from another. Bun records both as declared.
#[test]
fn catalogs_are_recorded_as_the_manifest_declares_them() {
    let is_odd = crate::CatalogEntry {
        specifier: "3.0.1".to_string(),
        version: "3.0.1".to_string(),
    };
    let used = BTreeMap::from([("is-odd".to_string(), is_odd)]);
    let graph = LockfileGraph {
        overrides: [
            ("is-number".to_string(), "7.0.0".to_string()),
            ("is-odd>is-buffer".to_string(), "2.0.5".to_string()),
            ("is-odd>is-even".to_string(), "1.0.0".to_string()),
        ]
        .into(),
        catalogs: BTreeMap::from([("default".to_string(), used)]),
        ..Default::default()
    };
    let written = written(
        &graph,
        serde_json::json!({
            "name": "fx",
            "dependencies": { "is-even": "catalog:two" },
            "workspaces": {
                "packages": [],
                "catalog": { "is-number": "5.0.0" },
                "catalogs": {
                    "default": { "is-odd": "3.0.1" },
                    "none": {},
                    "two": { "is-buffer": "2.0.5", "is-even": "1.0.0" },
                },
            },
            "overrides": {
                "is-number": "7.0.0",
                "is-odd>is-buffer": "catalog:two",
                "is-odd>is-even": "$is-even",
            },
        }),
    );
    let recorded = r#"  "overrides": {
    "is-number": "7.0.0",
    "is-odd": {
      "is-buffer": "catalog:two",
      "is-even": "catalog:two",
    },
  },
  "catalog": {
    "is-number": "5.0.0",
  },
  "catalogs": {
    "default": {
      "is-odd": "3.0.1",
    },
    "none": {
    },
    "two": {
      "is-buffer": "2.0.5",
      "is-even": "1.0.0",
    },
  },
"#;
    assert!(written.contains(recorded), "{written}");
}

proptest::proptest! {
    #![proptest_config(proptest::prelude::ProptestConfig::with_cases(64))]

    #[test]
    fn prop_overrides_read_back_as_written(
        rules in proptest::collection::btree_map(
            r"((@s/)?[a-c](@(\^1|>=2 <3))?>)?(@s/)?[a-c](@(\^1|>=2 <3|npm:d@\^1|catalog:))?",
            r"[1-9]\.0\.0",
            0..8,
        ),
    ) {
        let graph = LockfileGraph {
            overrides: rules.into_iter().collect(),
            ..Default::default()
        };
        let file = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(file.path(), written(&graph, serde_json::json!({}))).unwrap();
        proptest::prop_assert_eq!(parse(file.path()).unwrap().overrides, graph.overrides);
    }

    /// `s` and `t` each ship some of the packages and depend on others. The project has all
    /// of them too, in the same version or in another.
    #[test]
    fn prop_what_a_package_ships_stays_with_it(
        needs in proptest::array::uniform4(proptest::sample::subsequence(&SHIPPED[..], 0..=4)),
        of_both in proptest::array::uniform2((
            proptest::sample::subsequence(&SHIPPED[..], 0..=4),
            proptest::sample::subsequence(&SHIPPED[..], 0..=2),
        )),
        is_same in proptest::bool::ANY,
    ) {
        let needs: BTreeMap<_, _> = SHIPPED.into_iter().zip(needs).collect();
        // All that `from` leads to, but for `without` and what only that leads to.
        let reached = |from: &[&'static str], without: &[&'static str]| {
            let mut found = BTreeSet::new();
            let mut queue = from.to_vec();
            while let Some(name) = queue.pop() {
                if !without.contains(&name) && found.insert(name) {
                    queue.extend(&needs[name]);
                }
            }
            found
        };
        let entry = |key: &str, version: &str, needs: &[&str], is_marked: bool| {
            let name = super::source::bun_key_to_alias_name(key);
            let needs: BTreeMap<_, _> = needs.iter().map(|name| (name, "^1.0.0")).collect();
            let mut meta = serde_json::Map::new();
            if !needs.is_empty() {
                meta.insert("dependencies".into(), json!(needs));
            }
            if is_marked {
                meta.insert("bundled".into(), true.into());
            }
            let mut meta = Value::Object(meta).to_string();
            if meta != "{}" {
                for (compact, spaced) in [("{", "{ "), ("}", " }"), (":", ": "), (",", ", ")] {
                    meta = meta.replace(compact, spaced);
                }
            }
            let sri = fake_sri('a');
            let depth = key.replace("@x/", "").matches('/').count();
            let row = format!(r#"    "{key}": ["{name}@{version}", "", {meta}, "{sri}"],"#);
            ((depth, key.to_string()), row)
        };

        let mut entries = BTreeMap::new();
        let mut shipped = BTreeMap::new();
        let of_project = if is_same { "1.0.0" } else { "2.0.0" };
        entries.extend(needs.iter().map(|(name, needs)| {
            let needs = if is_same { needs.as_slice() } else { &[] };
            entry(name, of_project, needs, false)
        }));
        for (owner, (ships, depends)) in ["s", "t"].into_iter().zip(&of_both) {
            let lists = [ships.as_slice(), depends].concat();
            entries.extend([entry(owner, "1.0.0", &lists, false)]);
            // What a shipped package needs is beneath the one that ships it, whatever is above.
            for name in reached(if is_same { ships } else { &lists }, &[]) {
                let key = format!("{owner}/{name}");
                entries.extend([entry(&key, "1.0.0", &needs[name], ships.contains(&name))]);
            }
            let own = depends.iter().copied().filter(|it| !ships.contains(it));
            let own: Vec<_> = own.collect();
            shipped.insert(format!("{owner}@1.0.0"), (reached(ships, &own), own));
        }
        let mut dependencies: BTreeMap<_, _> = SHIPPED.map(|name| (name, of_project)).into();
        dependencies.extend([("s", "1.0.0"), ("t", "1.0.0")]);
        let declared = dependencies.iter();
        let declared = declared.map(|(name, range)| format!(r#"        "{name}": "{range}","#));
        let lock = format!(
            r#"{{
  "lockfileVersion": 1,
  "configVersion": 1,
  "workspaces": {{
    "": {{
      "name": "root",
      "dependencies": {{
{}
      }},
    }},
  }},
  "packages": {{
{}
  }}
}}
"#,
            declared.collect::<Vec<_>>().join("\n"),
            entries.into_values().collect::<Vec<_>>().join("\n\n"),
        );
        let manifest = json!({ "name": "root", "dependencies": dependencies });

        let file = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(file.path(), &lock).unwrap();
        let read = parse(file.path()).unwrap();
        for (key, package) in &read.packages {
            let has = package.bun_bundled.iter().map(|it| it.path.join("/"));
            let has: BTreeSet<_> = has.collect();
            let ships = shipped.get(key).into_iter().flat_map(|(ships, _)| ships);
            let ships = ships.map(|it| it.to_string()).collect();
            proptest::prop_assert_eq!(has, ships, "{} in\n{}", key, &lock);
            let is_marked = package.extra_meta.contains_key("bundled");
            proptest::prop_assert!(!is_marked, "{} in\n{}", key, &lock);
        }
        proptest::prop_assert_eq!(written(&read, manifest.clone()), lock.as_str());

        // A resolve doesn't reach what's shipped.
        let mut resolved = read.clone();
        resolved.bun_file = Default::default();
        let mut installed = BTreeSet::from(["s", "t"]);
        for (key, (_, own)) in &shipped {
            let owner = resolved.packages.get_mut(key).unwrap();
            let is_own = |name: &String| own.contains(&name.as_str());
            let names = owner.dependencies.keys().filter(|it| !is_own(it)).cloned();
            owner.bundled_dependencies = names.collect();
            owner.dependencies.retain(|name, _| is_own(name));
            owner.bun_bundled.clear();
            installed.extend(reached(own, &[]));
        }
        resolved.packages.retain(|_, it| {
            it.version == of_project || installed.contains(it.name.as_str())
        });
        resolved.overlay_metadata_from(&read);
        proptest::prop_assert_eq!(written(&resolved, manifest), lock);
    }
}

const SHIPPED: [&str; 4] = ["@x/a", "b", "c", "d"];

/// Non-registry specifier classes (github:, file:, link:, https:,
/// workspace:) must parse into `LocalSource` rather than fall
/// through as registry pins. The installer routes by
/// `LocalSource`, so mis-classification here sends the package
/// through the default registry and either 404s or downloads the
/// wrong tarball — bug class #1 in the parity report.
#[test]
fn test_parse_routes_non_registry_specs_to_localsource() {
    let tmp = tempfile::NamedTempFile::new().unwrap();
    let content = r#"{
  "lockfileVersion": 1,
  "workspaces": {
    "": {
      "dependencies": {
        "vfs": "github:collinstevens/vfs#0b6ea53",
        "localdir": "file:./vendor/localdir",
        "localtgz": "file:./vendor/thing.tgz",
        "sibling": "link:../sibling",
        "remote": "https://example.com/thing.tgz"
      }
    }
  },
  "packages": {
    "vfs": ["vfs@github:collinstevens/vfs#0b6ea53abcdef", {}, "collinstevens-vfs-0b6ea53abcdef"],
    "localdir": ["localdir@file:./vendor/localdir", {}],
    "localtgz": ["localtgz@file:./vendor/thing.tgz", {}],
    "sibling": ["sibling@link:../sibling", {}],
    "remote": ["remote@https://example.com/thing.tgz", {}]
  }
}"#;
    std::fs::write(tmp.path(), content).unwrap();
    let graph = parse(tmp.path()).unwrap();

    let vfs = graph
        .packages
        .values()
        .find(|p| p.name == "vfs")
        .expect("vfs package");
    assert!(
        matches!(vfs.local_source, Some(LocalSource::Git(_))),
        "github dep must be LocalSource::Git, got {:?}",
        vfs.local_source
    );

    let localdir = graph
        .packages
        .values()
        .find(|p| p.name == "localdir")
        .expect("localdir package");
    assert!(
        matches!(localdir.local_source, Some(LocalSource::Directory(_))),
        "file:./dir must be LocalSource::Directory, got {:?}",
        localdir.local_source
    );

    let localtgz = graph
        .packages
        .values()
        .find(|p| p.name == "localtgz")
        .expect("localtgz package");
    assert!(
        matches!(localtgz.local_source, Some(LocalSource::Tarball(_))),
        "file:./*.tgz must be LocalSource::Tarball, got {:?}",
        localtgz.local_source
    );

    let sibling = graph
        .packages
        .values()
        .find(|p| p.name == "sibling")
        .expect("sibling package");
    assert!(
        matches!(sibling.local_source, Some(LocalSource::Link(_))),
        "link: must be LocalSource::Link, got {:?}",
        sibling.local_source
    );

    let remote = graph
        .packages
        .values()
        .find(|p| p.name == "remote")
        .expect("remote package");
    assert!(
        matches!(remote.local_source, Some(LocalSource::RemoteTarball(_))),
        "https://*.tgz must be LocalSource::RemoteTarball, got {:?}",
        remote.local_source
    );

    // Each has the key a fresh resolve gives it, so the two graphs of one
    // project name one store entry.
    for pkg in [vfs, localdir, localtgz, remote] {
        let source = pkg.local_source.as_ref().unwrap();
        assert_eq!(pkg.dep_path, source.dep_path(&pkg.name));
    }
}

#[test]
fn test_parse_bun_workspace_package_path_as_link_target() {
    let tmp = tempfile::NamedTempFile::new().unwrap();
    let content = r#"{
  "lockfileVersion": 1,
  "workspaces": {
    "": { "name": "root" },
    "packages/app": {
      "name": "app",
      "dependencies": { "lib": "workspace:*" }
    },
    "packages/lib": { "name": "lib" }
  },
  "packages": {
    "app": ["app@workspace:packages/app"],
    "lib": ["lib@workspace:packages/lib"]
  }
}"#;
    std::fs::write(tmp.path(), content).unwrap();
    let graph = parse(tmp.path()).unwrap();

    let lib = graph.packages.get("lib@workspace:packages/lib").unwrap();
    assert_eq!(
        lib.local_source.as_ref().and_then(LocalSource::path),
        Some(Path::new("packages/lib"))
    );

    let app_deps = graph.importers.get("packages/app").unwrap();
    assert_eq!(app_deps[0].dep_path, "lib@workspace:packages/lib");
}

/// npm-alias ident: bun writes `<real>@<version>` as the ident
/// string while using the alias name as the `packages[]` hoist
/// key. Aube's earlier writer emitted `<alias>@<version>` and
/// produced a gratuitous diff against bun's own output. Cover
/// both parse (populates `alias_of`) and write (emits real name
/// in ident).
#[test]
fn test_parse_and_write_npm_alias() {
    let tmp = tempfile::NamedTempFile::new().unwrap();
    let sri = fake_sri('a');
    let content = r#"{
  "lockfileVersion": 1,
  "workspaces": {
    "": { "dependencies": { "h3-v2": "npm:h3@2.0.1" } }
  },
  "packages": {
    "h3-v2": ["h3@2.0.1", "", {}, "SRI"]
  }
}"#
    .replace("SRI", &sri);
    std::fs::write(tmp.path(), &content).unwrap();
    let graph = parse(tmp.path()).unwrap();
    let h3 = graph
        .packages
        .values()
        .find(|p| p.name == "h3-v2")
        .expect("h3-v2 package");
    assert_eq!(h3.alias_of.as_deref(), Some("h3"));
    assert_eq!(h3.version, "2.0.1");

    let manifest = aube_manifest::PackageJson {
        name: Some("root".to_string()),
        dependencies: [("h3-v2".to_string(), "npm:h3@2.0.1".to_string())]
            .into_iter()
            .collect(),
        ..Default::default()
    };
    let out = tempfile::NamedTempFile::new().unwrap();
    write(out.path(), &graph, &manifest).unwrap();
    let written = std::fs::read_to_string(out.path()).unwrap();

    // Ident reads `h3@2.0.1` (registry identity), not `h3-v2@...`.
    assert!(
        written.contains("\"h3@2.0.1\""),
        "expected ident `h3@2.0.1`, got:\n{written}"
    );
    assert!(
        !written.contains("\"h3-v2@2.0.1\""),
        "alias-name ident leaked into packages entry:\n{written}"
    );
}

/// Per-entry meta blocks bun preserves that aube historically
/// dropped: `peerDependencies`, `optionalPeers`, `os`, `cpu`,
/// `libc`. Round-trip through a single package entry and confirm
/// every field survives re-parse.
#[test]
fn test_roundtrip_peer_and_platform_metadata() {
    let tmp = tempfile::NamedTempFile::new().unwrap();
    let sri = fake_sri('a');
    let content = r#"{
  "lockfileVersion": 1,
  "workspaces": { "": { "dependencies": { "foo": "^1.0.0" } } },
  "packages": {
    "foo": ["foo@1.0.0", "", {
      "peerDependencies": { "react": "^18.0.0" },
      "optionalPeers": ["react"],
      "os": ["linux", "darwin"],
      "cpu": ["x64", "arm64"],
      "libc": ["glibc"]
    }, "SRI"]
  }
}"#
    .replace("SRI", &sri);
    std::fs::write(tmp.path(), &content).unwrap();
    let graph = parse(tmp.path()).unwrap();
    let foo = &graph.packages["foo@1.0.0"];
    assert_eq!(
        foo.peer_dependencies.get("react").map(String::as_str),
        Some("^18.0.0")
    );
    assert!(
        foo.peer_dependencies_meta
            .get("react")
            .is_some_and(|m| m.optional)
    );
    assert_eq!(
        foo.os.as_slice(),
        &["linux".to_string(), "darwin".to_string()]
    );
    assert_eq!(
        foo.cpu.as_slice(),
        &["x64".to_string(), "arm64".to_string()]
    );
    assert_eq!(foo.libc.as_slice(), &["glibc".to_string()]);

    let manifest = aube_manifest::PackageJson {
        name: Some("root".to_string()),
        dependencies: [("foo".to_string(), "^1.0.0".to_string())]
            .into_iter()
            .collect(),
        ..Default::default()
    };
    let out = tempfile::NamedTempFile::new().unwrap();
    write(out.path(), &graph, &manifest).unwrap();
    let reparsed = parse(out.path()).unwrap();
    let foo2 = &reparsed.packages["foo@1.0.0"];
    assert_eq!(foo2.peer_dependencies, foo.peer_dependencies);
    assert_eq!(foo2.os, foo.os);
    assert_eq!(foo2.cpu, foo.cpu);
    assert_eq!(foo2.libc, foo.libc);
}

#[test]
fn test_parse_scalar_platform_metadata() {
    let tmp = tempfile::NamedTempFile::new().unwrap();
    let sri = fake_sri('a');
    let content = r#"{
  "lockfileVersion": 1,
  "workspaces": { "": { "dependencies": { "@esbuild/darwin-arm64": "0.27.2" } } },
  "packages": {
    "@esbuild/darwin-arm64": ["@esbuild/darwin-arm64@0.27.2", "", {
      "os": "darwin",
      "cpu": "arm64",
      "libc": "glibc"
    }, "SRI"]
  }
}"#
    .replace("SRI", &sri);
    std::fs::write(tmp.path(), &content).unwrap();

    let graph = parse(tmp.path()).unwrap();
    let pkg = &graph.packages["@esbuild/darwin-arm64@0.27.2"];
    assert_eq!(pkg.os.as_slice(), &["darwin".to_string()]);
    assert_eq!(pkg.cpu.as_slice(), &["arm64".to_string()]);
    assert_eq!(pkg.libc.as_slice(), &["glibc".to_string()]);
}

/// What `bun.lock` says of a project comes from its `package.json`, as in bun: a peer it
/// no longer has is dropped, and one that only `peerDependenciesMeta` names has any
/// version. A field Nub doesn't know is kept.
#[test]
fn a_projects_peers_are_written_from_its_package_json() {
    let project = tempfile::TempDir::new().unwrap();
    let write_file = |name: &str, text: &str| {
        let path = project.path().join(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, text).unwrap();
        path
    };
    let manifest = write_file("package.json", r#"{"name":"root","version":"1.0.0"}"#);
    write_file(
        "packages/app/package.json",
        r#"{
  "name": "app",
  "version": "2.0.0",
  "peerDependencies": { "react": "^19.0.0" },
  "peerDependenciesMeta": { "vite": { "optional": true } }
}"#,
    );
    let lock_path = write_file(
        "bun.lock",
        r#"{
  "lockfileVersion": 1,
  "workspaces": {
    "": { "name": "root" },
    "packages/app": {
      "name": "app",
      "version": "2.0.0",
      "peerDependencies": { "react": "^18.0.0", "vue": "^3.0.0" },
      "optionalPeers": ["react", "vue"],
      "unknown": "kept"
    }
  },
  "packages": {}
}"#,
    );

    let mut graph = parse(&lock_path).unwrap();
    let manifest = aube_manifest::PackageJson::from_path(&manifest).unwrap();
    let app = project.path().join("packages/app/package.json");
    let app = aube_manifest::PackageJson::from_path(&app).unwrap();
    let manifests = [
        (".".to_string(), manifest),
        ("packages/app".to_string(), app),
    ];
    let changed = |graph: &LockfileGraph| -> Vec<_> {
        let changed = super::write::changed_fields(graph, &manifests);
        let fields = changed.iter().map(|it| (it.importer.to_string(), it.field));
        fields.collect()
    };
    let peers = [("packages/app".to_string(), "peerDependencies")];
    assert_eq!(changed(&graph)[..1], peers);
    // What a graph read from a pnpm lockfile has stays there.
    let app_fields = graph
        .workspace_extra_fields
        .get_mut("packages/app")
        .unwrap();
    app_fields.insert("publishDirectory".to_string(), "dist".into());
    write(&lock_path, &graph, &manifests[0].1).unwrap();
    let graph = parse(&lock_path).unwrap();
    assert_eq!(changed(&graph), []);
    let written = &graph.workspace_extra_fields["packages/app"];
    let expected = serde_json::json!({
        "name": "app",
        "version": "2.0.0",
        "peerDependencies": { "react": "^19.0.0", "vite": "*" },
        "optionalPeers": ["vite"],
        "unknown": "kept",
    });
    assert_eq!(serde_json::to_value(written).unwrap(), expected);
}

// bun records a git dep as `[ident, {meta}, "<owner>-<repo>-<commit>",
// integrity]` where the ident keeps the git specifier form
// (`ms@github:vercel/ms#<commit>`) — verified against bun 1.3.14, whose
// frozen install also requires the repo-tag element and fails
// "Failed to resolve root prod dependency" when the entry is missing
// entirely. The resolver keys git packages by their hashed dep_path
// (`ms@git+<hash>`), which never matches the `name@version` canonical
// key, so the writer used to drop them from `packages` wholesale.
#[test]
fn git_sourced_packages_are_emitted_with_bun_git_tuple_shape() {
    let sha = "1c6264b795492e8fdecbc82cb8802fcfbfc08d26";
    let sri = fake_sri('g');
    let local = LocalSource::Git(crate::GitSource {
        url: "https://github.com/vercel/ms.git".to_string(),
        committish: Some("2.1.3".to_string()),
        resolved: sha.to_string(),
        integrity: None,
        subpath: None,
    });
    let dep_path = local.dep_path("ms");
    let mut graph = LockfileGraph::default();
    graph.packages.insert(
        dep_path.clone(),
        LockedPackage {
            name: "ms".to_string(),
            version: "2.1.3".to_string(),
            integrity: Some(sri.clone()),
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
    // bun pins idents to the SHORT 7-char sha; the full form makes
    // bun 1.3.14 exit 0 without materializing the package.
    let short = &sha[..7];
    assert!(
        body.contains(&format!(
            "\"ms\": [\"ms@github:vercel/ms#{short}\", {{}}, \"vercel-ms-{short}\"]"
        )),
        "git dep must be emitted as bun's git tuple; got:\n{body}"
    );
    assert!(
        !body.contains(&sri),
        "a fresh resolve's own tarball SRI must not be written as bun's \
         git integrity (bun verifies it against the artifact it fetches): {body}"
    );

    // The reader reconstructs the git source from the written entry.
    let reparsed = parse(out.path()).unwrap();
    let pkg = reparsed
        .packages
        .values()
        .find(|p| p.name == "ms")
        .expect("git package must survive a write/parse round-trip");
    let Some(LocalSource::Git(git)) = &pkg.local_source else {
        panic!("expected git local source, got {:?}", pkg.local_source);
    };
    assert_eq!(git.url, "https://github.com/vercel/ms.git");
    assert_eq!(git.resolved, short);
}

/// The `github:` form has no room for a login, so bun clones the address itself,
/// at the whole commit.
#[test]
fn a_git_address_bun_clones_is_written_as_bun_writes_it() {
    let sha = "1c6264b795492e8fdecbc82cb8802fcfbfc08d26";
    for url in [
        "https://me:token@github.com/vercel/ms.git",
        "ssh://git@github.com/vercel/ms.git",
    ] {
        let entry = format!(r#""ms": ["ms@git+{url}#{sha}", {{}}, "{sha}"]"#);
        let tmp = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(
            tmp.path(),
            format!(
                r#"{{ "lockfileVersion": 1, "workspaces": {{ "": {{ "dependencies": {{ "ms": "git+{url}#2.1.3" }} }} }}, "packages": {{ {entry} }} }}"#
            ),
        )
        .unwrap();
        let mut graph = parse(tmp.path()).unwrap();
        let mut manifest = aube_manifest::PackageJson::default();
        manifest
            .dependencies
            .insert("ms".to_string(), format!("git+{url}#2.1.3"));
        let written = |graph: &LockfileGraph| {
            write(tmp.path(), graph, &manifest).unwrap();
            std::fs::read_to_string(tmp.path()).unwrap()
        };
        let body = written(&graph);
        assert!(body.contains(&entry), "read back: {body}");
        // A resolve knows the package's own version instead of bun's ident.
        for pkg in graph.packages.values_mut() {
            pkg.version = "2.1.3".to_string();
        }
        let body = written(&graph);
        assert!(body.contains(&entry), "resolved: {body}");
    }
}

// bun clones every repository but a GitHub shorthand, and its install runs
// `git ls-tree <tag>` in that clone, so the tag is the commit itself.
#[test]
fn a_cloned_git_repository_is_tagged_with_its_commit() {
    let sha = "1c6264b795492e8fdecbc82cb8802fcfbfc08d26";
    let rewrite = |graph: &LockfileGraph, declared: &str| {
        let manifest = aube_manifest::PackageJson {
            name: Some("test".to_string()),
            dependencies: BTreeMap::from([("dep".to_string(), declared.to_string())]),
            ..Default::default()
        };
        let out = tempfile::NamedTempFile::new().unwrap();
        write(out.path(), graph, &manifest).unwrap();
        let body = std::fs::read_to_string(out.path()).unwrap();
        (body, parse(out.path()).unwrap())
    };

    let gitlab = "https://gitlab.com/org/dep.git";
    let gitlab_ssh = "ssh://git@gitlab.com/org/dep.git";
    let subgroup = "https://gitlab.com/org/sub/dep.git";
    let subgroup_ssh = "ssh://git@gitlab.com/org/sub/dep.git";
    let other = "https://git.example.com/org/dep.git";
    for (declared, url, recorded) in [
        ("git+https://git.example.com/org/dep.git#v1", other, other),
        ("https://gitlab.com/org/dep.git#v1", gitlab, gitlab),
        ("gitlab:org/dep#v1", gitlab, gitlab_ssh),
        ("gitlab:org/sub/dep#v1", subgroup, subgroup_ssh),
    ] {
        let source = LocalSource::Git(crate::GitSource {
            url: url.to_string(),
            committish: Some("v1".to_string()),
            resolved: sha.to_string(),
            integrity: None,
            subpath: None,
        });
        let dep_path = source.dep_path("dep");
        let graph = LockfileGraph {
            packages: BTreeMap::from([(
                dep_path.clone(),
                LockedPackage {
                    name: "dep".to_string(),
                    version: "1.0.0".to_string(),
                    dep_path: dep_path.clone(),
                    local_source: Some(source),
                    ..Default::default()
                },
            )]),
            importers: BTreeMap::from([(
                ".".to_string(),
                vec![DirectDep {
                    name: "dep".to_string(),
                    dep_path,
                    dep_type: DepType::Production,
                    specifier: Some(declared.to_string()),
                }],
            )]),
            ..Default::default()
        };
        let (fresh, reread) = rewrite(&graph, declared);
        let entry = format!("\"dep\": [\"dep@git+{recorded}#{sha}\", {{}}, \"{sha}\"]");
        assert!(fresh.contains(&entry), "expected {entry} in:\n{fresh}");
        assert_eq!(rewrite(&reread, declared).0, fresh);
    }

    // bun up to 1.3 records GitLab's shorthand like this.
    let declared = "gitlab:org/dep#v1";
    let entry = format!(r#""dep": ["dep@git+ssh://gitlab:org/dep#{sha}", {{}}, "{sha}"]"#);
    let bun = tempfile::NamedTempFile::new().unwrap();
    let project = format!(r#"{{ "name": "test", "dependencies": {{ "dep": "{declared}" }} }}"#);
    let content = format!(
        r#"{{ "lockfileVersion": 1, "workspaces": {{ "": {project} }}, "packages": {{ {entry} }} }}"#
    );
    std::fs::write(bun.path(), content).unwrap();
    let graph = parse(bun.path()).unwrap();
    let sources: Vec<_> = graph
        .packages
        .values()
        .map(|pkg| &pkg.local_source)
        .collect();
    let [Some(LocalSource::Git(git))] = sources[..] else {
        panic!("expected one git source, got {sources:?}");
    };
    assert_eq!(git.url, gitlab);
    assert!(rewrite(&graph, declared).0.contains(&entry));

    // Nub used to write a shorthand and a tag bun can't use.
    let old = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(
        old.path(),
        r#"{
  "lockfileVersion": 1,
  "workspaces": { "": { "name": "test", "dependencies": { "dep": "gitlab:org/dep#v1" } } },
  "packages": { "dep": ["dep@gitlab:org/dep#1c6264b", {}, "org-dep-1c6264b"] }
}"#,
    )
    .unwrap();
    let (healed, _) = rewrite(&parse(old.path()).unwrap(), "gitlab:org/dep#v1");
    assert!(
        healed.contains(
            r#""dep": ["dep@git+ssh://git@gitlab.com/org/dep.git#1c6264b", {}, "1c6264b"]"#
        ),
        "{healed}"
    );
}

// bun records two things no resolve can tell: its own hash of GitHub's archive, and
// the archive's root folder, here with the owner in other capitals than the specifier.
// Its frozen install goes by both, so an entry stays while its repository and commit do.
#[test]
fn a_github_entry_is_kept_while_its_commit_is_the_same() {
    let entry = format!(
        r#""signal": ["libsignal@github:whiskeysockets/libsignal-node#1c6264b", {{}}, "WhiskeySockets-libsignal-node-1c6264b", "{}"]"#,
        fake_sri('b')
    );
    let shorthand = "github:whiskeysockets/libsignal-node";
    let old = format!(
        r#"{{
  "lockfileVersion": 1,
  "workspaces": {{ "": {{ "name": "test", "dependencies": {{ "signal": "{shorthand}" }} }} }},
  "packages": {{ {entry} }}
}}"#
    );
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("bun.lock");
    let write_over_old = |graph: &LockfileGraph, declared: &str| {
        std::fs::write(&path, &old).unwrap();
        let manifest = aube_manifest::PackageJson {
            name: Some("test".to_string()),
            dependencies: BTreeMap::from([("signal".to_string(), declared.to_string())]),
            ..Default::default()
        };
        crate::write_lockfile_as(dir.path(), graph, &manifest, crate::LockfileKind::Bun).unwrap();
        std::fs::read_to_string(&path).unwrap()
    };
    let resolved = |commit: &str, declared: &str| {
        let repository = declared
            .strip_prefix("github:")
            .unwrap_or("whiskeysockets/libsignal-node");
        let source = LocalSource::RemoteTarball(crate::RemoteTarballSource {
            url: format!("https://codeload.github.com/{repository}/tar.gz/{commit}"),
            integrity: fake_sri('r'),
            git_hosted: true,
        });
        let dep_path = source.dep_path("signal");
        let package = LockedPackage {
            name: "signal".to_string(),
            version: "2.0.1".to_string(),
            integrity: Some(fake_sri('r')),
            dep_path: dep_path.clone(),
            local_source: Some(source),
            ..Default::default()
        };
        let direct = DirectDep {
            name: "signal".to_string(),
            dep_path: dep_path.clone(),
            dep_type: DepType::Production,
            specifier: Some(declared.to_string()),
        };
        LockfileGraph {
            packages: BTreeMap::from([(dep_path, package)]),
            importers: BTreeMap::from([(".".to_string(), vec![direct])]),
            ..Default::default()
        }
    };

    std::fs::write(&path, &old).unwrap();
    let read = parse(&path).unwrap();
    let same = "1c6264b795492e8fdecbc82cb8802fcfbfc08d26";
    let respelled = "github:WhiskeySockets/libsignal-node";
    for (graph, declared) in [
        (read, shorthand),
        (resolved(same, shorthand), shorthand),
        (resolved(same, respelled), respelled),
    ] {
        let written = write_over_old(&graph, declared);
        assert!(written.contains(&entry), "expected {entry} in:\n{written}");
    }

    let other = "5".repeat(40);
    let ssh = "git+ssh://git@github.com/whiskeysockets/libsignal-node.git";
    for (commit, declared, tail) in [
        (
            &other[..],
            shorthand,
            r#"@github:whiskeysockets/libsignal-node#5555555", {}, "whiskeysockets-libsignal-node-5555555"]"#.to_string(),
        ),
        (same, ssh, format!(r#"@{ssh}#{same}", {{}}, "{same}"]"#)),
    ] {
        let written = write_over_old(&resolved(commit, declared), declared);
        assert!(written.contains(&tail), "expected {tail} in:\n{written}");
    }
}

// bun's ident names a repository but no directory inside it. The specifier
// that declared the dependency does, wherever the lockfile keeps it, unless an
// override replaced it. Two directories of one repository are two packages. An
// optional peer isn't linked, so its specifier declares nothing.
#[test]
fn a_git_directory_is_read_from_the_specifier_that_declares_it() {
    let tmp = tempfile::NamedTempFile::new().unwrap();
    let content = r#"{
  "lockfileVersion": 1,
  "configVersion": 1,
  "workspaces": {
    "": {
      "name": "dirs",
      "dependencies": {
        "cataloged": "catalog:",
        "host": "^1.0.0",
        "moved": "github:org/mono#main&path:/packages/old",
        "overridden": "^9.0.0",
        "root": "github:org/mono#main&path:/packages/replaced",
        "ui": "github:org/mono#main&path:/packages/ui",
      },
      "devDependencies": {
        "root": "github:org/mono#main",
      },
      "peerDependencies": {
        "peer": "github:org/mono#main&path:/packages/peer",
      },
    },
    "packages/app": {
      "name": "app",
      "peerDependencies": {
        "root": "github:org/mono#main&path:/packages/unused",
      },
      "optionalPeers": ["root"],
    },
  },
  "overrides": {
    "elsewhere>root": "github:org/mono#main&path:/packages/elsewhere",
    "moved": "github:org/mono#main&path:/packages/moved",
    "overridden": "github:org/mono#main&path:/packages/overridden",
  },
  "catalog": {
    "cataloged": "github:org/mono#main&path:/packages/cataloged",
  },
  "packages": {
    "cataloged": ["cataloged@github:org/mono#1c6264b", {}, "org-mono-1c6264b"],
    "host": ["host@1.0.0", "", { "dependencies": { "ui": "github:org/mono#main&path=packages/ui%26examples" } }, "SRI"],
    "moved": ["moved@github:org/mono#1c6264b", {}, "org-mono-1c6264b"],
    "overridden": ["overridden@github:org/mono#1c6264b", {}, "org-mono-1c6264b"],
    "peer": ["peer@github:org/mono#1c6264b", {}, "org-mono-1c6264b"],
    "root": ["root@github:org/mono#1c6264b", {}, "org-mono-1c6264b"],
    "ui": ["ui@github:org/mono#1c6264b", {}, "org-mono-1c6264b"],
    "host/ui": ["ui@github:org/mono#1c6264b", {}, "org-mono-1c6264b"],
  }
}"#
    .replace("SRI", &fake_sri('c'));
    std::fs::write(tmp.path(), content).unwrap();
    let graph = parse(tmp.path()).unwrap();

    let directory = |dep_path: &str| {
        let pkg = &graph.packages[dep_path];
        assert_eq!(pkg.version, "github:org/mono#1c6264b", "{dep_path}");
        let Some(LocalSource::Git(git)) = &pkg.local_source else {
            panic!("{dep_path} must be a git source, got {pkg:?}");
        };
        assert_eq!(git.resolved, "1c6264b", "{dep_path}");
        git.subpath.clone()
    };
    let direct: BTreeMap<&str, Option<String>> = graph.importers["."]
        .iter()
        .filter(|dep| dep.name != "host")
        .map(|dep| (dep.name.as_str(), directory(&dep.dep_path)))
        .collect();
    assert_eq!(
        direct,
        BTreeMap::from([
            ("cataloged", Some("packages/cataloged".to_string())),
            ("moved", Some("packages/moved".to_string())),
            ("overridden", Some("packages/overridden".to_string())),
            ("peer", Some("packages/peer".to_string())),
            ("root", None),
            ("ui", Some("packages/ui".to_string())),
        ])
    );
    let nested = &graph.packages["host@1.0.0"].dependencies["ui"];
    assert_eq!(
        directory(&format!("ui@{nested}")).as_deref(),
        Some("packages/ui&examples")
    );

    // Writing it back records each directory in its own entry. bun can't
    // install one, and a tag it can't find stops it installing the root.
    let manifest = aube_manifest::PackageJson {
        name: Some("dirs".to_string()),
        dependencies: graph.importers["."]
            .iter()
            .map(|dep| (dep.name.clone(), dep.specifier.clone().unwrap()))
            .collect(),
        ..Default::default()
    };
    let rewrite = |graph: &LockfileGraph| {
        let out = tempfile::NamedTempFile::new().unwrap();
        write(out.path(), graph, &manifest).unwrap();
        let body = std::fs::read_to_string(out.path()).unwrap();
        (body, parse(out.path()).unwrap())
    };
    let (body, reread) = rewrite(&graph);
    for (entry, directory) in [
        ("root", ""),
        ("ui", "&path:/packages/ui"),
        ("host/ui", "&path=packages/ui%26examples"),
    ] {
        let name = entry.trim_start_matches("host/");
        let line = format!(
            "\"{entry}\": [\"{name}@github:org/mono#1c6264b{directory}\", {{}}, \"org-mono-1c6264b{directory}\"]"
        );
        assert!(body.contains(&line), "missing {line} in:\n{body}");
    }
    assert_eq!(rewrite(&reread).0, body);
}

// The entry of a directory says nothing about the repository's root at the same
// commit, nor the other way round.
#[test]
fn a_github_entry_is_not_kept_for_another_directory() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("bun.lock");
    let entry = |directory: &str| {
        format!(
            r#""ui": ["ui@github:org/mono#1c6264b{directory}", {{}}, "org-mono-1c6264b{directory}"]"#
        )
    };
    let lock = |directory: &str| {
        let content = format!(
            r#"{{
  "lockfileVersion": 1,
  "workspaces": {{ "": {{ "name": "dirs", "dependencies": {{ "ui": "github:org/mono#main{directory}" }} }} }},
  "packages": {{ {} }}
}}"#,
            entry(directory)
        );
        std::fs::write(&path, content).unwrap();
    };
    for (old, new) in [("&path:/packages/ui", ""), ("", "&path:/packages/ui")] {
        lock(new);
        let graph = parse(&path).unwrap();
        lock(old);
        let manifest = aube_manifest::PackageJson {
            name: Some("dirs".to_string()),
            dependencies: [("ui".to_string(), format!("github:org/mono#main{new}"))].into(),
            ..Default::default()
        };
        crate::write_lockfile_as(dir.path(), &graph, &manifest, crate::LockfileKind::Bun).unwrap();
        let written = std::fs::read_to_string(&path).unwrap();
        assert!(
            written.contains(&entry(new)),
            "{old:?} to {new:?}:\n{written}"
        );
    }
}

// A hosted-git dependency the resolver fetched through a codeload archive
// arrives as a `RemoteTarball { git_hosted: true }`, NOT a
// `LocalSource::Git`. The writer must still emit bun's git tuple (git-spec
// ident + `owner-repo-sha` repo-tag, no integrity), because a cold-cache
// `bun install --frozen-lockfile` fetches the dep from GitHub and rejects
// the registry-shaped collapse with `IntegrityCheckFailed`. This is the
// shape both `aube install` (fresh resolve) and a pnpm-v9 lockfile feed the
// writer, so it is the real-world git-dep path — not the synthetic
// `LocalSource::Git` one the test above covers.
#[test]
fn git_hosted_remote_tarball_is_emitted_as_bun_git_tuple() {
    let sha = "1c6264b795492e8fdecbc82cb8802fcfbfc08d26";
    // The resolver's own codeload-tarball SRI — a different artifact than
    // the one bun hashes, so it must NOT be written as bun's integrity.
    let aube_sri = fake_sri('r');
    let local = LocalSource::RemoteTarball(crate::RemoteTarballSource {
        url: format!("https://codeload.github.com/vercel/ms/tar.gz/{sha}"),
        integrity: aube_sri.clone(),
        git_hosted: true,
    });
    let dep_path = local.dep_path("ms");
    let mut graph = LockfileGraph::default();
    graph.packages.insert(
        dep_path.clone(),
        LockedPackage {
            name: "ms".to_string(),
            version: "2.1.3".to_string(),
            integrity: Some(aube_sri.clone()),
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
            specifier: Some("git+https://github.com/vercel/ms.git#1c6264b".to_string()),
        }],
    );
    let manifest = aube_manifest::PackageJson {
        name: Some("test".to_string()),
        version: Some("1.0.0".to_string()),
        dependencies: [(
            "ms".to_string(),
            format!("git+https://github.com/vercel/ms.git#{sha}"),
        )]
        .into_iter()
        .collect(),
        ..Default::default()
    };

    let out = tempfile::NamedTempFile::new().unwrap();
    write(out.path(), &graph, &manifest).unwrap();
    let body = std::fs::read_to_string(out.path()).unwrap();

    let short = &sha[..7];
    assert!(
        body.contains(&format!(
            "\"ms\": [\"ms@github:vercel/ms#{short}\", {{}}, \"vercel-ms-{short}\"]"
        )),
        "a git_hosted tarball must serialize as bun's git tuple (git-spec \
         ident + repo-tag, no integrity); got:\n{body}"
    );
    assert!(
        !body.contains(&aube_sri),
        "the resolver's codeload SRI must not leak in as bun's git \
         integrity (bun verifies its own pack hash): {body}"
    );
    assert!(
        !body.contains("\"ms@2.1.3\""),
        "the git dep must NOT collapse into a registry-shaped `ms@2.1.3` \
         entry (the bug that fails bun's cold-cache frozen install):\n{body}"
    );
}

/// bun stamps `lockfileVersion: 2` on fresh installs as of bun 1.4
/// (`bun.lock.rs`: `Version::CURRENT = V2`). v1→v2 added only parse-time
/// strictness on identical on-disk content, so a v2 lockfile parses
/// through the same path as v1 — its package versions and integrity
/// hashes must land on the graph unchanged. The same `{ ident, "",
/// { meta }, integrity }` tuple shape is used; only the header number
/// differs from `test_parse_simple`.
#[test]
fn test_parse_accepts_lockfile_version_2() {
    let tmp = tempfile::NamedTempFile::new().unwrap();
    let sri_foo = fake_sri('a');
    let sri_bar = fake_sri('b');
    let content = r#"{
  "lockfileVersion": 2,
  "workspaces": {
    "": {
      "name": "test",
      "dependencies": {
        "foo": "^1.0.0",
        "bar": "^2.0.0",
      },
    },
  },
  "packages": {
    "foo": ["foo@1.2.3", "", { "dependencies": { "bar": "^2.0.0" } }, "SRI_FOO"],
    "bar": ["bar@2.5.0", "", {}, "SRI_BAR"],
  }
}"#
    .replace("SRI_FOO", &sri_foo)
    .replace("SRI_BAR", &sri_bar);
    std::fs::write(tmp.path(), &content).unwrap();
    let graph = parse(tmp.path()).unwrap();

    assert_eq!(graph.packages.len(), 2);
    assert_eq!(
        graph.packages["foo@1.2.3"].integrity.as_deref(),
        Some(sri_foo.as_str())
    );
    assert_eq!(
        graph.packages["bar@2.5.0"].integrity.as_deref(),
        Some(sri_bar.as_str())
    );
    assert_eq!(
        graph.packages["foo@1.2.3"]
            .dependencies
            .get("bar")
            .map(String::as_str),
        Some("2.5.0")
    );
    let root = graph.importers.get(".").unwrap();
    assert!(root.iter().any(|d| d.name == "foo"));
    assert!(root.iter().any(|d| d.name == "bar"));
}

/// v1 to v3 are the known bun.lock shapes; an unknown version (a future
/// format, or a corrupt/hand-edited header) must still be rejected
/// rather than silently mis-parsed against their layout.
#[test]
fn test_parse_rejects_unsupported_lockfile_version() {
    let tmp = tempfile::NamedTempFile::new().unwrap();
    let content = r#"{
  "lockfileVersion": 4,
  "workspaces": { "": { "name": "test" } },
  "packages": {}
}"#;
    std::fs::write(tmp.path(), content).unwrap();
    let err = parse(tmp.path()).unwrap_err();
    let msg = err.to_string();
    assert!(
        msg.contains("lockfileVersion 4") && msg.contains("expected 1, 2 or 3"),
        "unsupported version error should name the version and the supported set, got: {msg}"
    );
}

/// The LENIENT default (standalone aube, `strict_unsupported_source:
/// false`): an ident tail with an unrecognized protocol falls through to
/// a plain registry pin, exactly as before the strict policy existed —
/// the in-crate suite runs under the default embedder, so this pins the
/// fork-discipline guarantee that only a strict profile changes behavior.
#[test]
fn test_unknown_protocol_tail_stays_a_registry_pin_by_default() {
    assert!(!aube_util::embedder().strict_unsupported_source);
    let tmp = tempfile::NamedTempFile::new().unwrap();
    let content = r#"{
  "lockfileVersion": 1,
  "workspaces": { "": { "dependencies": { "foo": "exotic:bar" } } },
  "packages": { "foo": ["foo@exotic:bar", {}] }
}"#;
    std::fs::write(tmp.path(), content).unwrap();
    let graph = parse(tmp.path()).expect("lenient default must not fatal");
    let foo = graph
        .packages
        .values()
        .find(|p| p.name == "foo")
        .expect("foo reclassified as a registry package");
    assert_eq!(foo.version, "exotic:bar");
    assert!(foo.local_source.is_none());
}

/// bun writes no edge for a package's resolved peer, required or optional:
/// the peer stays in `peerDependencies`/`optionalPeers`, which is where an
/// install from the lockfile links it from. openai declares no dependencies,
/// so its declared ranges are known and empty.
#[test]
fn write_records_a_resolved_peer_only_in_its_peer_declaration() {
    let mut graph = LockfileGraph::default();
    graph.importers.insert(
        ".".to_string(),
        ["openai", "ws", "zod"]
            .into_iter()
            .map(|name| DirectDep {
                name: name.to_string(),
                dep_path: format!("{name}@1.0.0"),
                dep_type: DepType::Production,
                specifier: Some("1.0.0".to_string()),
            })
            .collect(),
    );
    let mut openai = LockedPackage {
        name: "openai".to_string(),
        version: "1.0.0".to_string(),
        dep_path: "openai@1.0.0".to_string(),
        integrity: Some(fake_sri('o')),
        declared_dependencies_known: true,
        ..Default::default()
    };
    for peer in ["ws", "zod"] {
        openai
            .peer_dependencies
            .insert(peer.to_string(), "^1.0.0".to_string());
        openai
            .dependencies
            .insert(peer.to_string(), "1.0.0".to_string());
    }
    openai
        .peer_dependencies_meta
        .insert("zod".to_string(), crate::PeerDepMeta { optional: true });
    openai
        .optional_dependencies
        .insert("zod".to_string(), "1.0.0".to_string());
    graph.packages.insert(openai.dep_path.clone(), openai);
    for (name, c) in [("ws", 'w'), ("zod", 'z')] {
        let pkg = LockedPackage {
            name: name.to_string(),
            version: "1.0.0".to_string(),
            dep_path: format!("{name}@1.0.0"),
            integrity: Some(fake_sri(c)),
            ..Default::default()
        };
        graph.packages.insert(pkg.dep_path.clone(), pkg);
    }
    let manifest = aube_manifest::PackageJson {
        name: Some("root".to_string()),
        dependencies: ["openai", "ws", "zod"]
            .into_iter()
            .map(|name| (name.to_string(), "1.0.0".to_string()))
            .collect(),
        ..Default::default()
    };

    let out = tempfile::NamedTempFile::new().unwrap();
    write(out.path(), &graph, &manifest).unwrap();
    let text = std::fs::read_to_string(out.path()).unwrap();
    let openai_line = text
        .lines()
        .find(|l| l.trim_start().starts_with("\"openai\": [\"openai@"))
        .expect("openai entry");
    assert!(
        openai_line.contains("\"peerDependencies\"")
            && !openai_line.contains("\"dependencies\"")
            && !openai_line.contains("\"optionalDependencies\""),
        "a resolved peer belongs in the peer declaration alone: {openai_line}"
    );
}

/// A genuine optional dependency that the package also declares as a peer
/// must survive Bun -> nub.lock -> Bun. The pnpm format keeps no declared
/// ranges, so the second write cannot tell it from a resolved optional
/// peer and has to keep it optional.
#[test]
fn optional_dependency_that_is_also_a_peer_survives_a_pnpm_round_trip() {
    let dir = tempfile::tempdir().unwrap();
    let bun_in = dir.path().join("in.lock");
    let content = r#"{
  "lockfileVersion": 1,
  "workspaces": {
    "": {
      "dependencies": { "consumer": "1.0.0" }
    }
  },
  "packages": {
    "consumer": ["consumer@1.0.0", "", { "optionalDependencies": { "fsevents": "2.3.3" }, "peerDependencies": { "fsevents": "^2.0.0" }, "optionalPeers": ["fsevents"] }, "SRI_C"],
    "fsevents": ["fsevents@2.3.3", "", { "os": "darwin" }, "SRI_F"]
  }
}"#
    .replace("SRI_C", &fake_sri('c'))
    .replace("SRI_F", &fake_sri('f'));
    std::fs::write(&bun_in, content).unwrap();
    let manifest = aube_manifest::PackageJson {
        name: Some("root".to_string()),
        dependencies: [("consumer".to_string(), "1.0.0".to_string())]
            .into_iter()
            .collect(),
        ..Default::default()
    };

    let pnpm_path = dir.path().join("pnpm-lock.yaml");
    crate::pnpm::write(&pnpm_path, &parse(&bun_in).unwrap(), &manifest).unwrap();
    let bun_out = dir.path().join("out.lock");
    write(
        &bun_out,
        &crate::pnpm::parse(&pnpm_path).unwrap(),
        &manifest,
    )
    .unwrap();

    let consumer = &parse(&bun_out).unwrap().packages["consumer@1.0.0"];
    assert!(
        consumer.optional_dependencies.contains_key("fsevents"),
        "fsevents must stay an optional dependency of consumer: {:?}",
        consumer.dependencies
    );
}

/// bun writes no edge for a peer; the reader rebuilds a required one by
/// the nesting walk node resolution would take from the package's
/// position, so a provider nothing depends on survives pruning. So does an
/// optional peer nothing else leads to, which bun installed for the package;
/// others are left to peer resolution.
#[test]
fn parse_rebuilds_peer_edges_from_placement() {
    let dir = tempfile::tempdir().unwrap();
    let lock = dir.path().join("bun.lock");
    let content = r#"{
  "lockfileVersion": 1,
  "configVersion": 1,
  "workspaces": {
    "": {
      "name": "root",
      "dependencies": { "maybe": "1.0.0", "parent": "1.0.0" },
    },
  },
  "packages": {
    "kept": ["kept@1.0.0", "", { "dependencies": { "below": "1.0.0" } }, "SRI_K"],

    "below": ["below@1.0.0", "", {}, "SRI_L"],

    "maybe": ["maybe@1.0.0", "", {}, "SRI_M"],

    "parent": ["parent@1.0.0", "", { "dependencies": { "consumer": "1.0.0" } }, "SRI_P"],

    "provider": ["provider@1.0.0", "", {}, "SRI_A"],

    "parent/consumer": ["consumer@1.0.0", "", { "peerDependencies": { "kept": "*", "maybe": "^1.0.0", "provider": "^2.0.0" }, "optionalPeers": ["kept", "maybe"] }, "SRI_C"],

    "parent/provider": ["provider@2.0.0", "", {}, "SRI_B"],
  }
}
"#
    .replace("SRI_K", &fake_sri('k'))
    .replace("SRI_L", &fake_sri('l'))
    .replace("SRI_M", &fake_sri('m'))
    .replace("SRI_P", &fake_sri('p'))
    .replace("SRI_A", &fake_sri('a'))
    .replace("SRI_C", &fake_sri('c'))
    .replace("SRI_B", &fake_sri('b'));
    std::fs::write(&lock, content).unwrap();

    let graph = parse(&lock).unwrap();
    assert_eq!(
        graph.packages["consumer@1.0.0"].dependencies,
        BTreeMap::from([
            ("kept".to_string(), "1.0.0".to_string()),
            ("provider".to_string(), "2.0.0".to_string()),
        ]),
        "a required peer binds to the nearest provider, an optional one if it is lost otherwise"
    );
    let manifest: aube_manifest::PackageJson = serde_json::from_str(
        r#"{ "name": "root", "dependencies": { "maybe": "1.0.0", "parent": "1.0.0" } }"#,
    )
    .unwrap();
    write(&lock, &graph, &manifest).unwrap();
    let written = std::fs::read_to_string(&lock).unwrap();
    for entry in [
        r#""kept": ["kept@1.0.0", "", { "dependencies": { "below": "1.0.0" } }"#,
        r#""below": ["below@1.0.0""#,
        r#""peerDependencies": { "kept": "*", "maybe": "^1.0.0", "provider": "^2.0.0" }, "optionalPeers": ["kept", "maybe"] }"#,
    ] {
        assert!(written.contains(entry), "{entry} in\n{written}");
    }
}

/// bun copies each package's manifest, as npm does, so an entry leaves out
/// what the resolver added: the peer a repair gave `repaired`, and its edge to
/// `x`. A peer named only in `peerDependenciesMeta` is listed as bun lists it,
/// with `*`.
#[test]
fn test_write_records_a_package_as_its_manifest_declares_it() {
    let node = |name: &str| LockedPackage {
        name: name.to_string(),
        version: "1.0.0".to_string(),
        integrity: Some(fake_sri(name.chars().next().unwrap())),
        dep_path: format!("{name}@1.0.0"),
        declared_dependencies_known: true,
        ..Default::default()
    };
    let optional_peer = |pkg: &mut LockedPackage, peer: &str| {
        pkg.peer_dependencies.insert(peer.into(), "*".into());
        pkg.peer_dependencies_meta
            .insert(peer.into(), crate::PeerDepMeta { optional: true });
    };
    let mut repaired = node("repaired");
    repaired.dependencies.insert("x".into(), "1.0.0".into());
    repaired
        .optional_dependencies
        .insert("x".into(), "1.0.0".into());
    optional_peer(&mut repaired, "supports-color");
    repaired.manifest_peers = Some(Default::default());
    let mut meta_only = node("meta-only");
    optional_peer(&mut meta_only, "debug");
    meta_only.manifest_peers = Some(Box::new(crate::ManifestPeers {
        peer_dependencies: BTreeMap::new(),
        peer_dependencies_meta: meta_only.peer_dependencies_meta.clone(),
    }));

    let mut graph = LockfileGraph::default();
    let names = ["repaired", "meta-only", "x"];
    for pkg in [repaired, meta_only, node("x")] {
        graph.packages.insert(pkg.dep_path.clone(), pkg);
    }
    graph.importers.insert(
        ".".to_string(),
        names
            .map(|name| DirectDep {
                name: name.to_string(),
                dep_path: format!("{name}@1.0.0"),
                dep_type: DepType::Production,
                specifier: Some("1.0.0".to_string()),
            })
            .into_iter()
            .collect(),
    );
    let manifest = aube_manifest::PackageJson {
        name: Some("app".to_string()),
        dependencies: names
            .map(|name| (name.to_string(), "1.0.0".to_string()))
            .into_iter()
            .collect(),
        ..Default::default()
    };

    let out = tempfile::NamedTempFile::new().unwrap();
    write(out.path(), &graph, &manifest).unwrap();
    let written = std::fs::read_to_string(out.path()).unwrap();
    let packages =
        &serde_json::from_str::<serde_json::Value>(&strip_jsonc(&written)).unwrap()["packages"];
    assert_eq!(packages["repaired"][2], serde_json::json!({}), "{written}");
    assert_eq!(
        packages["meta-only"][2],
        serde_json::json!({ "peerDependencies": { "debug": "*" }, "optionalPeers": ["debug"] }),
        "{written}"
    );
}

/// bun leaves the tarball slot empty for a package under npm's registry, so a
/// reader fetches it from the registry it is configured with, and keeps the URL
/// of any other, a host that only begins with npm's name included.
#[test]
fn test_write_empties_the_tarball_slot_under_npms_registry() {
    let urls = [
        ("npm", "https://registry.npmjs.org/npm/-/npm-1.0.0.tgz", ""),
        (
            "custom",
            "http://127.0.0.1:4873/custom/-/custom-1.0.0.tgz",
            "http://127.0.0.1:4873/custom/-/custom-1.0.0.tgz",
        ),
        (
            "lookalike",
            "https://registry.npmjs.org.example.com/lookalike/-/lookalike-1.0.0.tgz",
            "https://registry.npmjs.org.example.com/lookalike/-/lookalike-1.0.0.tgz",
        ),
    ];
    let mut graph = LockfileGraph::default();
    let mut direct = Vec::new();
    for (name, url, _) in urls {
        let pkg = LockedPackage {
            name: name.to_string(),
            version: "1.0.0".to_string(),
            integrity: Some(fake_sri('a')),
            dep_path: format!("{name}@1.0.0"),
            tarball_url: Some(url.to_string()),
            ..Default::default()
        };
        direct.push(DirectDep {
            name: name.to_string(),
            dep_path: pkg.dep_path.clone(),
            dep_type: DepType::Production,
            specifier: Some("1.0.0".to_string()),
        });
        graph.packages.insert(pkg.dep_path.clone(), pkg);
    }
    graph.importers.insert(".".to_string(), direct);
    let manifest = aube_manifest::PackageJson {
        name: Some("app".to_string()),
        dependencies: urls
            .iter()
            .map(|(name, _, _)| (name.to_string(), "1.0.0".to_string()))
            .collect(),
        ..Default::default()
    };

    let out = tempfile::NamedTempFile::new().unwrap();
    write(out.path(), &graph, &manifest).unwrap();
    let written = std::fs::read_to_string(out.path()).unwrap();
    let packages =
        &serde_json::from_str::<serde_json::Value>(&strip_jsonc(&written)).unwrap()["packages"];
    for (name, _, slot) in urls {
        assert_eq!(packages[name][1], slot, "{written}");
    }
}

/// A URL dependency keeps its URL in the ident, as bun writes it, under npm's
/// registry too: a registry-shaped entry would send a reader to the registry,
/// which need not have the package. A registry package's tarball slot is
/// unaffected.
#[test]
fn test_write_keeps_a_url_dependencys_url() {
    let npm_url = "https://registry.npmjs.org/chalk/-/chalk-5.3.0.tgz";
    let other_url = "http://127.0.0.1:4873/files/hook-1.0.0.tgz";
    let remote = |name: &str, alias_of: Option<&str>, url: &str| {
        let local = LocalSource::RemoteTarball(crate::RemoteTarballSource {
            url: url.to_string(),
            integrity: fake_sri('b'),
            git_hosted: false,
        });
        LockedPackage {
            name: name.to_string(),
            version: "1.0.0".to_string(),
            integrity: Some(fake_sri('b')),
            dep_path: local.dep_path(name),
            alias_of: alias_of.map(str::to_string),
            local_source: Some(local),
            ..Default::default()
        }
    };
    let packages = [
        remote("chalk", None, npm_url),
        remote("hook", None, other_url),
        remote("my-hook", Some("hook"), other_url),
        LockedPackage {
            name: "npm".to_string(),
            version: "1.0.0".to_string(),
            integrity: Some(fake_sri('a')),
            dep_path: "npm@1.0.0".to_string(),
            tarball_url: Some("https://registry.npmjs.org/npm/-/npm-1.0.0.tgz".to_string()),
            ..Default::default()
        },
    ];
    let specs = [npm_url, other_url, other_url, "1.0.0"];
    let mut graph = LockfileGraph::default();
    let mut direct = Vec::new();
    for (pkg, spec) in packages.iter().zip(specs) {
        direct.push(DirectDep {
            name: pkg.name.clone(),
            dep_path: pkg.dep_path.clone(),
            dep_type: DepType::Production,
            specifier: Some(spec.to_string()),
        });
        graph.packages.insert(pkg.dep_path.clone(), pkg.clone());
    }
    graph.importers.insert(".".to_string(), direct);
    let manifest = aube_manifest::PackageJson {
        name: Some("app".to_string()),
        dependencies: packages
            .iter()
            .zip(specs)
            .map(|(pkg, spec)| (pkg.name.clone(), spec.to_string()))
            .collect(),
        ..Default::default()
    };

    let out = tempfile::NamedTempFile::new().unwrap();
    write(out.path(), &graph, &manifest).unwrap();
    let written = std::fs::read_to_string(out.path()).unwrap();
    let entries =
        &serde_json::from_str::<serde_json::Value>(&strip_jsonc(&written)).unwrap()["packages"];
    let b = fake_sri('b');
    assert_eq!(
        entries["chalk"],
        serde_json::json!([format!("chalk@{npm_url}"), {}, b]),
        "{written}"
    );
    assert_eq!(
        entries["hook"],
        serde_json::json!([format!("hook@{other_url}"), {}, b]),
        "{written}"
    );
    assert_eq!(
        entries["my-hook"],
        serde_json::json!([format!("hook@{other_url}"), {}, b]),
        "{written}"
    );
    assert_eq!(entries["npm"][1], "", "{written}");

    let reread = parse(out.path()).unwrap();
    for (name, url) in [
        ("chalk", npm_url),
        ("hook", other_url),
        ("my-hook", other_url),
    ] {
        let pkg = reread
            .packages
            .values()
            .find(|pkg| pkg.name == name)
            .unwrap_or_else(|| panic!("{name} is not read back:\n{written}"));
        assert!(
            matches!(&pkg.local_source, Some(LocalSource::RemoteTarball(remote)) if remote.url == url),
            "{name} is read back as {:?}",
            pkg.local_source
        );
    }
}

/// bun flags `hasInstallScript` by its own rule, after the platform filters
/// and before `bin`: a registry package's flag, or any install or prepare
/// script of a package from elsewhere. A read takes it onto the typed field.
#[test]
fn test_write_flags_install_scripts_as_bun_does() {
    let tarball = LocalSource::Tarball("prep-1.0.0.tgz".into());
    let packages = [
        LockedPackage {
            name: "post".to_string(),
            version: "1.0.0".to_string(),
            integrity: Some(fake_sri('a')),
            dep_path: "post@1.0.0".to_string(),
            has_install_script: true,
            bin: BTreeMap::from([("post".to_string(), "cli.js".to_string())]),
            ..Default::default()
        },
        LockedPackage {
            name: "prep".to_string(),
            version: "1.0.0".to_string(),
            integrity: Some(fake_sri('b')),
            dep_path: tarball.dep_path("prep"),
            local_source: Some(tarball),
            has_prepare_script: true,
            ..Default::default()
        },
        LockedPackage {
            name: "plain".to_string(),
            version: "1.0.0".to_string(),
            integrity: Some(fake_sri('c')),
            dep_path: "plain@1.0.0".to_string(),
            ..Default::default()
        },
    ];
    let specs = ["1.0.0", "file:prep-1.0.0.tgz", "1.0.0"];
    let mut graph = LockfileGraph::default();
    let mut direct = Vec::new();
    for (pkg, spec) in packages.iter().zip(specs) {
        direct.push(DirectDep {
            name: pkg.name.clone(),
            dep_path: pkg.dep_path.clone(),
            dep_type: DepType::Production,
            specifier: Some(spec.to_string()),
        });
        graph.packages.insert(pkg.dep_path.clone(), pkg.clone());
    }
    graph.importers.insert(".".to_string(), direct);
    let manifest = aube_manifest::PackageJson {
        name: Some("app".to_string()),
        dependencies: packages
            .iter()
            .zip(specs)
            .map(|(pkg, spec)| (pkg.name.clone(), spec.to_string()))
            .collect(),
        ..Default::default()
    };

    let out = tempfile::NamedTempFile::new().unwrap();
    write(out.path(), &graph, &manifest).unwrap();
    let written = std::fs::read_to_string(out.path()).unwrap();
    let entries =
        &serde_json::from_str::<serde_json::Value>(&strip_jsonc(&written)).unwrap()["packages"];
    let meta_keys = |name: &str, slot: usize| -> Vec<String> {
        entries[name][slot]
            .as_object()
            .unwrap_or_else(|| panic!("{name} has no meta object:\n{written}"))
            .keys()
            .cloned()
            .collect()
    };
    assert_eq!(
        meta_keys("post", 2),
        ["hasInstallScript", "bin"],
        "{written}"
    );
    assert_eq!(meta_keys("prep", 1), ["hasInstallScript"], "{written}");
    assert!(meta_keys("plain", 2).is_empty(), "{written}");

    let reread = parse(out.path()).unwrap();
    for (name, flagged) in [("post", true), ("prep", true), ("plain", false)] {
        let pkg = reread
            .packages
            .values()
            .find(|pkg| pkg.name == name)
            .unwrap_or_else(|| panic!("{name} is not read back:\n{written}"));
        assert_eq!(pkg.has_install_script, flagged, "{name}: {pkg:?}");
        assert!(
            !pkg.extra_meta.contains_key("hasInstallScript"),
            "{name}: {pkg:?}"
        );
    }
}

/// Bun links an optional peer that names a project, a workspace's own or a package's. It
/// leaves any other to what else is installed.
#[test]
fn an_optional_peer_that_names_a_project_is_linked() {
    let content = r#"{
  "lockfileVersion": 1,
  "workspaces": {
    "": {
      "name": "root",
      "peerDependencies": { "core": "^1.0.0" },
      "optionalPeers": ["core"],
    },
    "packages/a": {
      "name": "a",
      "peerDependencies": { "core": "^1.0.0", "ms": "*" },
      "optionalPeers": ["core", "ms"],
    },
    "packages/b": {
      "name": "b",
      "dependencies": { "addon": "1.0.0", "ms": "2.0.0" },
    },
    "packages/c": {
      "name": "c",
      "devDependencies": { "core": "workspace:*" },
      "peerDependencies": { "core": "^1.0.0" },
      "optionalPeers": ["core"],
    },
    "packages/core": {
      "name": "core",
      "version": "2.0.0",
    },
  },
  "packages": {
    "a": ["a@workspace:packages/a"],

    "addon": ["addon@1.0.0", "", { "peerDependencies": { "core": "^1.0.0", "ms": "*" }, "optionalPeers": ["core", "ms"] }, "SRI_A"],

    "b": ["b@workspace:packages/b"],

    "c": ["c@workspace:packages/c"],

    "core": ["core@workspace:packages/core"],

    "ms": ["ms@2.0.0", "", {}, "SRI_M"],
  }
}
"#
    .replace("SRI_A", &fake_sri('a'))
    .replace("SRI_M", &fake_sri('m'));
    let file = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(file.path(), content).unwrap();
    let graph = parse(file.path()).unwrap();

    let links = |importer: &str| {
        let deps = graph.importers[importer].iter();
        let names = deps.map(|dep| (dep.name.as_str(), dep.specifier.as_deref().unwrap()));
        names.collect::<Vec<_>>()
    };
    assert_eq!(links("packages/a"), [("core", "^1.0.0")]);
    assert_eq!(links("packages/c"), [("core", "workspace:*")]);
    assert_eq!(links("."), []);
    let addon = &graph.packages["addon@1.0.0"].dependencies;
    assert_eq!(addon.keys().collect::<Vec<_>>(), ["core"]);
    let core = &graph.packages[&format!("core@{}", addon["core"])];
    assert_eq!(
        core.local_source,
        Some(LocalSource::Link("packages/core".into()))
    );
}
