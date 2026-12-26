//! An embedder whose `manifest_namespace` is `""` ("manifest root") writes
//! map settings (`allowScripts`, `patchedDependencies`, …) as **top-level**
//! `package.json` keys — never nested under a namespace object, and never
//! under a foreign brand's key (`pnpm`).
//!
//! Lives in its own integration-test binary (= its own process) because the
//! active identity is once-per-process: the in-crate unit tests run under the
//! default `aube` identity (`manifest_namespace="aube"`) and can't flip it.
//!
//! This mirrors nub's profile (`manifest_namespace=""`, `compatible_names=
//! ["pnpm"]`), whose own migration writer emits these settings at the manifest
//! root and whose read side gates the `pnpm` namespace off — so a nested
//! `pnpm.*` write would be orphaned.

use aube_manifest::{
    AllowBuildRaw, PackageJson,
    workspace::{
        WorkspaceConfig, edit_setting_map, extend_pnpm_setting, load_both, set_allow_builds,
    },
};
use aube_util::Embedder;

static ROOT_TOOL: Embedder = Embedder {
    name: "roottool",
    display_name: "roottool",
    vendor: None,
    version: "1.0.0",
    user_agent: "roottool/1.0.0",
    self_names: &["roottool"],
    compatible_names: &["pnpm"],
    lockfile_basename: "roottool-lock.yaml",
    lockfile_legacy_basenames: &[],
    workspace_yaml: None,
    manifest_namespace: "",
    env_prefix: None,
    config_env_prefix: None,
    diag_env_prefix: None,
    cache_namespace: "roottool",
    data_namespace: "roottool",
    virtual_store_subdir: "virtual-store",
    managed_config_system_dir: Some("roottool"),
    config_namespace: Some("roottool"),
    canonical_lockfile_always_wins: true,
    runtime_switching: true,
    self_engines_check: true,
    self_update_enabled: true,
    warm_store_verify: true,
    no_churn_lockfile_write: false,
    read_branded_settings_env: true,
    gvs_incompatible_warning: true,
    gvs_over_default_hoist: false,
    cpu_budget: None,
    run_child: None,
    tty_progress: false,
    rich_update_picker: false,
    strict_unsupported_source: false,
    trust_policy_ignore_after_default: None,
    extra_settings_fingerprint: None,
    unsupported_settings: &[],
};

fn read_manifest(dir: &std::path::Path) -> serde_json::Value {
    let raw = std::fs::read_to_string(dir.join("package.json")).unwrap();
    serde_json::from_str(&raw).unwrap()
}

/// Own binary, own process — but that isolates these tests from other binaries,
/// not from cargo's parallel runner inside this one, and the surface they drive
/// is a process-global. Each test here wants a DIFFERENT combination of
/// `read_branded_pnpm_config` / `read_manifest_root_config`, and one of them
/// deliberately walks all three, so concurrent tests read a sibling's surface:
/// a pnpm-surface write lands at the manifest root instead. Acquiring this
/// serializes them and restores the surface on drop, which also keeps a panic
/// mid-body from leaking a surface into whatever runs next.
struct SurfaceGuard {
    _lock: std::sync::MutexGuard<'static, ()>,
    before: std::sync::Arc<aube_util::EngineContext>,
}

impl SurfaceGuard {
    fn acquire() -> Self {
        static LOCK: std::sync::OnceLock<std::sync::Mutex<()>> = std::sync::OnceLock::new();
        let lock = match LOCK.get_or_init(|| std::sync::Mutex::new(())).lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        Self {
            _lock: lock,
            before: aube_util::engine_context(),
        }
    }
}

impl Drop for SurfaceGuard {
    fn drop(&mut self) {
        aube_util::set_engine_context(self.before.clone());
    }
}

