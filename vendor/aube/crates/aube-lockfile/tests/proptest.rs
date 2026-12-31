use aube_lockfile::{
    DepType, DirectDep, GitSource, LocalSource, LockedPackage, LockfileGraph, LockfileKind,
    LockfileSettings, RemoteTarballSource, git_source_identity, parse_git_spec,
    shared_local_dep_path,
};
use aube_util::url::registry_tarball;
use proptest::prelude::*;
use std::collections::BTreeMap;

#[derive(Debug, Clone)]
struct GraphShape {
    package_count: usize,
    edge_bits: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct NormalizedGraph {
    importers: BTreeMap<String, Vec<NormalizedDirectDep>>,
    packages: BTreeMap<String, NormalizedPackage>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct NormalizedDirectDep {
    name: String,
    dep_path: String,
    dep_type: DepType,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct NormalizedPackage {
    name: String,
    version: String,
    dependencies: BTreeMap<String, String>,
    optional_dependencies: BTreeMap<String, String>,
}

fn graph_shapes() -> impl Strategy<Value = GraphShape> {
    (1usize..=8).prop_flat_map(|package_count| {
        let edge_count = package_count * (package_count - 1) / 2;
        let edge_space = 1u32 << edge_count;
        (Just(package_count), 0..edge_space).prop_map(|(package_count, edge_bits)| GraphShape {
            package_count,
            edge_bits,
        })
    })
}

fn graph_from_shape(shape: GraphShape) -> (LockfileGraph, aube_manifest::PackageJson) {
    let mut manifest = aube_manifest::PackageJson {
        name: Some("roundtrip-root".to_string()),
        version: Some("1.0.0".to_string()),
        ..Default::default()
    };
    let mut graph = LockfileGraph {
        settings: LockfileSettings::default(),
        ..Default::default()
    };

    for idx in 0..shape.package_count {
        let name = package_name(idx);
        let version = package_version(idx);
        let dep_path = dep_path(&name, &version);
        let dep_type = dep_type(idx);

        match dep_type {
            DepType::Production => {
                manifest.dependencies.insert(name.clone(), version.clone());
            }
            DepType::Dev => {
                manifest
                    .dev_dependencies
                    .insert(name.clone(), version.clone());
            }
            DepType::Optional => {
                manifest
                    .optional_dependencies
                    .insert(name.clone(), version.clone());
            }
        }

        graph
            .importers
            .entry(".".to_string())
            .or_default()
            .push(DirectDep {
                name: name.clone(),
                dep_path: dep_path.clone(),
                dep_type,
                specifier: Some(version.clone()),
            });

        let mut pkg = LockedPackage {
            name: name.clone(),
            version: version.clone(),
            integrity: Some(format!("sha512-{idx:02x}")),
            dep_path: dep_path.clone(),
            ..Default::default()
        };

        for prior_idx in 0..idx {
            let bit_idx = idx * (idx - 1) / 2 + prior_idx;
            if shape.edge_bits & (1 << bit_idx) == 0 {
                continue;
            }
            let child_name = package_name(prior_idx);
            let child_version = package_version(prior_idx);
            pkg.dependencies
                .insert(child_name.clone(), child_version.clone());
            pkg.declared_dependencies.insert(child_name, child_version);
        }

        graph.packages.insert(dep_path, pkg);
    }

    (graph, manifest)
}

/// A source pnpm's format can hold, and whether its entry has a `version:`.
fn pnpm_sources() -> impl Strategy<Value = (LocalSource, bool)> {
    let name = "[a-z][a-z0-9-]{0,8}";
    let host = prop_oneof![Just("github.com"), Just("gitlab.com"), Just("h.example")];
    let git = (0usize..5, host, name, name, "[0-9a-f]{40}").prop_map(
        |(form, host, owner, repo, resolved)| {
            let url = match form {
                0 => format!("https://{host}/{owner}/{repo}.git"),
                1 => format!("ssh://git@{host}/{owner}/{repo}.git"),
                // Anywhere else this spelling is a path, not a git address.
                2 if host != "h.example" => format!("git@{host}:{owner}/{repo}.git"),
                3 => format!("ssh://git@{host}:{owner}/{repo}.git"),
                _ => format!("git://{host}/{owner}/{repo}.git"),
            };
            LocalSource::Git(GitSource {
                url,
                committish: None,
                resolved,
                integrity: None,
                subpath: None,
            })
        },
    );
    let remote = name.prop_map(|file| {
        LocalSource::RemoteTarball(RemoteTarballSource {
            url: format!("https://h.example/{file}.tgz"),
            integrity: "sha512-remote".to_string(),
            git_hosted: false,
        })
    });
    prop_oneof![
        git.prop_map(|source| (source, true)),
        remote.prop_map(|source| (source, true)),
        name.prop_map(|file| (LocalSource::Tarball(format!("{file}.tgz").into()), true)),
        name.prop_map(|dir| (LocalSource::Directory(dir.into()), false)),
        name.prop_map(|dir| (LocalSource::Link(dir.into()), false)),
    ]
}

/// One package in a lockfile of npm 6, and in the one that npm 7 makes of it.
#[derive(Debug, Clone)]
struct NpmPackage {
    /// What a dependent asks for.
    spec: String,
    /// The entry of npm 6, which has an address in `version`.
    legacy: serde_json::Value,
    /// The entry of npm 7, which has it in `resolved`.
    entry: serde_json::Value,
    /// The path of a folder, where npm 7 puts an entry of its own.
    folder: Option<String>,
}

/// Every kind of package that npm installs, under the name `name`.
fn npm_packages(name: &'static str) -> impl Strategy<Value = NpmPackage> {
    let version = "(0|[1-9][0-9]?)(\\.(0|[1-9][0-9]?)){2}";
    let form = prop_oneof![Just("version"), Just("alias"), Just("address")];
    let registry = (version, form).prop_map(move |(version, form)| {
        let real = if form == "alias" { "@acme/real" } else { name };
        let url = registry_tarball("https://registry.npmjs.org", real, &version);
        let mut entry = serde_json::json!({
            "version": version, "resolved": url, "integrity": "sha512-registry"
        });
        let mut legacy = entry.clone();
        let mut spec = format!("^{version}");
        match form {
            "alias" => {
                spec = format!("npm:{real}@{version}");
                legacy["version"] = spec.clone().into();
                entry["name"] = real.into();
            }
            "address" => {
                legacy = serde_json::json!({ "version": url, "integrity": "sha512-registry" });
            }
            _ => {}
        }
        NpmPackage {
            spec,
            legacy,
            entry,
            folder: None,
        }
    });
    let repository = prop_oneof![
        Just("git+ssh://git@github.com/acme/"),
        Just("github:acme/"),
        Just("git+https://git.example.com/"),
        Just("git://git.example.com/"),
    ];
    let git = (repository, "[0-9a-f]{40}").prop_map(move |(repository, commit)| {
        let address = format!("{repository}{name}#{commit}");
        NpmPackage {
            legacy: serde_json::json!({ "version": address, "from": format!("{repository}{name}") }),
            entry: serde_json::json!({ "resolved": address }),
            spec: address,
            folder: None,
        }
    });
    let place = prop_oneof![
        Just("https://files.example.com/"),
        Just("http://files.example.com/v1/"),
        Just("file:"),
        Just("file:../vendor/"),
    ];
    let file = prop_oneof![Just(".tgz"), Just(".tar.gz")];
    let archive = (place, file, any::<bool>()).prop_map(move |(place, suffix, published)| {
        let integrity = "sha512-archive";
        let mut address = format!("{place}{name}{suffix}");
        let mut entry = serde_json::json!({ "integrity": integrity });
        // The dependent asks for this very archive, so it is no version of the registry.
        if published && place.starts_with("http") {
            address = registry_tarball(place, name, "1.0.0");
            entry["version"] = "1.0.0".into();
        }
        entry["resolved"] = address.clone().into();
        NpmPackage {
            legacy: serde_json::json!({ "version": address, "integrity": integrity }),
            entry,
            spec: address,
            folder: None,
        }
    });
    let folder = prop_oneof![Just(""), Just("packages/"), Just("../")].prop_map(move |place| {
        let folder = format!("{place}{name}");
        NpmPackage {
            spec: format!("file:{folder}"),
            legacy: serde_json::json!({ "version": format!("file:{folder}") }),
            entry: serde_json::json!({ "resolved": folder, "link": true }),
            folder: Some(folder),
        }
    });
    prop_oneof![registry, git, archive, folder]
}

fn package_name(idx: usize) -> String {
    format!("pkg-{idx}")
}

fn package_version(idx: usize) -> String {
    format!("1.0.{idx}")
}

fn dep_path(name: &str, version: &str) -> String {
    format!("{name}@{version}")
}

fn dep_type(idx: usize) -> DepType {
    match idx % 3 {
        1 => DepType::Dev,
        2 => DepType::Optional,
        _ => DepType::Production,
    }
}

fn normalize(graph: &LockfileGraph) -> NormalizedGraph {
    let importers = graph
        .importers
        .iter()
        .map(|(path, deps)| {
            let mut deps: Vec<_> = deps
                .iter()
                .map(|dep| NormalizedDirectDep {
                    name: dep.name.clone(),
                    dep_path: dep.dep_path.clone(),
                    dep_type: dep.dep_type,
                })
                .collect();
            deps.sort_by(|a, b| {
                (&a.name, &a.dep_path, dep_type_rank(a.dep_type)).cmp(&(
                    &b.name,
                    &b.dep_path,
                    dep_type_rank(b.dep_type),
                ))
            });
            (path.clone(), deps)
        })
        .collect();
    let packages = graph
        .packages
        .iter()
        .map(|(dep_path, pkg)| {
            (
                dep_path.clone(),
                NormalizedPackage {
                    name: pkg.name.clone(),
                    version: pkg.version.clone(),
                    dependencies: normalize_dep_edges(&pkg.dependencies),
                    optional_dependencies: normalize_dep_edges(&pkg.optional_dependencies),
                },
            )
        })
        .collect();

    NormalizedGraph {
        importers,
        packages,
    }
}

fn normalize_dep_edges(deps: &BTreeMap<String, String>) -> BTreeMap<String, String> {
    deps.iter()
        .map(|(name, value)| {
            let full_key = if value.starts_with(&format!("{name}@")) {
                value.clone()
            } else {
                dep_path(name, value)
            };
            (name.clone(), full_key)
        })
        .collect()
}

fn dep_type_rank(dep_type: DepType) -> u8 {
    match dep_type {
        DepType::Production => 0,
        DepType::Dev => 1,
        DepType::Optional => 2,
    }
}

fn roundtrip(
    graph: &LockfileGraph,
    manifest: &aube_manifest::PackageJson,
    kind: LockfileKind,
) -> NormalizedGraph {
    let dir = tempfile::tempdir().expect("tempdir");
    aube_lockfile::write_lockfile_as(dir.path(), graph, manifest, kind).expect("write lockfile");
    let reparsed = aube_lockfile::parse_lockfile(dir.path(), manifest).expect("parse lockfile");
    normalize(&reparsed)
}

proptest! {
    #[test]
    fn npm_parser_classifies_declared_remote_tarballs(
        nested in any::<bool>(),
        scheme in prop_oneof![Just("http"), Just("https")],
        host in "[a-z][a-z0-9-]{0,10}",
        first_path in "[a-z][a-z0-9-]{0,10}",
        second_path in "[a-z][a-z0-9-]{0,10}",
        suffix in prop_oneof![Just(".tgz"), Just(".tar.gz?download=1"), Just("/download")],
        integrity_tail in "[A-Za-z0-9]{8,24}",
    ) {
        let url = format!(
            "{scheme}://{host}.example.test/{first_path}/{second_path}{suffix}"
        );
        let integrity = format!("sha512-{integrity_tail}");
        let remote_path = if nested {
            "node_modules/parent/node_modules/remote-pkg"
        } else {
            "node_modules/remote-pkg"
        };

        let mut packages = serde_json::Map::new();
        let root_dependencies = if nested {
            serde_json::json!({
                "parent": "1.0.0",
                "registry-pkg": "^2.0.0"
            })
        } else {
            serde_json::json!({
                "remote-pkg": url.clone(),
                "registry-pkg": "^2.0.0"
            })
        };
        packages.insert(
            String::new(),
            serde_json::json!({ "dependencies": root_dependencies }),
        );
        if nested {
            packages.insert(
                "node_modules/parent".to_string(),
                serde_json::json!({
                    "version": "1.0.0",
                    "dependencies": { "remote-pkg": url.clone() }
                }),
            );
        }
        packages.insert(
            remote_path.to_string(),
            serde_json::json!({
                "version": "3.0.0",
                "resolved": url.clone(),
                "integrity": integrity.clone()
            }),
        );
        packages.insert(
            "node_modules/registry-pkg".to_string(),
            serde_json::json!({
                "version": "2.1.0",
                "resolved": "https://registry.npmjs.org/registry-pkg/-/registry-pkg-2.1.0.tgz",
                "integrity": "sha512-registry"
            }),
        );

        let dir = tempfile::tempdir().expect("tempdir");
        let lockfile = serde_json::json!({
            "lockfileVersion": 3,
            "packages": packages
        });
        std::fs::write(
            dir.path().join("package-lock.json"),
            serde_json::to_vec(&lockfile).expect("serialize lockfile"),
        )
        .expect("write lockfile");

        let graph = aube_lockfile::parse_lockfile(
            dir.path(),
            &aube_manifest::PackageJson::default(),
        )
        .expect("parse lockfile");
        let remote = graph
            .packages
            .values()
            .find(|pkg| pkg.name == "remote-pkg")
            .expect("remote package");
        let Some(LocalSource::RemoteTarball(source)) = &remote.local_source else {
            return Err(TestCaseError::fail(format!(
                "expected remote tarball source, got {:?}",
                remote.local_source
            )));
        };
        prop_assert_eq!(source.url.as_str(), url.as_str());
        prop_assert_eq!(source.integrity.as_str(), integrity.as_str());

        let registry = graph
            .packages
            .values()
            .find(|pkg| pkg.name == "registry-pkg")
            .expect("registry package");
        prop_assert!(registry.local_source.is_none());
    }

    /// npm 6 has the address of a package that isn't from a registry in `version`,
    /// and what a package has nested in its own entry.
    #[test]
    fn a_lockfile_of_npm_6_reads_as_the_one_npm_7_makes_of_it(
        outer in npm_packages("outer"),
        inner in npm_packages("inner"),
        nested in any::<bool>(),
    ) {
        let requires = serde_json::json!({ "inner": inner.spec });
        let mut specs = serde_json::json!({ "outer": outer.spec });
        let mut old = serde_json::json!({ "outer": outer.legacy });
        old["outer"]["requires"] = requires.clone();
        if nested {
            old["outer"]["dependencies"] = serde_json::json!({ "inner": inner.legacy });
        } else {
            old["inner"] = inner.legacy;
            specs["inner"] = inner.spec.into();
        }

        let mut packages = serde_json::Map::new();
        let mut install = |place: String, package: (serde_json::Value, Option<String>)| {
            packages.insert(place.clone(), package.0);
            let home = package.1.unwrap_or(place);
            packages.entry(home.clone()).or_insert_with(|| serde_json::json!({}));
            home
        };
        let folder = outer.folder.clone();
        let home = install("node_modules/outer".to_string(), (outer.entry, outer.folder));
        let parent = if nested { format!("{home}/") } else { String::new() };
        install(format!("{parent}node_modules/inner"), (inner.entry, inner.folder));
        packages[&home]["dependencies"] = requires.clone();
        packages.insert(String::new(), serde_json::json!({ "dependencies": specs }));

        let manifest = serde_json::from_value(serde_json::json!({ "dependencies": specs }));
        let manifest: aube_manifest::PackageJson = manifest.expect("manifest");
        let read = |lockfile: serde_json::Value| {
            let dir = tempfile::tempdir().expect("tempdir");
            std::fs::write(dir.path().join("package-lock.json"), lockfile.to_string())
                .expect("write lockfile");
            aube_lockfile::parse_lockfile(dir.path(), &manifest).expect("parse lockfile")
        };
        let mut old = read(serde_json::json!({ "lockfileVersion": 1, "dependencies": old }));
        let new = read(serde_json::json!({ "lockfileVersion": 3, "packages": packages }));
        prop_assert_eq!(old.packages.len(), 2);
        prop_assert_eq!(normalize(&old), normalize(&new));
        for (key, package) in &old.packages {
            let expected = &new.packages[key];
            prop_assert_eq!(&package.local_source, &expected.local_source);
            prop_assert_eq!(&package.alias_of, &expected.alias_of);
            prop_assert_eq!(&package.tarball_url, &expected.tarball_url);
            prop_assert_eq!(&package.integrity, &expected.integrity);
        }

        // Rewritten, it has no version that nobody recorded. An install completes it before.
        old.npm_header.lockfile_version = Some(3);
        let dir = tempfile::tempdir().expect("tempdir");
        let project = dir.path().join("project");
        std::fs::create_dir(&project).expect("create project");
        if let Some(folder) = &folder {
            let folder = project.join(folder);
            std::fs::create_dir_all(&folder).expect("create folder");
            let own = serde_json::json!({ "name": "outer", "dependencies": requires });
            std::fs::write(folder.join("package.json"), own.to_string()).expect("write manifest");
        }
        aube_lockfile::write_lockfile_as(&project, &old, &manifest, LockfileKind::Npm)
            .expect("write lockfile");
        let rewritten = aube_lockfile::parse_lockfile(&project, &manifest).expect("read it back");
        // By name, because npm's spelling of a hosted repository has another key.
        let versions = |graph: &LockfileGraph| -> BTreeMap<String, Option<String>> {
            let versions = graph.packages.values();
            versions
                .map(|it| (it.name.clone(), it.recorded_version().map(str::to_string)))
                .collect()
        };
        // A folder outside the project gets nothing installed, so what it has nested may go.
        if !nested || !folder.is_some_and(|folder| folder.starts_with("../")) {
            prop_assert_eq!(versions(&rewritten), versions(&old));
        }
    }

    #[test]
    fn github_repo_spellings_parse_to_one_git_source(
        owner in "[a-z0-9][a-z0-9-]{0,12}",
        repo in "[a-z0-9][a-z0-9._-]{0,12}",
        git_ref in proptest::option::of("[a-z][a-z0-9.-]{0,8}"),
        sha in "[0-9a-f]{40}",
    ) {
        prop_assume!(!repo.ends_with(".git"));
        let fragment = git_ref.as_deref().map(|r| format!("#{r}")).unwrap_or_default();
        let clone_url = format!("https://github.com/{owner}/{repo}.git");
        let mut canonical = vec![
            format!("{owner}/{repo}{fragment}"),
            format!("{owner}/{repo}.git{fragment}"),
            format!("github:{owner}/{repo}{fragment}"),
            format!("github:{owner}/{repo}.git{fragment}"),
            format!("https://github.com/{owner}/{repo}{fragment}"),
            format!("https://github.com/{owner}/{repo}.git{fragment}"),
            format!("http://www.github.com/{owner}/{repo}/{fragment}"),
        ];
        if let Some(r) = &git_ref {
            canonical.push(format!("https://github.com/{owner}/{repo}/tree/{r}#readme"));
        }
        // Spellings `git+` keeps verbatim, whose stored URL is not the canonical one.
        let verbatim = [
            format!("git+https://github.com/{owner}/{repo}{fragment}"),
            format!("git+ssh://git@github.com/{owner}/{repo}.git{fragment}"),
        ];
        for spec in canonical.iter().chain(&verbatim) {
            let Some((url, committish, subpath)) = parse_git_spec(spec) else {
                return Err(TestCaseError::fail(format!("{spec} did not parse as git")));
            };
            prop_assert_eq!(committish.as_deref(), git_ref.as_deref(), "{}", spec);
            if canonical.contains(spec) {
                prop_assert_eq!(url.as_str(), clone_url.as_str(), "{}", spec);
            }
            // Pinned, the source's lockfile spelling must name its own package key.
            let source = LocalSource::Git(GitSource {
                url,
                committish: None,
                resolved: sha.clone(),
                integrity: None,
                subpath,
            });
            prop_assert_eq!(
                shared_local_dep_path("dep", &source.specifier()),
                Some(source.dep_path("dep")),
                "{}",
                spec
            );
        }
        // A lockfile stores the URL its writer cloned from, verbatim (pnpm
        // writes a repo it reached over SSH in SCP form). Each stored spelling's
        // edge must reach its package, and the spellings of one transport are
        // one package.
        let key_of = |url: &str| {
            let source = LocalSource::Git(GitSource {
                url: url.to_string(),
                committish: None,
                resolved: sha.clone(),
                integrity: None,
                subpath: None,
            });
            (source.dep_path("dep"), shared_local_dep_path("dep", &source.specifier()))
        };
        for group in [
            vec![
                clone_url.clone(),
                format!("https://github.com/{owner}/{repo}"),
                format!("http://github.com/{owner}/{repo}"),
                format!("git+https://github.com/{owner}/{repo}.git"),
                format!("git+https://github.com/{owner}/{repo}"),
            ],
            vec![
                format!("git@github.com:{owner}/{repo}.git"),
                format!("git+ssh://git@github.com/{owner}/{repo}.git"),
                format!("ssh://git@github.com/{owner}/{repo}.git"),
            ],
        ] {
            let (first, _) = key_of(&group[0]);
            for stored in &group {
                let (key, edge) = key_of(stored);
                prop_assert_eq!(edge.as_ref(), Some(&key), "{}", stored);
                prop_assert_eq!(&key, &first, "{}", stored);
            }
        }
    }

    /// A build rule for a repository is compared by this, so a spelling with an
    /// identity of its own would be a rule that silently doesn't hold.
    #[test]
    fn a_hosted_repository_has_one_identity_in_every_spelling(
        (host, archive) in prop_oneof![
            Just(("github.com", "https://codeload.github.com/{o}/{r}/tar.gz/{c}")),
            Just(("gitlab.com", "https://gitlab.com/{o}/{r}/-/archive/{c}/{r}-{c}.tar.gz")),
            Just(("bitbucket.org", "https://bitbucket.org/{o}/{r}/get/{c}.tar.gz")),
        ],
        owner in "[A-Za-z0-9][A-Za-z0-9-]{0,12}",
        repo in "[A-Za-z0-9][A-Za-z0-9_-]{0,12}",
        commit in "[0-9a-f]{40}",
    ) {
        let repository = format!("git+https://{host}/{owner}/{repo}").to_ascii_lowercase();
        let pinned = Some(format!("{repository}#{commit}"));
        for address in [
            format!("https://{host}/{owner}/{repo}"),
            format!("https://me:token@{host}/{owner}/{repo}"),
            format!("git+https://{host}/{owner}/{repo}"),
            format!("ssh://git@{host}/{owner}/{repo}"),
            format!("git+ssh://git@{host}/{owner}/{repo}"),
            format!("git@{host}:{owner}/{repo}"),
        ] {
            for end in ["", ".git"] {
                let spelled = format!("{address}{end}");
                prop_assert_eq!(git_source_identity(&spelled), Some(repository.clone()), "{}", spelled);
                let spelled = format!("{spelled}#{commit}");
                prop_assert_eq!(git_source_identity(&spelled), pinned.clone(), "{}", spelled);
            }
        }
        let archive = archive
            .replace("{o}", &owner)
            .replace("{r}", &repo)
            .replace("{c}", &commit);
        prop_assert_eq!(git_source_identity(&archive), pinned, "{}", archive);
    }

    #[test]
    fn pnpm_lockfile_roundtrips_generated_registry_graph(shape in graph_shapes()) {
        let (graph, manifest) = graph_from_shape(shape);
        prop_assert_eq!(roundtrip(&graph, &manifest, LockfileKind::Pnpm), normalize(&graph));
    }

    /// Whether a version is the package's own or a stand-in survives the
    /// lockfile, for a direct dependency and for one only a package has.
    #[test]
    fn pnpm_lockfile_keeps_what_it_knows_of_a_sources_version(
        (source, has_version_field) in pnpm_sources(),
        version in proptest::option::of("[0-9]{1,2}\\.[0-9]{1,2}\\.[0-9]{1,2}(-rc\\.[0-9])?"),
        direct in any::<bool>(),
    ) {
        let key = source.dep_path("dep");
        let dep = LockedPackage {
            name: "dep".to_string(),
            version: version.clone().unwrap_or_else(|| "0.0.0".to_string()),
            version_unrecorded: version.is_none(),
            dep_path: key.clone(),
            local_source: Some(source.clone()),
            ..Default::default()
        };
        let parent = LockedPackage {
            name: "parent".to_string(),
            version: "1.0.0".to_string(),
            integrity: Some("sha512-parent".to_string()),
            dep_path: "parent@1.0.0".to_string(),
            dependencies: BTreeMap::from([("dep".to_string(), key["dep@".len()..].to_string())]),
            ..Default::default()
        };
        let mut manifest = aube_manifest::PackageJson::default();
        let mut deps = Vec::new();
        let mut require = |name: &str, dep_path: &str, specifier: String| {
            manifest.dependencies.insert(name.to_string(), specifier.clone());
            deps.push(DirectDep {
                name: name.to_string(),
                dep_path: dep_path.to_string(),
                dep_type: DepType::Production,
                specifier: Some(specifier),
            });
        };
        if direct {
            require("dep", &key, source.pnpm_specifier());
        }
        require("parent", "parent@1.0.0", "1.0.0".to_string());
        let graph = LockfileGraph {
            importers: BTreeMap::from([(".".to_string(), deps)]),
            packages: BTreeMap::from([
                (key.clone(), dep),
                (parent.dep_path.clone(), parent),
            ]),
            ..Default::default()
        };

        let dir = tempfile::tempdir().expect("tempdir");
        let write = |graph: &LockfileGraph| {
            aube_lockfile::write_lockfile_as(dir.path(), graph, &manifest, LockfileKind::Pnpm)
                .expect("write lockfile");
            std::fs::read_to_string(dir.path().join("pnpm-lock.yaml")).expect("read lockfile")
        };
        let written = write(&graph);
        let read = aube_lockfile::parse_lockfile(dir.path(), &manifest).expect("parse lockfile");
        let Some(dep) = read.packages.get(&key) else {
            return Err(TestCaseError::fail(format!("no {key} in\n{written}")));
        };
        prop_assert_eq!(
            dep.recorded_version(),
            version.as_deref().filter(|_| has_version_field),
            "{}",
            &written
        );
        prop_assert_eq!(write(&read), written);
    }

    #[test]
    fn npm_lockfile_roundtrips_generated_registry_graph(shape in graph_shapes()) {
        let (graph, manifest) = graph_from_shape(shape);
        prop_assert_eq!(roundtrip(&graph, &manifest, LockfileKind::Npm), normalize(&graph));
    }

    #[test]
    fn bun_lockfile_roundtrips_generated_registry_graph(shape in graph_shapes()) {
        let (graph, manifest) = graph_from_shape(shape);
        prop_assert_eq!(roundtrip(&graph, &manifest, LockfileKind::Bun), normalize(&graph));
    }

    #[test]
    fn yarn_classic_lockfile_roundtrips_generated_registry_graph(shape in graph_shapes()) {
        let (graph, manifest) = graph_from_shape(shape);
        prop_assert_eq!(roundtrip(&graph, &manifest, LockfileKind::Yarn), normalize(&graph));
    }

    #[test]
    fn yarn_berry_lockfile_roundtrips_generated_registry_graph(shape in graph_shapes()) {
        let (graph, manifest) = graph_from_shape(shape);
        prop_assert_eq!(roundtrip(&graph, &manifest, LockfileKind::YarnBerry), normalize(&graph));
    }
}
