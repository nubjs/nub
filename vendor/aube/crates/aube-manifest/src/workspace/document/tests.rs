use super::super::{WorkspaceConfig, edit_workspace_yaml, load_raw, read_workspace_yaml};
use super::*;

fn workspace(files: &[(&str, &str)]) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    for (name, text) in files {
        let path = dir.path().join(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }
    dir
}

fn settings(dir: &tempfile::TempDir) -> Mapping {
    read_workspace_yaml(&dir.path().join("pnpm-workspace.yaml")).unwrap()
}

fn yaml(text: &str) -> Value {
    yaml_serde::from_str(text).unwrap()
}

#[test]
fn a_new_shape_reads_as_the_settings_it_stands_for() {
    for (written, meant) in [
        (
            "catalog: { mode: strict, unused: prune, defaultSaveTarget: x, entries: { a: ^1.0.0 } }",
            "{ catalog: { a: ^1.0.0 }, catalogMode: strict, catalogPrune: true, saveCatalogName: x }",
        ),
        (
            "overrides: { unused: ignore, rules: { a: 1.0.0 } }",
            "{ overrides: { a: 1.0.0 } }",
        ),
        (
            "patchedDependencies: { unused: ignore, rules: { a: { path: a.patch, fixes: [x] } } }",
            "{ patchedDependencies: { a: a.patch }, allowUnusedPatches: true }",
        ),
        // `permissions` decides where both do.
        (
            "{ allowBuilds: { a: true, b: true }, permissions: { a: { build: false }, c: { skills: true } } }",
            "{ allowBuilds: { a: false, b: true }, permissions: { a: { build: false }, c: { skills: true } } }",
        ),
        (
            "permissions: { rules: { a: { build: true } } }",
            "{ permissions: { a: { build: true } }, allowBuilds: { a: true } }",
        ),
        // Not a decision yet, and in pnpm not a pattern.
        (
            "{ allowBuilds: { a: true }, permissions: { a: { build: decide }, 'b*': { build: true } } }",
            "{ allowBuilds: { a: true }, permissions: { a: { build: decide }, 'b*': { build: true } } }",
        ),
        // YAML's merge keys hide no decision.
        (
            "{ permissions: { a: &deny { build: false }, b: { <<: *deny } } }",
            "{ permissions: { a: { build: false }, b: { build: false } }, allowBuilds: { a: false, b: false } }",
        ),
        // A package can have one of those names.
        (
            "catalog: { entries: ^1.0.0 }",
            "{ catalog: { entries: ^1.0.0 } }",
        ),
        (
            "permissions: { rules: { build: true } }",
            "{ permissions: { rules: { build: true } }, allowBuilds: { rules: true } }",
        ),
    ] {
        let dir = workspace(&[("pnpm-workspace.yaml", written)]);
        assert_eq!(Value::Mapping(settings(&dir)), yaml(meant), "{written}");
    }
}

#[test]
fn included_files_read_as_one_with_the_workspace_yaml() {
    let dir = workspace(&[
        (
            "pnpm-workspace.yaml",
            "include:\n  ./conf/a.yaml: [catalogs.x, overrides]\n  ./conf/b.yaml: '*'\n  '@acme/config': [audit]\ncatalogs:\n  y: { a: 1.0.0 }\n",
        ),
        (
            "conf/a.yaml",
            "catalogs:\n  x: { a: ^1.0.0, b: link:../b, c: ./c }\noverrides: { d: 'workspace:../d' }\n",
        ),
        (
            "conf/b.yaml",
            "packages: ['../packages/*', '!./skip']\nstoreDir: ~/store\nscriptShell: ../shell.sh\npatchedDependencies: { a: ../patches/a.patch, b: b.patch }\n",
        ),
    ]);
    let mut settings = settings(&dir);
    settings.shift_remove("include");
    assert_eq!(
        Value::Mapping(settings),
        yaml(
            "catalogs:
  y: { a: 1.0.0 }
  x: { a: ^1.0.0, b: link:b, c: ./conf/c }
overrides: { d: 'workspace:./d' }
packages: ['packages/*', '!./conf/skip']
storeDir: ~/store
scriptShell: ./shell.sh
patchedDependencies: { a: patches/a.patch, b: conf/b.patch }"
        )
    );
}

