use super::*;

/// One graph over `(dir, manifest)` projects under `/ws`, printed as
/// `project -> dependency` by directory.
fn edges(projects: &[(&str, &str)], linking: &Linking, sections: Sections) -> Vec<String> {
    let parsed: Vec<(PathBuf, PackageJson)> = projects
        .iter()
        .map(|(dir, manifest)| {
            (
                Path::new("/ws").join(dir),
                serde_json::from_str(manifest).unwrap(),
            )
        })
        .collect();
    let borrowed: Vec<_> = parsed.iter().map(|(d, m)| (d.as_path(), m)).collect();
    let graph = ProjectGraph::new(&borrowed, linking, sections);
    (0..projects.len())
        .flat_map(|idx| {
            graph
                .dependencies(idx)
                .iter()
                .map(move |&dep| format!("{} -> {}", projects[idx].0, projects[dep].0))
                .collect::<Vec<_>>()
        })
        .collect()
}

fn one(spec: &str) -> bool {
    one_under(spec, PlainRanges::Members)
}

fn one_under(spec: &str, plain_ranges: PlainRanges) -> bool {
    let app = format!(r#"{{"name":"app","dependencies":{{"ui":"{spec}"}}}}"#);
    let projects = [
        ("app", app.as_str()),
        ("ui", r#"{"name":"ui","version":"1.2.3"}"#),
        ("other", r#"{"name":"other","version":"2.0.0"}"#),
    ];
    let linking = Linking {
        plain_ranges,
        ..Linking::default()
    };
    !edges(&projects, &linking, Sections::All).is_empty()
}

#[test]
fn a_spec_is_an_edge_when_it_resolves_to_the_sibling() {
    for spec in [
        "workspace:*",
        "workspace:^",
        "workspace:~",
        "workspace:^1.0.0",
        "workspace:ui@*",
        "workspace:../ui",
        "link:../ui",
        "file:../ui",
        "../ui",
        "npm:ui@^1.0.0",
        // Plain ranges, under `PlainRanges::Members`.
        "*",
        "",
        "^1.0.0",
        "1.2.3",
    ] {
        assert!(one(spec), "{spec:?} names the sibling");
    }
    for spec in [
        "workspace:^2.0.0",
        "^2.0.0",
        "npm:ui@^2.0.0",
        "npm:left-pad@^1.0.0",
        "link:../elsewhere",
        "latest",
        "git+https://example.com/acme/ui.git",
        "acme/ui",
        "https://example.com/ui.tgz",
        // No catalog is configured.
        "catalog:",
    ] {
        assert!(!one(spec), "{spec:?} does not name the sibling");
    }
}

#[test]
fn a_plain_range_is_no_edge_where_linking_is_off() {
    for spec in ["*", "", "^1.0.0", "npm:^1.0.0", "npm:ui@^1.0.0"] {
        assert!(!one_under(spec, PlainRanges::Registry), "{spec:?}");
    }
    for spec in ["workspace:^1.0.0", "link:../ui", "file:../ui"] {
        assert!(one_under(spec, PlainRanges::Registry), "{spec:?}");
    }
}

#[test]
fn an_edge_goes_to_what_the_spec_names_rather_than_to_its_key() {
    let projects = [
        (
            "app",
            r#"{"name":"app","dependencies":{"ui":"workspace:other@*","kit":"workspace:../ui"}}"#,
        ),
        ("ui", r#"{"name":"ui","version":"1.0.0"}"#),
        ("other", r#"{"name":"other"}"#),
    ];
    assert_eq!(
        edges(&projects, &Linking::default(), Sections::All),
        ["app -> ui", "app -> other"]
    );
}

#[test]
fn every_section_counts_and_production_leaves_out_dev() {
    let projects = [
        (
            "app",
            r#"{"name":"app",
                "dependencies":{"a":"*"},
                "devDependencies":{"b":"*","e":"workspace:*"},
                "optionalDependencies":{"c":"*"},
                "peerDependencies":{"d":"*","e":"^9"}}"#,
        ),
        ("a", r#"{"name":"a"}"#),
        ("b", r#"{"name":"b"}"#),
        ("c", r#"{"name":"c"}"#),
        ("d", r#"{"name":"d"}"#),
        ("e", r#"{"name":"e","version":"1.0.0"}"#),
        (
            "self",
            r#"{"name":"self","devDependencies":{"self":"link:."}}"#,
        ),
    ];
    let none = Linking::default();
    assert_eq!(
        edges(&projects, &none, Sections::All),
        [
            "app -> a",
            "app -> b",
            "app -> c",
            "app -> d",
            "app -> e",
            "self -> self"
        ]
    );
    assert_eq!(
        edges(&projects, &none, Sections::Production),
        ["app -> a", "app -> c", "app -> d"]
    );
}

#[test]
fn a_catalog_entry_stands_in_for_the_spec() {
    let projects = [
        (
            "app",
            r#"{"name":"app","dependencies":{"ui":"catalog:","kit":"catalog:next"}}"#,
        ),
        ("ui", r#"{"name":"ui","version":"1.0.0"}"#),
        ("kit", r#"{"name":"kit","version":"1.0.0"}"#),
    ];
    let catalog = |name: &str, spec: &str| (name.to_string(), spec.to_string());
    let linking = Linking {
        catalogs: Catalogs::from([
            ("default".into(), BTreeMap::from([catalog("ui", "^1.0.0")])),
            ("next".into(), BTreeMap::from([catalog("kit", "^2.0.0")])),
        ]),
        ..Linking::default()
    };
    assert_eq!(edges(&projects, &linking, Sections::All), ["app -> ui"]);
}

/// The install links what an override names, so the graph does too.
#[test]
fn an_override_stands_in_for_the_spec() {
    let projects = [
        ("", r#"{"name":"root","version":"1.0.0"}"#),
        (
            "packages/app",
            r#"{"name":"app","version":"1.0.0","dependencies":{"ui":"latest","root":"latest"}}"#,
        ),
        (
            "packages/docs",
            r#"{"name":"docs","version":"1.0.0","dependencies":{"ui":"^1.0.0"}}"#,
        ),
        ("packages/ui", r#"{"name":"ui","version":"1.0.0"}"#),
    ];
    let under = |overrides: &[(&str, &str)]| {
        let overrides = overrides
            .iter()
            .map(|(key, value)| (key.to_string(), value.to_string()))
            .collect();
        let linking = Linking {
            catalogs: Catalogs::from([(
                "default".into(),
                BTreeMap::from([("ui".to_string(), "workspace:*".to_string())]),
            )]),
            overrides: Overrides {
                rules: aube_util::overrides::compile(&overrides),
                root: "/ws".into(),
                ..Overrides::default()
            },
            ..Linking::default()
        };
        edges(&projects, &linking, Sections::All)
    };
    let (app, docs) = (
        "packages/app -> packages/ui",
        "packages/docs -> packages/ui",
    );
    assert_eq!(under(&[]), [docs]);
    for value in [
        "workspace:*",
        "link:packages/ui",
        "file:./packages/ui",
        "catalog:",
    ] {
        assert_eq!(under(&[("ui", value)]), [app, docs], "{value}");
    }
    assert_eq!(
        under(&[("root", "workspace:*")]),
        ["packages/app -> ", docs]
    );
    for value in ["-", "2.0.0", "npm:other@1.0.0"] {
        assert_eq!(under(&[("ui", value)]), [""; 0], "{value}");
    }
    assert_eq!(under(&[("app>ui", "workspace:*")]), [app, docs]);
    assert_eq!(under(&[("app@2>ui", "workspace:*")]), [docs]);
    assert_eq!(under(&[("ui@^1.0.0", "2.0.0")]), [""; 0]);
}

/// npm, Yarn and Bun link the root project to nobody but who asks with `workspace:`.
#[test]
fn a_plain_range_names_the_root_only_where_an_install_links_it() {
    let projects = [
        (
            "",
            r#"{"name":"root","version":"1.0.0","dependencies":{"root":"^1.0.0"}}"#,
        ),
        ("app", r#"{"name":"app","dependencies":{"root":"^1.0.0"}}"#),
        (
            "docs",
            r#"{"name":"docs","dependencies":{"root":"workspace:*"}}"#,
        ),
    ];
    let under = |plain_ranges| {
        let linking = Linking {
            plain_ranges,
            overrides: Overrides {
                root: "/ws".into(),
                ..Overrides::default()
            },
            ..Linking::default()
        };
        edges(&projects, &linking, Sections::All)
    };
    assert_eq!(under(PlainRanges::Members), ["docs -> "]);
    assert_eq!(under(PlainRanges::Projects), [" -> ", "app -> ", "docs -> "]);
}

#[test]
fn the_highest_matching_version_wins_among_projects_of_one_name() {
    let projects = [
        (
            "app",
            r#"{"name":"app","dependencies":{"ui":"workspace:^1.0.0"}}"#,
        ),
        ("ui-2", r#"{"name":"ui","version":"2.0.0"}"#),
        ("ui-1.1", r#"{"name":"ui","version":"1.1.0"}"#),
        ("ui-1.9", r#"{"name":"ui","version":"1.9.0"}"#),
    ];
    assert_eq!(
        edges(&projects, &Linking::default(), Sections::All),
        ["app -> ui-1.9"]
    );
}

fn deps(edges: &[(usize, &[usize])]) -> BTreeMap<usize, BTreeSet<usize>> {
    edges
        .iter()
        .map(|(idx, deps)| (*idx, deps.iter().copied().collect()))
        .collect()
}

#[test]
fn a_wave_needs_only_the_waves_before_it() {
    // A diamond: 3 needs 1 and 2, which need 0; 4 stands alone.
    let diamond = deps(&[(0, &[]), (1, &[0]), (2, &[0]), (3, &[1, 2]), (4, &[])]);
    assert_eq!(waves(&diamond), [vec![0, 4], vec![1, 2], vec![3]]);
    // 0 and 1 are a cycle over 2, and 3 needs the cycle.
    let cycle = deps(&[(0, &[1]), (1, &[0, 2]), (2, &[]), (3, &[0])]);
    assert_eq!(waves(&cycle), [vec![2], vec![0, 1], vec![3]]);
    assert!(waves(&deps(&[])).is_empty());
}

#[test]
fn a_chain_of_any_length_is_ordered() {
    let n = 50_000;
    let chain: BTreeMap<usize, BTreeSet<usize>> = (0..n)
        .map(|idx| (idx, (idx + 1 < n).then_some(idx + 1).into_iter().collect()))
        .collect();
    let waves = waves(&chain);
    assert_eq!((waves.len(), &waves[0]), (n, &vec![n - 1]));
}

#[test]
fn order_reaches_through_projects_outside_the_selection() {
    let app = PackageJson {
        name: Some("app".into()),
        dependencies: BTreeMap::from([("mid".into(), "*".into())]),
        ..PackageJson::default()
    };
    let mid = PackageJson {
        name: Some("mid".into()),
        dependencies: BTreeMap::from([("base".into(), "*".into())]),
        ..PackageJson::default()
    };
    let base = PackageJson {
        name: Some("base".into()),
        ..PackageJson::default()
    };
    let graph = ProjectGraph::new(
        &[
            (Path::new("/ws/app"), &app),
            (Path::new("/ws/mid"), &mid),
            (Path::new("/ws/base"), &base),
        ],
        &Linking::default(),
        Sections::All,
    );
    assert_eq!(
        graph.selected_dependencies(0, &BTreeSet::from([0, 2])),
        BTreeSet::from([2])
    );
}

/// Bun links the project that has the name of the aliased package, in the range that the
/// alias asks for.
#[test]
fn an_alias_in_a_bun_workspace_is_an_edge_to_the_project_of_its_package() {
    for (spec, plain_ranges, edge) in [
        ("npm:ui@^1.0.0", PlainRanges::Members, true),
        ("npm:ui", PlainRanges::Members, true),
        ("npm:ui@*", PlainRanges::Members, true),
        ("npm:ui@^2.0.0", PlainRanges::Members, false),
        ("npm:ui@latest", PlainRanges::Members, false),
        ("npm:ui@^1.0.0", PlainRanges::Registry, false),
    ] {
        let app = format!(r#"{{"name":"app","dependencies":{{"card":"{spec}"}}}}"#);
        let projects = [("app", &*app), ("ui", r#"{"name":"ui","version":"1.0.0"}"#)];
        for in_bun in [true, false] {
            let linking = Linking {
                plain_ranges,
                bun_root: in_bun.then(PackageJson::default),
                ..Linking::default()
            };
            let found = !edges(&projects, &linking, Sections::All).is_empty();
            assert_eq!(found, edge && in_bun, "{spec}, {plain_ranges:?}, {in_bun}");
        }
    }
}

/// Bun links the project that a peer names whatever its version, unless the root has
/// another package of that name.
#[test]
fn a_peer_in_a_bun_workspace_is_an_edge_to_the_project_of_its_name() {
    for (root, section, edge) in [
        (None, "peerDependencies", false),
        (Some("{}"), "peerDependencies", true),
        (Some("{}"), "dependencies", false),
        (
            Some(r#"{"dependencies":{"ui":"^1.0.0"}}"#),
            "peerDependencies",
            false,
        ),
        (
            Some(r#"{"devDependencies":{"ui":"workspace:*"}}"#),
            "peerDependencies",
            true,
        ),
        (Some(r#"{"name":"ui"}"#), "peerDependencies", true),
    ] {
        let app = format!(r#"{{"name":"app","{section}":{{"ui":"^1.0.0"}}}}"#);
        let projects = [("app", &*app), ("ui", r#"{"name":"ui","version":"2.0.0"}"#)];
        for plain_ranges in [PlainRanges::Members, PlainRanges::Registry] {
            let linking = Linking {
                plain_ranges,
                bun_root: root.map(|it| serde_json::from_str(it).unwrap()),
                ..Linking::default()
            };
            let found = !edges(&projects, &linking, Sections::All).is_empty();
            assert_eq!(found, edge, "{root:?}, {section}, {plain_ranges:?}");
        }
    }

    // The root's own peers go by their range, and its name is a member's if one has it too.
    let named_ui = r#"{"name":"ui","version":"3.0.0"}"#;
    let app = (
        "app",
        r#"{"name":"app","peerDependencies":{"ui":"^1.0.0"}}"#,
    );
    let ui = ("ui", r#"{"name":"ui","version":"2.0.0"}"#);
    for (root, project, found) in [
        (
            r#"{"name":"root","peerDependencies":{"ui":"^1.0.0"}}"#,
            ui,
            vec![],
        ),
        (named_ui, app, vec![]),
        (named_ui, ui, vec!["app -> ui"]),
    ] {
        let mut projects = vec![("", root), project];
        if !found.is_empty() {
            projects.push(app);
        }
        let linking = Linking {
            bun_root: Some(serde_json::from_str(root).unwrap()),
            overrides: Overrides {
                root: "/ws".into(),
                ..Overrides::default()
            },
            ..Linking::default()
        };
        let edges = edges(&projects, &linking, Sections::All);
        assert_eq!(edges, found, "{projects:?}");
    }
}