/// A map setting written under a `manifest_namespace=""` embedder lands at the
/// manifest root, an existing root-level entry round-trips (merge), and neither
/// a `""` key nor a foreign `pnpm` namespace is created — even when `pnpm` is
/// already declared in the manifest.
#[test]
fn root_embedder_writes_map_settings_at_manifest_root() {
    let _surface = SurfaceGuard::acquire();
    aube_util::set_embedder(&ROOT_TOOL);

    let tmp = tempfile::tempdir().unwrap();
    // Pre-existing `pnpm` object present (the case that must NOT divert the
    // write into `pnpm`), plus a prior root-level `allowScripts` entry that
    // must survive the merge.
    std::fs::write(
        tmp.path().join("package.json"),
        "{\n  \"name\": \"x\",\n  \"pnpm\": {},\n  \"allowScripts\": { \"old\": true }\n}\n",
    )
    .unwrap();

    edit_setting_map(tmp.path(), "allowScripts", |m| {
        m.insert("esbuild".to_string(), serde_json::Value::Bool(true));
    })
    .unwrap();

    let value = read_manifest(tmp.path());
    let obj = value.as_object().unwrap();

    // Lands at the manifest ROOT as a top-level map key.
    assert_eq!(
        obj["allowScripts"]["esbuild"],
        serde_json::Value::Bool(true),
        "new entry must land at top-level allowScripts, got: {obj:#?}"
    );
    // The pre-existing root-level entry round-trips via the merge.
    assert_eq!(
        obj["allowScripts"]["old"],
        serde_json::Value::Bool(true),
        "existing root-level entry must survive the write"
    );
    // Never an empty-string namespace key.
    assert!(
        !obj.contains_key(""),
        "must never write an empty-string namespace key, got: {obj:#?}"
    );
    // Never nested under the foreign `pnpm` brand.
    assert!(
        obj.get("pnpm")
            .and_then(|p| p.get("allowScripts"))
            .is_none(),
        "must never nest the setting under the pnpm namespace, got: {obj:#?}"
    );
}

#[test]
fn root_embedder_reads_neutral_top_level_allow_scripts_on_every_surface() {
    let _surface = SurfaceGuard::acquire();
    aube_util::set_embedder(&ROOT_TOOL);

    let manifest = PackageJson::parse(
        std::path::Path::new("package.json"),
        r#"{
            "name": "x",
            "allowScripts": {
                "esbuild": true,
                "sharp": false
            },
            "pnpm": {
                "allowBuilds": {
                    "left-pad": true
                }
            }
        }"#
        .to_string(),
    )
    .unwrap();

    // A non-pnpm incumbent under a manifest-root embedder: the pnpm namespace
    // is gated off, but the top-level `allowScripts` is the embedder's own
    // un-branded key and is read on EVERY surface — so `approve-builds` heals
    // here (the npm/bun/yarn incumbent case). The pnpm-branded `left-pad` entry
    // is NOT read on this surface.
    aube_util::update_engine_context(|ctx| {
        ctx.read_branded_pnpm_config = false;
        ctx.read_manifest_root_config = false;
    });
    let compat = manifest.pnpm_allow_builds();
    assert!(matches!(
        compat.get("esbuild"),
        Some(AllowBuildRaw::Bool(true))
    ));
    assert!(matches!(
        compat.get("sharp"),
        Some(AllowBuildRaw::Bool(false))
    ));
    assert!(
        !compat.contains_key("left-pad"),
        "the pnpm-branded entry must not be read on a non-pnpm surface"
    );

    // Pnpm/fresh mode reads the pnpm-branded config; the neutral top-level key
    // is also read (it's the embedder's own un-branded key).
    aube_util::update_engine_context(|ctx| {
        ctx.read_branded_pnpm_config = true;
        ctx.read_manifest_root_config = false;
    });
    let pnpm = manifest.pnpm_allow_builds();
    assert!(matches!(
        pnpm.get("left-pad"),
        Some(AllowBuildRaw::Bool(true))
    ));
    assert!(matches!(
        pnpm.get("esbuild"),
        Some(AllowBuildRaw::Bool(true))
    ));

    // NubIdentity-style mode gates pnpm off and reads root `allowScripts` as the
    // native config surface produced by `pm use nub`.
    aube_util::update_engine_context(|ctx| {
        ctx.read_branded_pnpm_config = false;
        ctx.read_manifest_root_config = true;
    });
    let root = manifest.pnpm_allow_builds();
    assert!(matches!(
        root.get("esbuild"),
        Some(AllowBuildRaw::Bool(true))
    ));
    assert!(matches!(
        root.get("sharp"),
        Some(AllowBuildRaw::Bool(false))
    ));
    assert!(!root.contains_key("left-pad"));
}