/// pnpm's own refusals. The ones about a list keep a file that was given one
/// setting from deciding another, a build above all.
#[test]
fn an_include_pnpm_refuses_is_an_error() {
    let any = "include: { ./a.yaml: '*' }\noverrides: { x: 1.0.0 }\n";
    let catalogs = "include: { ./a.yaml: [catalog, catalogs.x, audit] }\n";
    let both = "include: { ./a.yaml: [catalog], ./b.yaml: [allowBuilds] }\n";
    let deny = "allowBuilds: { x: false }\ninclude: { ./a.yaml: '*' }\n";
    for (root, included, says) in [
        (any, "overrides: { x: 2.0.0 }", "`overrides` is already set"),
        (
            any,
            "include: { ./b.yaml: '*' }",
            "`include` is already set",
        ),
        (any, "- x", "must be a mapping"),
        (
            deny,
            "permissions: { x: { build: true } }",
            "`allowBuilds` is already set",
        ),
        (
            catalogs,
            "permissions: { x: { build: true } }",
            "does not list `allowBuilds`",
        ),
        (
            catalogs,
            "<<: { allowBuilds: { x: true } }",
            "does not list `allowBuilds`",
        ),
        (
            catalogs,
            "catalogs: { y: { a: 1.0.0 } }",
            "does not list `catalogs.y`",
        ),
        (
            catalogs,
            "catalog: { entries: {}, unused: prune }",
            "does not list `catalogPrune`",
        ),
        (both, "catalog: {}", "b.yaml"),
        (
            "include: { ./a.yaml: catalog }",
            "",
            "a list of the settings",
        ),
        ("include: ./a.yaml", "", "a list of the settings"),
    ] {
        let dir = workspace(&[("pnpm-workspace.yaml", root), ("a.yaml", included)]);
        let error = load_raw(dir.path()).unwrap_err().to_string();
        assert!(error.contains(says), "{root}{included}\n{error}");
    }
    // Meant for another file, which need not set it yet.
    let build = format!("{both}permissions: {{ x: {{ build: true }} }}\n");
    let twice = "include: { ./a.yaml: [catalogs], ./b.yaml: [catalogs.x] }";
    for (root, says) in [
        (build.as_str(), "gives `allowBuilds` to"),
        (twice, "gives `catalogs.x` to"),
    ] {
        let dir = workspace(&[
            ("pnpm-workspace.yaml", root),
            ("a.yaml", ""),
            ("b.yaml", ""),
        ]);
        let error = load_raw(dir.path()).unwrap_err().to_string();
        assert!(error.contains(says), "{root}\n{error}");
    }
    // Another of a listed setting's names.
    let dir = workspace(&[
        ("pnpm-workspace.yaml", catalogs),
        (
            "a.yaml",
            "auditLevel: high\ncatalogs: { x: { a: 1.0.0 } }\n",
        ),
    ]);
    load_raw(dir.path()).unwrap();
}

#[test]
fn settings_that_would_not_hold_are_said() {
    let dir = workspace(&[(
        "pnpm-workspace.yaml",
        "{ include: { '@acme/config': [audit] }, overrides: { unused: warn, rules: {} }, permissions: { a: { build: false, skills: false, network: false }, '@acme/*': { build: false }, rules: { a: false } } }",
    )]);
    assert_eq!(
        unenforced_settings(&load_raw(dir.path()).unwrap()),
        [
            "`permissions['a'].network` is not enforced; only `build` is",
            "`permissions` takes package names, so `@acme/*` matches no package",
            "`permissions['rules'].a` is not enforced; only `build` is",
            "`overrides.unused: warn` is not enforced; an entry that matches no dependency gets no warning",
            "the settings `include` takes from the package `@acme/config` are not read",
        ]
    );
    for (refused, says) in [
        ("a", "`permissions` must map"),
        ("{ a: false }", "`permissions` must map"),
        ("{ a: { build: 0 } }", "`permissions` must map"),
        ("{ unused: warn }", "`permissions` must map"),
        (
            "{ rules: { a: { build: false } }, b: { build: true } }",
            "`permissions.rules` must hold every package",
        ),
    ] {
        let dir = workspace(&[("pnpm-workspace.yaml", &format!("permissions: {refused}"))]);
        let error = load_raw(dir.path()).unwrap_err().to_string();
        assert!(error.contains(says), "{refused}: {error}");
    }
}