/// npm reads `name`, `name@` and `name@*` in `allowScripts` as one name, and a `false` for it
/// wins. It also wins over the other field of the same manifest.
#[test]
fn a_denied_build_stays_denied_beside_an_approval_of_the_same_package() {
    let _surface = SurfaceGuard::acquire();
    aube_util::set_embedder(&ROOT_TOOL);
    aube_util::update_engine_context(|ctx| ctx.read_branded_pnpm_config = true);

    for (fields, name, answer) in [
        (
            r#""allowScripts": {"sharp": false, "sharp@*": true}"#,
            "sharp",
            false,
        ),
        (
            r#""allowScripts": {"sharp@*": true, "sharp": false}"#,
            "sharp",
            false,
        ),
        (
            r#""allowScripts": {"sharp@*": false, "sharp": true}"#,
            "sharp",
            false,
        ),
        (
            r#""allowScripts": {"@acme/a@": false, "@acme/a@*": true}"#,
            "@acme/a",
            false,
        ),
        (
            r#""allowScripts": {"sharp": true, "sharp@*": true}"#,
            "sharp",
            true,
        ),
        (
            r#""pnpm": {"allowBuilds": {"sharp": false}}, "allowScripts": {"sharp@*": true}"#,
            "sharp",
            false,
        ),
        (
            r#""pnpm": {"allowBuilds": {"sharp": true}}, "allowScripts": {"sharp": false}"#,
            "sharp",
            false,
        ),
    ] {
        let path = std::path::Path::new("package.json");
        let manifest = PackageJson::parse(path, format!("{{{fields}}}")).unwrap();
        let builds = manifest.pnpm_allow_builds();
        let expected = [(name.to_string(), AllowBuildRaw::Bool(answer))];
        assert!(builds.into_iter().eq(expected), "{fields}");
    }

    // pnpm's placeholder waits for a decision, so it isn't an approval, and no denial either.
    let undecided = AllowBuildRaw::Other("set this to true or false".into());
    for (first, second, answer) in [
        (AllowBuildRaw::Bool(true), undecided.clone(), &undecided),
        (undecided.clone(), AllowBuildRaw::Bool(true), &undecided),
        (
            undecided.clone(),
            AllowBuildRaw::Bool(false),
            &AllowBuildRaw::Bool(false),
        ),
        (
            AllowBuildRaw::Bool(false),
            undecided.clone(),
            &AllowBuildRaw::Bool(false),
        ),
    ] {
        let case = format!("{first:?}, {second:?}");
        let mut builds = std::collections::BTreeMap::new();
        for entry in [first, second] {
            aube_manifest::add_build_answer(&mut builds, "sharp".into(), entry);
        }
        assert_eq!(builds.get("sharp"), Some(answer), "{case}");
    }
}

/// The approve-builds heal path (pnpm-compat/fresh surface, no workspace
/// yaml on disk): under a manifest-root embedder with `read_branded_pnpm_config`
/// on and `read_manifest_root_config` off — the common case — an *approval*
/// (`allow=true`) lands in the nested `package.json#pnpm.onlyBuiltDependencies`
/// array (pnpm's canonical allowlist, which the read side and real pnpm 10.x
/// both honor) WITHOUT creating a `pnpm-workspace.yaml`. Round-trips through the
/// read side to prove the write is visible.
#[test]
fn set_allow_builds_writes_pnpm_only_built_deps_on_pnpm_surface_no_yaml() {
    let _surface = SurfaceGuard::acquire();
    aube_util::set_embedder(&ROOT_TOOL);
    aube_util::update_engine_context(|ctx| {
        ctx.read_branded_pnpm_config = true;
        ctx.read_manifest_root_config = false;
    });

    let tmp = tempfile::tempdir().unwrap();
    std::fs::write(
        tmp.path().join("package.json"),
        "{\n  \"name\": \"x\",\n  \"dependencies\": { \"core-js\": \"3.37.1\" }\n}\n",
    )
    .unwrap();

    let written = set_allow_builds(tmp.path(), &["core-js".to_string()], true).unwrap();

    // Lands in package.json — not a freshly-created workspace yaml.
    assert_eq!(
        written.file_name().and_then(|n| n.to_str()),
        Some("package.json"),
        "approval on the pnpm-compat surface (no yaml) must write package.json, got: {written:?}"
    );
    assert!(
        !tmp.path().join("pnpm-workspace.yaml").exists(),
        "must not create a pnpm-workspace.yaml where none existed"
    );
    // Nested under `pnpm.onlyBuiltDependencies`, not the unread top-level key.
    let manifest = read_manifest(tmp.path());
    assert!(
        manifest.get("allowScripts").is_none(),
        "must not write an unread top-level allowScripts key, got: {manifest:#?}"
    );
    assert_eq!(
        manifest["pnpm"]["onlyBuiltDependencies"],
        serde_json::json!(["core-js"]),
        "approval must land in pnpm.onlyBuiltDependencies, got: {manifest:#?}"
    );

    // The write round-trips through the read side on this surface.
    let parsed = PackageJson::parse(
        &tmp.path().join("package.json"),
        std::fs::read_to_string(tmp.path().join("package.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(
        parsed.pnpm_only_built_dependencies(),
        vec!["core-js".to_string()],
        "read side must see the approval on the pnpm-compat surface"
    );
}

/// An *existing* `pnpm-workspace.yaml` still wins on the pnpm-compat surface:
/// the approval appends there (keeping all workspace config in one place)
/// rather than splitting it into `package.json`.
#[test]
fn set_allow_builds_appends_existing_yaml_on_pnpm_surface() {
    let _surface = SurfaceGuard::acquire();
    aube_util::set_embedder(&ROOT_TOOL);
    aube_util::update_engine_context(|ctx| {
        ctx.read_branded_pnpm_config = true;
        ctx.read_manifest_root_config = false;
    });

    let tmp = tempfile::tempdir().unwrap();
    std::fs::write(tmp.path().join("package.json"), "{\n  \"name\": \"x\"\n}\n").unwrap();
    std::fs::write(
        tmp.path().join("pnpm-workspace.yaml"),
        "packages:\n  - 'pkg/*'\n",
    )
    .unwrap();

    let written = set_allow_builds(tmp.path(), &["core-js".to_string()], true).unwrap();

    assert_eq!(
        written.file_name().and_then(|n| n.to_str()),
        Some("pnpm-workspace.yaml"),
        "an existing workspace yaml must be the write target, got: {written:?}"
    );
    let yaml = std::fs::read_to_string(tmp.path().join("pnpm-workspace.yaml")).unwrap();
    assert!(
        yaml.contains("allowBuilds:") && yaml.contains("core-js") && yaml.contains("pkg/*"),
        "existing yaml must gain the approval and keep its prior content, got:\n{yaml}"
    );
    let manifest = read_manifest(tmp.path());
    assert!(
        manifest.get("pnpm").is_none(),
        "must not also write package.json when a yaml exists, got: {manifest:#?}"
    );
}

/// pnpm 10 read approvals from the list alone until 10.26, and from the yaml since 10.5.
#[test]
fn an_approval_goes_where_the_projects_pnpm_10_reads_it() {
    let _surface = SurfaceGuard::acquire();
    aube_util::set_embedder(&ROOT_TOOL);
    let packages = "packages:\n  - 'pkg/*'\n";
    let map = "allowBuilds:\n  core-js: true\n";
    let list = "onlyBuiltDependencies:\n  - core-js\n";
    let listed = "onlyBuiltDependencies:\n  - esbuild\n";
    let both = "onlyBuiltDependencies:\n  - esbuild\n  - core-js\n";
    let in_manifest = r#"{"pnpm":{"onlyBuiltDependencies":["esbuild"]}}"#;
    for (pnpm, manifest, yaml, new_yaml, new_list) in [
        ("9.15.9", "{}", "", map, None),
        ("10.4.1", "{}", "", "", Some(vec!["core-js"])),
        ("10.5.0", "{}", "", list, None),
        ("10.25.0", "{}", listed, both, None),
        (
            "10.25.0",
            in_manifest,
            "",
            "",
            Some(vec!["esbuild", "core-js"]),
        ),
        ("10.26.0", "{}", "", map, None),
        ("^10.0.0", "{}", "", map, None),
    ] {
        aube_util::update_engine_context(|ctx| {
            ctx.read_branded_pnpm_config = true;
            ctx.read_manifest_root_config = false;
            ctx.declared_pnpm = aube_semver::Range::parse(pnpm);
        });
        let tmp = tempfile::tempdir().unwrap();
        let workspace = tmp.path().join("pnpm-workspace.yaml");
        std::fs::write(tmp.path().join("package.json"), manifest).unwrap();
        std::fs::write(&workspace, format!("{packages}{yaml}")).unwrap();
        // Nub goes by the map's `false` and this pnpm by the list, so each decision
        // takes back the one before.
        for allow in [true, true, false, true] {
            set_allow_builds(tmp.path(), &["core-js".to_string()], allow).unwrap();
            let yaml = std::fs::read_to_string(&workspace).unwrap();
            let approved = &read_manifest(tmp.path())["pnpm"]["onlyBuiltDependencies"];
            if allow {
                assert_eq!(yaml, format!("{packages}{new_yaml}"), "pnpm {pnpm}");
                assert_eq!(*approved, serde_json::json!(new_list), "pnpm {pnpm}");
            } else {
                assert!(yaml.contains("  core-js: false\n"), "pnpm {pnpm}: {yaml}");
                let listed = format!("{yaml}{approved}").matches("core-js").count();
                assert_eq!(listed, 1, "pnpm {pnpm}: {yaml}{approved}");
            }
        }
        set_allow_builds(tmp.path(), &["sharp".to_string()], false).unwrap();
        let denied = WorkspaceConfig::load(tmp.path()).unwrap();
        let denied = denied.allow_builds_raw();
        let refusal = denied.get("sharp");
        assert!(
            matches!(refusal, Some(AllowBuildRaw::Bool(false))),
            "pnpm {pnpm}: {denied:?}"
        );
    }
}

#[test]
fn a_denial_takes_each_approved_version_off_the_list() {
    let _surface = SurfaceGuard::acquire();
    aube_util::set_embedder(&ROOT_TOOL);
    aube_util::update_engine_context(|ctx| {
        ctx.read_branded_pnpm_config = true;
        ctx.read_manifest_root_config = false;
        ctx.declared_pnpm = aube_semver::Range::parse("10.25.0");
    });
    let tmp = tempfile::tempdir().unwrap();
    let list = r#"{"pnpm":{"onlyBuiltDependencies":["core-js@3.38.0","core-js-pure"]}}"#;
    std::fs::write(tmp.path().join("package.json"), list).unwrap();
    let workspace = tmp.path().join("pnpm-workspace.yaml");
    std::fs::write(
        &workspace,
        "onlyBuiltDependencies:\n  - core-js@3.38.0 || 3.39.0\n",
    )
    .unwrap();

    set_allow_builds(tmp.path(), &["core-js".to_string()], false).unwrap();

    let approved = &read_manifest(tmp.path())["pnpm"]["onlyBuiltDependencies"];
    assert_eq!(*approved, serde_json::json!(["core-js-pure"]));
    let yaml = std::fs::read_to_string(&workspace).unwrap();
    assert_eq!(yaml, "allowBuilds:\n  core-js: false\n");
}

/// A denial (`allow=false`) on the pnpm-compat surface with no yaml lands in
/// the nested `pnpm.allowBuilds` map (the array allowlist can't carry a
/// `false`), again without creating a workspace yaml.
#[test]
fn set_allow_builds_writes_pnpm_allow_builds_map_for_denial_no_yaml() {
    let _surface = SurfaceGuard::acquire();
    aube_util::set_embedder(&ROOT_TOOL);
    aube_util::update_engine_context(|ctx| {
        ctx.read_branded_pnpm_config = true;
        ctx.read_manifest_root_config = false;
    });

    let tmp = tempfile::tempdir().unwrap();
    std::fs::write(tmp.path().join("package.json"), "{\n  \"name\": \"x\"\n}\n").unwrap();

    let written = set_allow_builds(tmp.path(), &["esbuild".to_string()], false).unwrap();

    assert_eq!(
        written.file_name().and_then(|n| n.to_str()),
        Some("package.json")
    );
    assert!(!tmp.path().join("pnpm-workspace.yaml").exists());
    let manifest = read_manifest(tmp.path());
    assert_eq!(
        manifest["pnpm"]["allowBuilds"]["esbuild"],
        serde_json::Value::Bool(false),
        "denial must land in pnpm.allowBuilds as false, got: {manifest:#?}"
    );
    let parsed = PackageJson::parse(
        &tmp.path().join("package.json"),
        std::fs::read_to_string(tmp.path().join("package.json")).unwrap(),
    )
    .unwrap();
    assert!(
        matches!(
            parsed.pnpm_allow_builds().get("esbuild"),
            Some(AllowBuildRaw::Bool(false))
        ),
        "read side must see the denial on the pnpm-compat surface"
    );
}

/// pnpm 11 and later read no settings from `package.json`, so an approval
/// creates the workspace yaml. Which builds an older version approved or turned
/// down in `package.json` still counts, and nothing else there does.
#[test]
fn a_pnpm_that_ignores_package_json_gets_the_workspace_yaml() {
    let _surface = SurfaceGuard::acquire();
    aube_util::set_embedder(&ROOT_TOOL);
    aube_util::update_engine_context(|ctx| {
        ctx.read_branded_pnpm_config = true;
        ctx.read_manifest_root_config = false;
        ctx.pnpm_reads_manifest = false;
    });

    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("package.json");
    let manifest = r#"{
        "name": "x",
        "pnpm": {
            "onlyBuiltDependencies": ["old"],
            "neverBuiltDependencies": ["refused"],
            "patchedDependencies": {"a@1.0.0": "patches/a.patch"}
        }
    }"#;
    std::fs::write(&path, manifest).unwrap();

    let written = set_allow_builds(tmp.path(), &["core-js".to_string()], true).unwrap();
    assert_eq!(written, tmp.path().join("pnpm-workspace.yaml"));
    let yaml = std::fs::read_to_string(&written).unwrap();
    assert!(yaml.contains("core-js: true"), "{yaml}");
    assert_eq!(std::fs::read_to_string(&path).unwrap(), manifest);

    let parsed = PackageJson::parse(&path, manifest.to_string()).unwrap();
    assert_eq!(parsed.pnpm_only_built_dependencies(), ["old"]);
    assert_eq!(parsed.pnpm_never_built_dependencies(), ["refused"]);
    assert!(parsed.pnpm_patched_dependencies().is_empty());
}

/// Before 11 pnpm reads settings from `package.json`, and from 10.5 on from the
/// workspace yaml too, where a setting `package.json` gives is replaced as a
/// whole. A new entry goes where that pnpm finds it. The lists of builds count in
/// both files under every pnpm, and so does a setting that no pnpm has in the yaml.
#[test]
fn a_setting_is_read_and_written_where_the_pnpm_looks() {
    let _surface = SurfaceGuard::acquire();
    aube_util::set_embedder(&ROOT_TOOL);
    let yaml = "packages: ['.']\noverrides:\n  a: 1.0.0\npatchedDependencies:\n  a: a.patch\nonlyBuiltDependencies: [a]\nlinkConcurrency: 4\n";
    let given = r#"{"pnpm":{"overrides":{"b":"1.0.0"},"onlyBuiltDependencies":["b"]}}"#;
    let project = |pnpm: Option<&str>, manifest: &str| {
        aube_util::update_engine_context(|ctx| {
            ctx.read_branded_pnpm_config = true;
            ctx.read_manifest_root_config = false;
            ctx.declared_pnpm = pnpm.and_then(aube_semver::Range::parse);
            ctx.pnpm_reads_manifest = pnpm != Some("11.0.0");
        });
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("package.json"), manifest).unwrap();
        std::fs::write(dir.path().join("pnpm-workspace.yaml"), yaml).unwrap();
        dir
    };

    for (pnpm, manifest, overrides, patches) in [
        (Some("9.15.9"), "{}", false, false),
        (Some("10.5.0"), "{}", false, true),
        (Some("10.5.1"), "{}", true, true),
        (Some("^9.0.0"), "{}", false, false),
        (Some("^10.0.0"), "{}", true, true),
        (None, "{}", true, true),
        (None, given, false, true),
        (None, r#"{"resolutions":{"b":"1.0.0"}}"#, false, true),
        (None, r#"{"pnpm":{"overrides":{}}}"#, true, true),
        (Some("11.0.0"), given, true, true),
    ] {
        let dir = project(pnpm, manifest);
        let alone = WorkspaceConfig::load(dir.path()).unwrap();
        let (typed, raw) = load_both(dir.path()).unwrap();
        for read in [
            (
                !typed.overrides.is_empty(),
                typed.patched_dependencies.len(),
            ),
            (
                !alone.overrides.is_empty(),
                alone.patched_dependencies.len(),
            ),
            (
                raw.contains_key("overrides"),
                raw.contains_key("patchedDependencies").into(),
            ),
        ] {
            assert_eq!(read, (overrides, patches.into()), "{pnpm:?} {manifest}");
        }
        assert!(raw.contains_key("onlyBuiltDependencies"));
        assert!(raw.contains_key("linkConcurrency"));
        assert_eq!(typed.packages, ["."]);
    }

    let entry = || [("c", "1.0.0".into())];
    let rules = "peerDependencyRules";
    for (pnpm, manifest, name, field) in [
        (Some("9.15.9"), "{}", rules, "pnpm.peerDependencyRules"),
        (Some("9.15.9"), "{}", "overrides", "pnpm.overrides"),
        (Some("10.5.0"), "{}", rules, rules),
        (Some("10.5.0"), "{}", "overrides", "pnpm.overrides"),
        (None, "{}", "overrides", "overrides"),
        (None, given, "overrides", "pnpm.overrides"),
        (Some("11.0.0"), given, "overrides", "overrides"),
    ] {
        let dir = project(pnpm, manifest);
        let (_, written) = extend_pnpm_setting(dir.path(), name, entry()).unwrap();
        assert_eq!(written, field, "{pnpm:?} {manifest} {name}");
    }

    // A workspace root can do without a `package.json`.
    let dir = project(None, given);
    std::fs::remove_file(dir.path().join("package.json")).unwrap();
    let (_, written) = extend_pnpm_setting(dir.path(), rules, entry()).unwrap();
    assert_eq!(written, rules);

    let dir = project(None, given);
    std::fs::remove_file(dir.path().join("pnpm-workspace.yaml")).unwrap();
    extend_pnpm_setting(dir.path(), "overrides", entry()).unwrap();
    let manifest = read_manifest(dir.path());
    assert_eq!(
        manifest["pnpm"]["overrides"],
        serde_json::json!({ "b": "1.0.0", "c": "1.0.0" })
    );
    assert_eq!(manifest.get("overrides"), None);
}

/// `approve-builds` HEALS on the NonPnpmCompat (npm/bun/yarn incumbent)
/// surface: with both gates off, `set_allow_builds` writes the top-level
/// `package.json#allowScripts` key, and the read side now consults that neutral,
/// un-branded key on every surface — so the approval takes effect and the next
/// install runs the script. (Previously a documented no-op; the gap is closed.)
/// Under an npm incumbent it is also npm 12's own field, so one approval serves
/// both tools.
#[test]
fn set_allow_builds_heals_on_non_pnpm_compat_surface() {
    let _surface = SurfaceGuard::acquire();
    aube_util::set_embedder(&ROOT_TOOL);
    // npm/bun/yarn incumbent: the pnpm namespace is gated off and this is not
    // nub identity, but the neutral top-level key is still read.
    aube_util::update_engine_context(|ctx| {
        ctx.read_branded_pnpm_config = false;
        ctx.read_manifest_root_config = false;
    });

    let tmp = tempfile::tempdir().unwrap();
    std::fs::write(tmp.path().join("package.json"), "{\n  \"name\": \"x\"\n}\n").unwrap();

    let written = set_allow_builds(tmp.path(), &["core-js".to_string()], true).unwrap();
    assert_eq!(
        written.file_name().and_then(|n| n.to_str()),
        Some("package.json"),
        "approval lands in package.json, not a fresh pnpm-workspace.yaml, got: {written:?}"
    );
    assert!(
        !tmp.path().join("pnpm-workspace.yaml").exists(),
        "must not create a pnpm-workspace.yaml on a non-pnpm surface"
    );

    // The approval is written at the top level…
    let manifest = read_manifest(tmp.path());
    assert_eq!(
        manifest["allowScripts"]["core-js"],
        serde_json::Value::Bool(true)
    );
    // …and the read side on this surface now honors it: the approval takes
    // effect, so the next install runs the dep's lifecycle script.
    let parsed = PackageJson::parse(
        &tmp.path().join("package.json"),
        std::fs::read_to_string(tmp.path().join("package.json")).unwrap(),
    )
    .unwrap();
    assert!(
        matches!(
            parsed.pnpm_allow_builds().get("core-js"),
            Some(AllowBuildRaw::Bool(true))
        ),
        "approve-builds must heal on a non-pnpm-compat surface — the top-level \
         write is read back here. got: {:#?}",
        parsed.pnpm_allow_builds()
    );
}

/// Under nub identity (`read_manifest_root_config` on, pnpm surface off), the
/// reader DOES read the top-level key, so `set_allow_builds` writes it there —
/// no spurious pnpm-workspace.yaml emitted (which would be a brand leak on the
/// nub-identity surface).
#[test]
fn set_allow_builds_writes_root_key_under_nub_identity() {
    let _surface = SurfaceGuard::acquire();
    aube_util::set_embedder(&ROOT_TOOL);
    aube_util::update_engine_context(|ctx| {
        ctx.read_branded_pnpm_config = false;
        ctx.read_manifest_root_config = true;
    });

    let tmp = tempfile::tempdir().unwrap();
    std::fs::write(tmp.path().join("package.json"), "{\n  \"name\": \"x\"\n}\n").unwrap();

    let written = set_allow_builds(tmp.path(), &["core-js".to_string()], true).unwrap();

    assert_eq!(
        written.file_name().and_then(|n| n.to_str()),
        Some("package.json"),
        "nub identity reads the top-level key, so it must write package.json, got: {written:?}"
    );
    assert!(
        !tmp.path().join("pnpm-workspace.yaml").exists(),
        "must not emit a pnpm-workspace.yaml under nub identity"
    );
    let manifest = read_manifest(tmp.path());
    assert_eq!(
        manifest["allowScripts"]["core-js"],
        serde_json::Value::Bool(true),
        "approval must land in the top-level allowScripts the nub-identity reader consults"
    );
}