#[test]
fn an_included_file_is_read_again_once_it_changes() {
    let dir = workspace(&[
        ("pnpm-workspace.yaml", "include: { ./a.yaml: '*' }"),
        ("a.yaml", "catalog: { x: 1.0.0 }"),
    ]);
    let version = || WorkspaceConfig::load(dir.path()).unwrap().catalog["x"].clone();
    assert_eq!(version(), "1.0.0");
    std::fs::write(dir.path().join("a.yaml"), "catalog: { x: 10.0.0 }").unwrap();
    assert_eq!(version(), "10.0.0");
}

/// Each change lands in the file and the shape the setting is in, and every
/// other byte of every file stays.
#[test]
fn a_change_goes_back_where_the_setting_came_from() {
    let root = "# root\ninclude:\n  ./conf/a.yaml: [catalog, catalog.unused, catalogs.x]\n  ./conf/b.yaml: '*'\n";
    let a = "# versions\ncatalog:\n  unused: prune\n  entries:\n    a: ^1.0.0 # kept\n";
    // `c` and `p` are undecided, and `q*` is no name.
    let b = "allowBuilds:\n  c: set this to true or false\n  d: true\npermissions:\n  rules:\n    a:\n      build: false\n      skills: true\n    p:\n      build: set this to true or false\n    q*:\n      build: true\npatchedDependencies:\n  a:\n    path: ../patches/a.patch\n    fixes: [GHSA-1]\n";
    for (setting, value, files) in [
        (
            "catalog",
            "{ a: ^1.0.0, b: ^2.0.0 }",
            [
                root.to_string(),
                format!("{a}    b: ^2.0.0\n"),
                b.to_string(),
            ],
        ),
        // Listed for a file that doesn't have it yet.
        (
            "catalogs",
            "{ x: { a: link:lib } }",
            [
                root.to_string(),
                format!("{a}catalogs:\n  x:\n    a: link:../lib\n"),
                b.to_string(),
            ],
        ),
        (
            "allowBuilds",
            "{ a: true, c: false, d: true }",
            [
                root.to_string(),
                a.to_string(),
                b.replace("build: false", "build: true")
                    .replace("  c: set this to true or false\n", "")
                    .replace("patched", "    c:\n      build: false\npatched"),
            ],
        ),
        (
            "patchedDependencies",
            "{ a: patches/a.patch, b: patches/b.patch }",
            [
                root.to_string(),
                a.to_string(),
                format!("{b}  b: ../patches/b.patch\n"),
            ],
        ),
        // In no file.
        (
            "overrides",
            "{ a: 1.0.0 }",
            [
                format!("{root}overrides:\n  a: 1.0.0\n"),
                a.to_string(),
                b.to_string(),
            ],
        ),
    ] {
        let dir = workspace(&[
            ("pnpm-workspace.yaml", root),
            ("conf/a.yaml", a),
            ("conf/b.yaml", b),
        ]);
        edit_workspace_yaml(&dir.path().join("pnpm-workspace.yaml"), |settings| {
            settings.insert(text(setting), yaml(value));
            Ok(())
        })
        .unwrap();
        let read = |name: &str| std::fs::read_to_string(dir.path().join(name)).unwrap();
        for (name, expected) in ["pnpm-workspace.yaml", "conf/a.yaml", "conf/b.yaml"]
            .into_iter()
            .zip(files)
        {
            assert_eq!(read(name), expected, "{setting}, {name}");
        }
        assert_eq!(settings(&dir).get(setting), Some(&yaml(value)), "{setting}");
    }
}
