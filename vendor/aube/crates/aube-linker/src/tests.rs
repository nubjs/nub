use super::*;
use aube_lockfile::dep_path_filename::{
    DEFAULT_VIRTUAL_STORE_DIR_MAX_LENGTH, dep_path_to_filename,
};
use aube_lockfile::{DepType, DirectDep, LockedPackage, LockfileGraph};
use aube_store::Store;

fn setup_store_with_files(dir: &Path) -> (Store, BTreeMap<String, aube_store::PackageIndex>) {
    let store = Store::at(dir.join("store/files"));

    let mut indices = BTreeMap::new();

    // foo@1.0.0 with index.js
    let foo_stored = store
        .import_bytes(b"module.exports = 'foo';", false)
        .unwrap();
    let mut foo_index = PackageIndex::default();
    foo_index.insert("index.js".to_string(), foo_stored);

    // foo also has package.json
    let foo_pkg = store
        .import_bytes(b"{\"name\":\"foo\",\"version\":\"1.0.0\"}", false)
        .unwrap();
    foo_index.insert("package.json".to_string(), foo_pkg);
    indices.insert("foo@1.0.0".to_string(), foo_index);

    // bar@2.0.0 with index.js
    let bar_stored = store
        .import_bytes(b"module.exports = 'bar';", false)
        .unwrap();
    let mut bar_index = PackageIndex::default();
    bar_index.insert("index.js".to_string(), bar_stored);
    indices.insert("bar@2.0.0".to_string(), bar_index);

    (store, indices)
}

fn package_index(store: &Store, package_json: &str, index_js: &str) -> PackageIndex {
    let mut index = PackageIndex::default();
    let package_json = store.import_bytes(package_json.as_bytes(), false).unwrap();
    index.insert("package.json".to_string(), package_json);
    let index_js = store.import_bytes(index_js.as_bytes(), false).unwrap();
    index.insert("index.js".to_string(), index_js);
    index
}

#[test]
fn refuses_modules_dir_at_or_outside_project() {
    for modules_dir in [".", "nested/..", "..", "../.."] {
        let dir = tempfile::tempdir().unwrap();
        let project_dir = dir.path().join("project");
        std::fs::create_dir_all(project_dir.join("nested")).unwrap();
        let marker = project_dir.join("package.json");
        std::fs::write(&marker, b"{}").unwrap();
        let store = Store::at(dir.path().join("store/files"));
        let linker = Linker::new(&store, LinkStrategy::Copy).with_modules_dir_name(modules_dir);

        let err = linker
            .link_all(&project_dir, &LockfileGraph::default(), &BTreeMap::new())
            .unwrap_err();

        assert!(matches!(err, Error::UnsafeModulesDir(_)));
        assert_eq!(std::fs::read(&marker).unwrap(), b"{}");
    }
}

#[cfg(unix)]
#[test]
fn refuses_modules_dir_symlink_to_project_root() {
    let dir = tempfile::tempdir().unwrap();
    let project_dir = dir.path().join("project");
    std::fs::create_dir_all(&project_dir).unwrap();
    std::os::unix::fs::symlink(&project_dir, project_dir.join("modules")).unwrap();
    let marker = project_dir.join("package.json");
    std::fs::write(&marker, b"{}").unwrap();
    let store = Store::at(dir.path().join("store/files"));
    let linker = Linker::new(&store, LinkStrategy::Copy).with_modules_dir_name("modules");

    let err = linker
        .link_all(&project_dir, &LockfileGraph::default(), &BTreeMap::new())
        .unwrap_err();

    assert!(matches!(err, Error::UnsafeModulesDir(_)));
    assert_eq!(std::fs::read(&marker).unwrap(), b"{}");
}

#[cfg(unix)]
#[test]
fn refuses_modules_dir_through_symlink_outside_project() {
    let dir = tempfile::tempdir().unwrap();
    let project_dir = dir.path().join("project");
    let outside_dir = dir.path().join("outside");
    std::fs::create_dir_all(&project_dir).unwrap();
    std::fs::create_dir_all(&outside_dir).unwrap();
    std::os::unix::fs::symlink(&outside_dir, project_dir.join("modules")).unwrap();
    let marker = outside_dir.join("marker");
    std::fs::write(&marker, b"keep").unwrap();
    let store = Store::at(dir.path().join("store/files"));
    let linker =
        Linker::new(&store, LinkStrategy::Copy).with_modules_dir_name("modules/not-created");

    let err = linker
        .link_all(&project_dir, &LockfileGraph::default(), &BTreeMap::new())
        .unwrap_err();

    assert!(matches!(err, Error::UnsafeModulesDir(_)));
    assert_eq!(std::fs::read(&marker).unwrap(), b"keep");
}

#[test]
fn workspace_modes_refuse_modules_dir_at_or_outside_root() {
    for node_linker in [NodeLinker::Isolated, NodeLinker::Hoisted] {
        for modules_dir in [".", "nested/..", "..", "../.."] {
            let dir = tempfile::tempdir().unwrap();
            let project_dir = dir.path().join("project");
            std::fs::create_dir_all(project_dir.join("nested")).unwrap();
            let marker = project_dir.join("package.json");
            std::fs::write(&marker, b"{}").unwrap();
            let store = Store::at(dir.path().join("store/files"));
            let linker = Linker::new(&store, LinkStrategy::Copy)
                .with_node_linker(node_linker)
                .with_modules_dir_name(modules_dir);
            let mut graph = LockfileGraph::default();
            graph.importers.insert(".".to_string(), Vec::new());

            let err = linker
                .link_workspace(&project_dir, &graph, &BTreeMap::new(), &BTreeMap::new())
                .unwrap_err();

            assert!(matches!(err, Error::UnsafeModulesDir(_)));
            assert_eq!(std::fs::read(&marker).unwrap(), b"{}");
        }
    }
}

#[cfg(unix)]
#[test]
fn workspace_modes_refuse_importer_modules_dir_symlink_to_importer() {
    for node_linker in [NodeLinker::Isolated, NodeLinker::Hoisted] {
        let dir = tempfile::tempdir().unwrap();
        let project_dir = dir.path().join("project");
        let importer_dir = project_dir.join("packages/app");
        std::fs::create_dir_all(&importer_dir).unwrap();
        std::os::unix::fs::symlink(&importer_dir, importer_dir.join("modules")).unwrap();
        let marker = importer_dir.join("package.json");
        std::fs::write(&marker, b"{}").unwrap();
        let store = Store::at(dir.path().join("store/files"));
        let linker = Linker::new(&store, LinkStrategy::Copy)
            .with_node_linker(node_linker)
            .with_modules_dir_name("modules");
        let mut graph = LockfileGraph::default();
        graph
            .importers
            .insert("packages/app".to_string(), Vec::new());

        let err = linker
            .link_workspace(&project_dir, &graph, &BTreeMap::new(), &BTreeMap::new())
            .unwrap_err();

        assert!(matches!(err, Error::UnsafeModulesDir(_)));
        assert_eq!(std::fs::read(&marker).unwrap(), b"{}");
    }
}

/// `text` as a patch of `foo@1.0.0`, one that has to fit.
fn patch_of_foo(text: &str) -> crate::Patches {
    let patch = crate::Patch {
        text: text.to_string(),
        file: "patches/foo.patch".to_string(),
        is_lenient: false,
    };
    [("foo@1.0.0".to_string(), patch)].into()
}

fn make_graph() -> LockfileGraph {
    let mut packages = BTreeMap::new();

    let mut foo_deps = BTreeMap::new();
    foo_deps.insert("bar".to_string(), "2.0.0".to_string());

    packages.insert(
        "foo@1.0.0".to_string(),
        LockedPackage {
            name: "foo".to_string(),
            version: "1.0.0".to_string(),
            integrity: None,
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
            integrity: None,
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
            specifier: None,
        }],
    );

    LockfileGraph {
        importers,
        packages,
        ..Default::default()
    }
}

#[test]
fn test_detect_strategy() {
    let dir = tempfile::tempdir().unwrap();
    let strategy = Linker::detect_strategy(dir.path());
    // The probe resolves a same-FS success to the OS-specific `auto`
    // strategy and a cross-FS failure to `Copy`. On macOS the same-FS
    // strategy is `ReflinkAuto` (APFS clonefile, with the auto-only
    // hardlink-before-copy fallback), elsewhere `Hardlink`. Whether the
    // tempdir's FS supports the same-mount link depends on the runner, so
    // accept the same-FS strategy or `Copy`, but reject the *other* OS's
    // same-FS strategy — that would mean the cfg gate resolved on the
    // wrong target. The probe must never yield the plain `Reflink`
    // explicit selections use.
    match strategy {
        LinkStrategy::Copy => {}
        LinkStrategy::Reflink => {
            panic!("`auto` probe must resolve same-FS to ReflinkAuto, never plain Reflink")
        }
        #[cfg(target_os = "macos")]
        LinkStrategy::ReflinkAuto => {}
        #[cfg(target_os = "macos")]
        LinkStrategy::Hardlink => panic!("macOS `auto` must resolve same-FS to ReflinkAuto"),
        #[cfg(not(target_os = "macos"))]
        LinkStrategy::Hardlink => {}
        #[cfg(not(target_os = "macos"))]
        LinkStrategy::ReflinkAuto => panic!("non-macOS `auto` must resolve same-FS to Hardlink"),
    }
}

// Representative dep_paths exercising every branch of
// `dep_path_to_filename`: plain, scoped (`/` → `+`), peer-context
// (parens flatten to `_`), uppercase (forces the BLAKE3 short-hash),
// and a long peer graph (overflows max_length → truncate + hash).
const ENCODE_FIXTURES: &[&str] = &[
    "foo@1.0.0",
    "@scope/bar@2.0.0",
    "baz@3.0.0(react@18.2.0)",
    "@ng/Core@17.0.0",
    "@fig/eslint-config-autocomplete@2.0.0(@typescript-eslint+eslint-plugin@7.18.0(@typescript-eslint+parser@7.18.0(eslint@8.57.1))(eslint@8.57.1))(@typescript-eslint+parser@7.18.0(eslint@8.57.1))(@withfig+eslint-plugin-fig-linter@1.4.1)(eslint@8.57.1)(eslint-plugin-compat@4.2.0(eslint@8.57.1))(typescript@5.9.3)",
];

// The link step's serial pre-pass now computes each package's local
// `.aube/<entry>` name and its virtual-store subdir once and threads
// them into the par_iter (and on into `ensure_in_virtual_store`),
// replacing what used to be 2-3 redundant `dep_path_to_filename`
// encodes per package. The hoist is only output-preserving if the
// value carried forward is byte-identical to what each eliminated
// recompute site would have produced.
//
// The eliminated sites all bottomed out at the SAME primitive
// composition: the local `.aube/` link name was
// `dep_path_to_filename(dep_path, max)`, and the shared-store target
// (the par_iter's `global_entry` and the now-removed `subdir` encode
// inside the public `ensure_in_virtual_store`) was
// `dep_path_to_filename(hashes.hashed_dep_path(dep_path), max)`. So the
// non-vacuous check is to recompute each carried value INDEPENDENTLY
// from `dep_path_to_filename` (and `GraphHashes::hashed_dep_path`)
// directly — NOT by re-calling the very wrapper under test — and assert
// the linker's `aube_dir_entry_name` / `virtual_store_subdir` outputs
// equal it. A `dep_path_to_filename(dep_path, max)` is what the linker
// builds at the eliminated `aube_dir.join(self.aube_dir_entry_name(..))`
// and `self.virtual_store.join(self.virtual_store_subdir(..))` sites, so
// if the hoist ever carried a value that diverged from that primitive,
// these fail.

fn linker_for_encode_test(dir: &Path, hashes: Option<GraphHashes>) -> Linker {
    let store = Store::at(dir.join("store/files"));
    let mut linker = Linker::new(&store, LinkStrategy::Copy);
    if let Some(h) = hashes {
        linker = linker.with_graph_hashes(h);
    }
    linker
}

#[test]
fn precomputed_entry_name_and_subdir_match_recompute_unhashed() {
    let dir = tempfile::tempdir().unwrap();
    let linker = linker_for_encode_test(dir.path(), None);

    for dep_path in ENCODE_FIXTURES {
        // The values the pre-pass carries forward into the par_iter and
        // on into `ensure_in_virtual_store_with_subdir`.
        let precomputed_entry = linker.aube_dir_entry_name(dep_path);
        let precomputed_subdir = linker.virtual_store_subdir(dep_path);

        // Independent recompute of what the eliminated recompute sites
        // produced: both the `.aube/` link name and (in the unhashed
        // mode, where `hashed_dep_path` is the identity) the shared-store
        // subdir bottom out at the same bare-dep_path encode. Built from
        // the primitive directly, NOT by re-calling the linker wrapper,
        // so this catches the hoist carrying any value that diverged from
        // what the original `aube_dir.join(aube_dir_entry_name(..))` /
        // `virtual_store.join(virtual_store_subdir(..))` sites encoded.
        let recompute = dep_path_to_filename(dep_path, DEFAULT_VIRTUAL_STORE_DIR_MAX_LENGTH);
        assert_eq!(
            precomputed_entry, recompute,
            "entry name diverged from the bare-dep_path encode for {dep_path}"
        );
        assert_eq!(
            precomputed_subdir, recompute,
            "unhashed subdir diverged from the bare-dep_path encode for {dep_path}"
        );

        // Cross-check: with no hash fold the two carried values must
        // coincide, so a hoist that swapped entry for subdir (or vice
        // versa) in the unhashed path would still produce correct output
        // here — the hashed test below is what pins their separation.
        assert_eq!(
            precomputed_entry, precomputed_subdir,
            "entry name and subdir must coincide in the unhashed mode for {dep_path}"
        );
    }
}

#[test]
fn precomputed_subdir_matches_recompute_with_graph_hashes() {
    // With graph hashes installed, `virtual_store_subdir` folds the
    // per-dep_path hash into the leaf before encoding, so it diverges
    // from `aube_dir_entry_name` (which never applies the hash). The
    // hoist carries the *subdir* (hashed) into `ensure_in_virtual_store`
    // and the *entry name* (unhashed) into the local `.aube/` link —
    // mixing them up would be a behavior change. Pin that each carried
    // value matches its independent primitive recompute and that the two
    // are distinct under hashing.
    let dir = tempfile::tempdir().unwrap();
    let mut node_hash = std::collections::BTreeMap::new();
    for (i, dep_path) in ENCODE_FIXTURES.iter().enumerate() {
        // A deterministic non-empty hex hash per dep_path.
        node_hash.insert(
            (*dep_path).to_string(),
            format!("{:016x}{:016x}", 0x0123_4567_89ab_cdefu64, i as u64),
        );
    }
    let hashes = GraphHashes { node_hash };
    let linker = linker_for_encode_test(dir.path(), Some(hashes.clone()));

    for dep_path in ENCODE_FIXTURES {
        let entry = linker.aube_dir_entry_name(dep_path);
        let subdir = linker.virtual_store_subdir(dep_path);

        // Independent recompute of the eliminated sites: the `.aube/`
        // link name is the bare-dep_path encode, while the shared-store
        // subdir is the encode of the hash-folded dep_path. Both built
        // from the primitives directly (`dep_path_to_filename` and
        // `hashed_dep_path`), NOT by re-calling the wrappers under test.
        let entry_recompute = dep_path_to_filename(dep_path, DEFAULT_VIRTUAL_STORE_DIR_MAX_LENGTH);
        let subdir_recompute = dep_path_to_filename(
            &hashes.hashed_dep_path(dep_path),
            DEFAULT_VIRTUAL_STORE_DIR_MAX_LENGTH,
        );
        assert_eq!(
            entry, entry_recompute,
            "entry name diverged from the bare-dep_path encode for {dep_path}"
        );
        assert_eq!(
            subdir, subdir_recompute,
            "hashed subdir diverged from the hash-folded encode for {dep_path}"
        );

        // And the hash genuinely makes the subdir differ from the entry
        // name, so the two values are not interchangeable — proving the
        // hoist must carry them separately. For short names the subdir
        // gains a visible `-<hex>` leaf suffix the entry lacks; for the
        // long peer-graph fixture the suffix is truncated off, but the
        // entry and subdir still differ because the BLAKE3 short-hash is
        // computed over different inputs (the hash-folded path vs. the
        // bare one), so the trailing hash diverges either way.
        assert_ne!(
            entry, subdir,
            "graph hash should make subdir differ from entry name for {dep_path}"
        );
    }
}

#[test]
fn a_package_gets_the_other_version_of_itself_that_it_depends_on() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::at(dir.path().join("store/files"));
    let index = |files: &[(&str, &str)]| {
        let import = |(path, text): &(&str, &str)| {
            let stored = store.import_bytes(text.as_bytes(), false).unwrap();
            (path.to_string(), stored)
        };
        PackageIndex::from_iter(files.iter().map(import))
    };
    let mut graph = LockfileGraph::default();
    let mut indices = BTreeMap::new();
    // `kit` ships the version that it depends on.
    for (name, shipped) in [
        ("lib", None),
        ("@acme/lib", None),
        ("kit", Some(("node_modules/kit/index.js", "shipped"))),
    ] {
        for (version, dependency) in [("1.0.0", Some("1.1.0")), ("1.1.0", None)] {
            let dep_path = format!("{name}@{version}");
            let shipped = dependency.and(shipped);
            let files: Vec<_> = [("index.js", version)].into_iter().chain(shipped).collect();
            indices.insert(dep_path.clone(), index(&files));
            let dependency = dependency.map(|version| (name.to_string(), version.to_string()));
            let package = LockedPackage {
                name: name.to_string(),
                version: version.to_string(),
                dependencies: dependency.into_iter().collect(),
                dep_path: dep_path.clone(),
                ..Default::default()
            };
            graph.packages.insert(dep_path, package);
        }
        let direct = DirectDep {
            name: name.to_string(),
            dep_path: format!("{name}@1.0.0"),
            dep_type: DepType::Production,
            specifier: None,
        };
        let importer = graph.importers.entry(".".to_string());
        importer.or_default().push(direct);
    }

    for shared_store in [true, false] {
        let project = dir.path().join(format!("project-{shared_store}"));
        std::fs::create_dir_all(&project).unwrap();
        let linker = Linker::new_with_gvs(&store, LinkStrategy::Copy, shared_store);
        let own = |name: &str| project.join("node_modules").join(name).join("node_modules");
        // The second time finds an entry without the link, as older versions left it.
        for round in 0..2 {
            linker.link_all(&project, &graph, &indices).unwrap();
            for (name, found) in [("lib", "1.1.0"), ("@acme/lib", "1.1.0"), ("kit", "shipped")] {
                let file = own(name).join(name).join("index.js");
                let text = std::fs::read_to_string(&file).unwrap_or_default();
                assert_eq!(text, found, "{name}, {shared_store}, {round}");
            }
            std::fs::remove_dir_all(own("lib")).unwrap();
        }
    }
}

/// `react_ujs@3.3.0` depends on `react_ujs@^2.7.1`, and nothing installed that. There is no
/// link to make then, and none that would get in the way of the package's own files.
#[test]
fn test_link_all_handles_self_referential_dep_at_different_version() {
    let dir = tempfile::tempdir().unwrap();
    let project_dir = dir.path().join("project");
    std::fs::create_dir_all(&project_dir).unwrap();

    let store = Store::at(dir.path().join("store/files"));

    let mut indices = BTreeMap::new();
    let host_index_js = store.import_bytes(b"/* react_ujs 3.3.0 */", false).unwrap();
    let host_pkg_json = store
        .import_bytes(b"{\"name\":\"react_ujs\",\"version\":\"3.3.0\"}", false)
        .unwrap();
    let mut host_index = PackageIndex::default();
    host_index.insert("index.js".to_string(), host_index_js);
    host_index.insert("package.json".to_string(), host_pkg_json);
    indices.insert("react_ujs@3.3.0".to_string(), host_index);

    let mut host_deps = BTreeMap::new();
    host_deps.insert("react_ujs".to_string(), "^2.7.1".to_string());

    let mut packages = BTreeMap::new();
    packages.insert(
        "react_ujs@3.3.0".to_string(),
        LockedPackage {
            name: "react_ujs".to_string(),
            version: "3.3.0".to_string(),
            integrity: None,
            dependencies: host_deps,
            dep_path: "react_ujs@3.3.0".to_string(),
            ..Default::default()
        },
    );

    let mut importers = BTreeMap::new();
    importers.insert(
        ".".to_string(),
        vec![DirectDep {
            name: "react_ujs".to_string(),
            dep_path: "react_ujs@3.3.0".to_string(),
            dep_type: DepType::Production,
            specifier: None,
        }],
    );

    let graph = LockfileGraph {
        importers,
        packages,
        ..Default::default()
    };

    let linker = Linker::new_with_gvs(&store, LinkStrategy::Copy, true);
    let stats = linker
        .link_all(&project_dir, &graph, &indices)
        .expect("install must succeed despite self-named dep");
    assert_eq!(stats.packages_linked, 1);
    let host = project_dir.join("node_modules/.aube/react_ujs@3.3.0/node_modules/react_ujs");
    let host_index = host.join("index.js");
    assert!(host_index.exists(), "host package files must be present");
    let link = host.join("node_modules/react_ujs");
    assert!(link.symlink_metadata().is_err(), "a link to nothing");
}

#[test]
fn test_ensure_in_aube_dir_handles_concurrent_same_dep_path() {
    const THREADS: usize = 16;

    let dir = tempfile::tempdir().unwrap();
    let project_dir = dir.path().join("project");
    let aube_dir = project_dir.join("node_modules/.aube");
    std::fs::create_dir_all(&aube_dir).unwrap();

    let store = Store::at(dir.path().join("store/files"));
    let mut index = PackageIndex::default();
    let pkg_json = store
        .import_bytes(b"{\"name\":\"debug\",\"version\":\"4.4.0\"}", false)
        .unwrap();
    index.insert("package.json".to_string(), pkg_json);
    for i in 0..128 {
        let stored = store
            .import_bytes(format!("module.exports = {i};").as_bytes(), false)
            .unwrap();
        index.insert(format!("files/{i}.js"), stored);
    }

    let pkg = LockedPackage {
        name: "debug".to_string(),
        version: "4.4.0".to_string(),
        integrity: None,
        dependencies: BTreeMap::new(),
        dep_path: "debug@4.4.0".to_string(),
        ..Default::default()
    };

    let linker = std::sync::Arc::new(Linker::new_with_gvs(&store, LinkStrategy::Copy, false));
    let index = std::sync::Arc::new(index);
    let pkg = std::sync::Arc::new(pkg);
    let aube_dir = std::sync::Arc::new(aube_dir);
    let barrier = std::sync::Arc::new(std::sync::Barrier::new(THREADS));

    let handles: Vec<_> = (0..THREADS)
        .map(|_| {
            let linker = linker.clone();
            let index = index.clone();
            let pkg = pkg.clone();
            let aube_dir = aube_dir.clone();
            let barrier = barrier.clone();
            std::thread::spawn(move || {
                barrier.wait();
                let mut stats = LinkStats::default();
                linker
                    .ensure_in_aube_dir(
                        &aube_dir,
                        "debug@4.4.0",
                        &aube_lockfile::LockfileGraph::default(),
                        &pkg,
                        &index,
                        &mut stats,
                        None,
                    )
                    .expect("duplicate materialization should be idempotent");
                stats
            })
        })
        .collect();

    let stats = handles.into_iter().map(|h| h.join().unwrap()).fold(
        LinkStats::default(),
        |mut total, stats| {
            total.packages_linked += stats.packages_linked;
            total.packages_cached += stats.packages_cached;
            total.files_linked += stats.files_linked;
            total
        },
    );

    assert_eq!(stats.packages_linked, 1);
    assert_eq!(stats.packages_cached, THREADS - 1);
    assert_eq!(stats.files_linked, index.len());
    assert!(
        aube_dir
            .join("debug@4.4.0/node_modules/debug/files/127.js")
            .exists(),
        "winning materialization must be usable"
    );
    assert!(
        std::fs::read_dir(aube_dir.as_ref())
            .unwrap()
            .all(|entry| !entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with(".tmp-")),
        "losing staging directories must be cleaned up"
    );
}

#[test]
fn test_link_all_creates_pnpm_virtual_store() {
    let dir = tempfile::tempdir().unwrap();
    let project_dir = dir.path().join("project");
    std::fs::create_dir_all(&project_dir).unwrap();

    let (store, indices) = setup_store_with_files(dir.path());
    let linker = Linker::new_with_gvs(&store, LinkStrategy::Copy, true).with_hoist(false);
    let graph = make_graph();

    let stats = linker.link_all(&project_dir, &graph, &indices).unwrap();

    // .aube virtual store should exist
    assert!(project_dir.join("node_modules/.aube").exists());

    // With hidden hoist disabled, .aube/foo@1.0.0 is a symlink to the global virtual store.
    let aube_foo = project_dir.join("node_modules/.aube/foo@1.0.0");
    assert!(aube_foo.symlink_metadata().unwrap().is_symlink());

    // foo@1.0.0 content should be accessible through the symlink
    let foo_in_pnpm = project_dir.join("node_modules/.aube/foo@1.0.0/node_modules/foo/index.js");
    assert!(foo_in_pnpm.exists());
    assert_eq!(
        std::fs::read_to_string(&foo_in_pnpm).unwrap(),
        "module.exports = 'foo';"
    );

    // bar@2.0.0 should also be accessible
    let bar_in_pnpm = project_dir.join("node_modules/.aube/bar@2.0.0/node_modules/bar/index.js");
    assert!(bar_in_pnpm.exists());

    assert_eq!(stats.packages_linked, 2);
    assert!(stats.files_linked >= 3); // foo has 2 files, bar has 1
}

#[test]
fn disk_materialize_makes_only_listed_package_a_real_dir_under_gvs() {
    // Under the global virtual store every `.aube/<dep>` is normally a symlink
    // into the shared store, so the package realpath escapes the project. A
    // package on the disk-materialize list must instead be a real
    // project-local directory (its realpath back inside the project) so Node's
    // upward walk from inside it reaches a consumer-installed, undeclared
    // backend at the project root — while every OTHER package stays a symlink.
    let dir = tempfile::tempdir().unwrap();
    let project_dir = dir.path().join("project");
    std::fs::create_dir_all(&project_dir).unwrap();

    let (store, indices) = setup_store_with_files(dir.path());
    let linker = Linker::new_with_gvs(&store, LinkStrategy::Copy, true)
        .with_hoist(false)
        .with_disk_materialize(&["foo".to_string()]);
    let graph = make_graph();

    linker.link_all(&project_dir, &graph, &indices).unwrap();

    // foo is disk-materialized: a real directory, not a shared-store symlink,
    // with its files materialized project-local.
    let aube_foo = project_dir.join("node_modules/.aube/foo@1.0.0");
    let foo_is_symlink = aube_foo
        .symlink_metadata()
        .unwrap()
        .file_type()
        .is_symlink();
    assert!(
        !foo_is_symlink,
        "disk-materialized foo must be a real dir, not a global-store symlink"
    );
    assert_eq!(
        std::fs::read_to_string(aube_foo.join("node_modules/foo/index.js")).unwrap(),
        "module.exports = 'foo';"
    );
    // foo's declared dep still resolves through the sibling symlink inside it.
    assert!(
        aube_foo
            .join("node_modules/bar")
            .symlink_metadata()
            .unwrap()
            .file_type()
            .is_symlink(),
        "foo's transitive dep must remain a sibling symlink"
    );

    // bar is unlisted: it stays a global-virtual-store symlink.
    assert!(
        project_dir
            .join("node_modules/.aube/bar@2.0.0")
            .symlink_metadata()
            .unwrap()
            .file_type()
            .is_symlink(),
        "an unlisted package must stay a global-virtual-store symlink"
    );

    // The top-level entry resolves foo's content regardless.
    assert_eq!(
        std::fs::read_to_string(project_dir.join("node_modules/foo/index.js")).unwrap(),
        "module.exports = 'foo';"
    );
}

// The workspace twin of the test above, and the second time this exact
// duplication has cost a release: `link_all` and `link_workspace` carried
// near-duplicate step-1 GVS-populate loops, so a fix landing in one silently
// skipped the other. nub#566/#576 was the `EntryState::Stale` arm; nub#711 is
// the disk-materialize branch, which existed ONLY in `link_all` — so resolving
// a single workspace member disabled the disk-materialize eject classes at once
// (type-phantom nub#450/#452, undeclared-phantom, project-context nub#457).
// Legacy-vite (nub#315) rides `project_local_dep_paths`, which the workspace
// loop already honored. Both loops now share one `gvs_populate_entry` body;
// this test is what holds the workspace half to it.
#[test]
fn disk_materialize_ejects_under_gvs_in_a_workspace_too() {
    let dir = tempfile::tempdir().unwrap();
    let root_dir = dir.path().join("workspace");
    std::fs::create_dir_all(&root_dir).unwrap();

    let (store, indices) = setup_store_with_files(dir.path());
    let linker = Linker::new_with_gvs(&store, LinkStrategy::Copy, true)
        .with_hoist(false)
        .with_disk_materialize(&["foo".to_string()]);

    // One resolved member is the whole trigger: `has_workspace` flips true, the
    // install routes to `link_workspace`, and pre-fix the eject stopped happening.
    let mut graph = make_graph();
    let root_deps = graph.importers.get(".").cloned().unwrap_or_default();
    graph.importers.insert("packages/a".to_string(), root_deps);

    linker
        .link_workspace(&root_dir, &graph, &indices, &BTreeMap::new())
        .unwrap();

    // foo is on the list: a real project-local dir, so its realpath stays inside
    // the project and TypeScript's/Node's upward walk re-enters it.
    let aube_foo = root_dir.join("node_modules/.aube/foo@1.0.0");
    assert!(
        !aube_foo
            .symlink_metadata()
            .unwrap()
            .file_type()
            .is_symlink(),
        "disk-materialized foo must be a real dir in a workspace too, not a global-store symlink"
    );
    assert_eq!(
        std::fs::read_to_string(aube_foo.join("node_modules/foo/index.js")).unwrap(),
        "module.exports = 'foo';"
    );

    // The bound still holds: an unlisted package stays symlinked, so the eject
    // is per-package and GVS sharing survives for everything else.
    assert!(
        root_dir
            .join("node_modules/.aube/bar@2.0.0")
            .symlink_metadata()
            .unwrap()
            .file_type()
            .is_symlink(),
        "an unlisted package must stay a global-virtual-store symlink"
    );
}

#[test]
fn disk_materialize_keeps_store_copy_so_store_resident_dependents_dont_orphan() {
    // Orphan-safety regression (the shipped @storybook/builder-webpack5 ←
    // @storybook/react-webpack5 class). The graph is root → foo → bar; here bar
    // is disk-materialized while foo stays a store symlink. foo reaches bar
    // through its store entry's sibling symlink, which targets
    // `<store>/<subdir(bar)>/node_modules/bar`. If the disk-materialize branch
    // only wrote bar's project-local real dir and skipped bar's store copy, that
    // sibling would dangle — the exact orphan the builder-webpack5 case hit. The
    // fix keeps bar's store copy at its subdir IN ADDITION to the project-local
    // dir; assert BOTH the store copy and the dependent's resolved sibling.
    let dir = tempfile::tempdir().unwrap();
    let project_dir = dir.path().join("project");
    std::fs::create_dir_all(&project_dir).unwrap();

    let (store, indices) = setup_store_with_files(dir.path());
    let linker = Linker::new_with_gvs(&store, LinkStrategy::Copy, true)
        .with_hoist(false)
        .with_disk_materialize(&["bar".to_string()]);
    let graph = make_graph(); // root -> foo -> bar

    linker.link_all(&project_dir, &graph, &indices).unwrap();

    // bar is disk-materialized: a real project-local dir.
    let aube_bar = project_dir.join("node_modules/.aube/bar@2.0.0");
    assert!(
        !aube_bar
            .symlink_metadata()
            .unwrap()
            .file_type()
            .is_symlink(),
        "disk-materialized bar must be a real project-local dir"
    );

    // The orphan-safety invariant: bar's store copy still exists at exactly the
    // subdir a store-resident dependent's sibling symlink points at.
    let bar_store_copy = store
        .virtual_store_dir()
        .join(linker.virtual_store_subdir("bar@2.0.0"))
        .join("node_modules/bar/index.js");
    assert_eq!(
        std::fs::read_to_string(&bar_store_copy).unwrap(),
        "module.exports = 'bar';",
        "disk-materialized bar's store copy must remain at its subdir so a \
         store-resident dependent's sibling symlink still resolves"
    );

    // End-to-end: foo (store-resident) resolves bar through its sibling symlink.
    // `.aube/foo@1.0.0` is a store symlink; its `node_modules/bar` sibling must
    // resolve all the way to bar's content — not dangle.
    let foo_sibling_bar =
        project_dir.join("node_modules/.aube/foo@1.0.0/node_modules/bar/index.js");
    assert_eq!(
        std::fs::read_to_string(&foo_sibling_bar).unwrap(),
        "module.exports = 'bar';",
        "store-resident foo's sibling to disk-materialized bar must resolve (no orphan)"
    );
}

/// One run seldom hits the race, so the workspace is linked many times over.
#[test]
fn a_name_in_several_sections_of_a_member_gets_one_link() {
    let dir = tempfile::tempdir().unwrap();
    let (store, indices) = setup_store_with_files(dir.path());
    let linker = Linker::new(&store, LinkStrategy::Copy);
    let mut graph = make_graph();
    let row = graph.root_deps()[0].clone();
    let rows = [DepType::Production, DepType::Dev, DepType::Optional].map(|dep_type| DirectDep {
        dep_type,
        ..row.clone()
    });
    graph
        .importers
        .insert("packages/a".to_string(), rows.to_vec());

    for run in 0..100 {
        let root_dir = dir.path().join(run.to_string());
        std::fs::create_dir_all(root_dir.join("packages/a")).unwrap();
        let stats = linker
            .link_workspace(&root_dir, &graph, &indices, &BTreeMap::new())
            .unwrap_or_else(|e| panic!("run {run}: {e}"));

        assert_eq!(stats.top_level_linked, 2, "run {run}: the root's and a's");
        assert!(root_dir.join("packages/a/node_modules/foo").exists());
    }
}

/// Graph where the root declares `foo` and `bar` as siblings and `foo` declares
/// NOTHING — so `bar` is a pure phantom target of `foo` (foo imports it without
/// declaring it). Reuses the foo@1.0.0 / bar@2.0.0 store indices from
/// `setup_store_with_files`.
fn make_graph_phantom() -> LockfileGraph {
    let mut packages = BTreeMap::new();
    packages.insert(
        "foo@1.0.0".to_string(),
        LockedPackage {
            name: "foo".to_string(),
            version: "1.0.0".to_string(),
            dependencies: BTreeMap::new(),
            dep_path: "foo@1.0.0".to_string(),
            ..Default::default()
        },
    );
    packages.insert(
        "bar@2.0.0".to_string(),
        LockedPackage {
            name: "bar".to_string(),
            version: "2.0.0".to_string(),
            dependencies: BTreeMap::new(),
            dep_path: "bar@2.0.0".to_string(),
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
                specifier: None,
            },
            DirectDep {
                name: "bar".to_string(),
                dep_path: "bar@2.0.0".to_string(),
                dep_type: DepType::Production,
                specifier: None,
            },
        ],
    );
    LockfileGraph {
        importers,
        packages,
        ..Default::default()
    }
}

#[test]
fn collective_hidden_hoist_over_ejected_set_resolves_undeclared_phantom_under_gvs() {
    // The collective project-local hidden hoist tree. Under GVS an ejected
    // (disk-materialized) package is a real project-local dir, so Node's upward
    // node_modules walk from inside it passes through `.aube/node_modules/`.
    // Building that tree over the graph lets the ejected `foo` resolve its
    // UNDECLARED phantom `bar` (a sibling at the project root here) via the
    // walk-up — the detection-free, blanket successor to per-importer hoisting.
    let dir = tempfile::tempdir().unwrap();
    let project_dir = dir.path().join("project");
    std::fs::create_dir_all(&project_dir).unwrap();

    let (store, indices) = setup_store_with_files(dir.path());
    let linker = Linker::new_with_gvs(&store, LinkStrategy::Copy, true)
        .with_hoist(false)
        .with_disk_materialize(&["foo".to_string()]);

    linker
        .link_all(&project_dir, &make_graph_phantom(), &indices)
        .unwrap();

    // foo is ejected: a real project-local dir (its realpath is in the project,
    // so its walk-up reaches `.aube/node_modules/`).
    let aube_foo = project_dir.join("node_modules/.aube/foo@1.0.0");
    assert!(
        !aube_foo
            .symlink_metadata()
            .unwrap()
            .file_type()
            .is_symlink(),
        "disk-materialized foo must be a real project-local dir"
    );

    // The collective hidden tree exists and carries the phantom target `bar`,
    // resolving all the way to bar's content — so foo's undeclared `require('bar')`
    // succeeds via the walk-up. foo lists itself in the blanket tree too.
    let hidden = project_dir.join("node_modules/.aube/node_modules");
    assert!(
        hidden.join("bar").symlink_metadata().unwrap().is_symlink(),
        "collective tree must carry the phantom target bar"
    );
    assert_eq!(
        std::fs::read_to_string(hidden.join("bar/index.js")).unwrap(),
        "module.exports = 'bar';",
        "the phantom target resolves to bar's real content through the tree"
    );
    assert!(
        hidden.join("foo").symlink_metadata().unwrap().is_symlink(),
        "the blanket collective tree lists every non-local package, incl. foo"
    );

    // #6 safety: the tree is project-local ONLY — the shared store carries no
    // hidden tree (its bare-name aliases would be cross-project-mutable state).
    assert!(
        store
            .virtual_store_dir()
            .join("node_modules")
            .symlink_metadata()
            .is_err(),
        "no hidden hoist tree may live in the shared global store (#6)"
    );

    // Isolation: bar stays a shared-store symlink (its realpath escapes the
    // project), so bar's own walk-up ascends the store and never reaches this
    // project-local tree — only the ejected foo consumes it.
    assert!(
        project_dir
            .join("node_modules/.aube/bar@2.0.0")
            .symlink_metadata()
            .unwrap()
            .file_type()
            .is_symlink(),
        "the symlinked majority (bar) stays a shared-store symlink, off this walk-up"
    );
}

#[test]
fn no_collective_hidden_hoist_when_ejected_set_empty_under_gvs() {
    // The collective tree is gated on a non-empty disk-materialize (ejected)
    // set. With none, plain GVS has no project-local-realpath consumer, so no
    // tree is built — the pass stays byte-for-byte the swept-empty behavior
    // (and standalone aube, whose disk-materialize is always empty, is
    // unaffected).
    let dir = tempfile::tempdir().unwrap();
    let project_dir = dir.path().join("project");
    std::fs::create_dir_all(&project_dir).unwrap();

    let (store, indices) = setup_store_with_files(dir.path());
    let linker = Linker::new_with_gvs(&store, LinkStrategy::Copy, true).with_hoist(false);

    linker
        .link_all(&project_dir, &make_graph(), &indices)
        .unwrap();

    assert!(
        project_dir
            .join("node_modules/.aube/node_modules")
            .symlink_metadata()
            .is_err(),
        "no collective tree without an ejected set"
    );
}

#[test]
fn selected_package_materializes_locally_while_dependencies_keep_using_gvs() {
    let dir = tempfile::tempdir().unwrap();
    let project_dir = dir.path().join("project");
    std::fs::create_dir_all(&project_dir).unwrap();

    let (store, indices) = setup_store_with_files(dir.path());
    let graph = make_graph();
    Linker::new_with_gvs(&store, LinkStrategy::Copy, true)
        .with_hoist(false)
        .link_all(&project_dir, &graph, &indices)
        .unwrap();
    let initial_foo = project_dir.join("node_modules/.aube/foo@1.0.0");
    assert!(
        std::fs::read_link(&initial_foo).is_ok(),
        "fixture should start with an existing GVS symlink"
    );

    let linker = Linker::new_with_gvs(&store, LinkStrategy::Copy, true)
        .with_hoist(false)
        .with_project_local_dep_paths(["foo@1.0.0".to_string()]);
    linker.link_all(&project_dir, &graph, &indices).unwrap();

    let aube_dir = project_dir.join("node_modules/.aube");
    let foo = aube_dir.join("foo@1.0.0");
    let bar = aube_dir.join("bar@2.0.0");
    assert!(foo.is_dir());
    assert!(
        std::fs::read_link(&foo).is_err(),
        "selected package must be a real project-local directory"
    );
    assert!(
        std::fs::read_link(&bar).is_ok(),
        "unselected dependency must remain linked to the GVS"
    );
    assert_eq!(
        std::fs::read_to_string(foo.join("node_modules/foo/index.js")).unwrap(),
        "module.exports = 'foo';"
    );

    let second = linker.link_all(&project_dir, &graph, &indices).unwrap();
    assert_eq!(second.packages_linked, 0);
    assert_eq!(second.packages_cached, 2);
}

/// `foo@1.0.0`, keyed the same whatever its edge to `bar` is, and both `bar`s.
fn graph_with_foo_edge(bar: Option<&str>) -> LockfileGraph {
    let package = |name: &str, version: &str, dependencies| {
        (
            format!("{name}@{version}"),
            LockedPackage {
                name: name.to_string(),
                version: version.to_string(),
                dependencies,
                dep_path: format!("{name}@{version}"),
                ..Default::default()
            },
        )
    };
    let foo_deps = bar
        .map(|version| ("bar".to_string(), version.to_string()))
        .into_iter()
        .collect();
    let direct = |name: &str, dep_path: &str| DirectDep {
        name: name.to_string(),
        dep_path: dep_path.to_string(),
        dep_type: DepType::Production,
        specifier: None,
    };
    let mut roots = vec![direct("foo", "foo@1.0.0")];
    roots.extend(bar.map(|version| direct("bar", &format!("bar@{version}"))));
    LockfileGraph {
        importers: BTreeMap::from([(".".to_string(), roots)]),
        packages: BTreeMap::from([
            package("foo", "1.0.0", foo_deps),
            package("bar", "1.0.0", BTreeMap::new()),
            package("bar", "2.0.0", BTreeMap::new()),
        ]),
        ..Default::default()
    }
}

/// Moves and then drops `foo`'s edge across installs into one project, and
/// checks what `foo`'s own `require('bar')` finds each time.
fn assert_a_reused_entry_follows_its_edges(linker: &Linker, store: &Store, dir: &Path) {
    let project_dir = dir.join("project");
    std::fs::create_dir_all(&project_dir).unwrap();
    let foo_index = package_index(store, r#"{"name":"foo"}"#, "module.exports = 'foo';");
    let indices = BTreeMap::from([
        ("foo@1.0.0".to_string(), foo_index),
        (
            "bar@1.0.0".to_string(),
            package_index(store, r#"{"name":"bar"}"#, "module.exports = 'bar 1';"),
        ),
        (
            "bar@2.0.0".to_string(),
            package_index(store, r#"{"name":"bar"}"#, "module.exports = 'bar 2';"),
        ),
    ]);
    let foo_nm = project_dir.join("node_modules/.aube/foo@1.0.0/node_modules");
    let bar_from_foo = foo_nm.join("bar/index.js");

    for (version, expected) in [("1.0.0", "bar 1"), ("2.0.0", "bar 2")] {
        linker
            .link_all(&project_dir, &graph_with_foo_edge(Some(version)), &indices)
            .unwrap();
        assert!(
            std::fs::read_to_string(&bar_from_foo)
                .unwrap()
                .contains(expected),
            "foo's edge at {version} must find {expected}"
        );
    }

    linker
        .link_all(&project_dir, &graph_with_foo_edge(None), &indices)
        .unwrap();
    assert!(
        foo_nm.join("bar").symlink_metadata().is_err(),
        "a dropped edge must not leave its link behind"
    );
    assert!(
        foo_nm.join("foo/index.js").exists(),
        "the package's own files stay"
    );
}

#[test]
fn a_per_project_entry_follows_its_edges_across_installs() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::at(dir.path().join("store/files"));
    let linker = Linker::new_with_gvs(&store, LinkStrategy::Copy, false).with_hoist(false);
    assert_a_reused_entry_follows_its_edges(&linker, &store, dir.path());
}

#[test]
fn an_ejected_entry_follows_its_edges_across_installs() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::at(dir.path().join("store/files"));
    let linker = Linker::new_with_gvs(&store, LinkStrategy::Copy, true)
        .with_hoist(false)
        .with_disk_materialize(&["foo".to_string()]);
    assert_a_reused_entry_follows_its_edges(&linker, &store, dir.path());
}

#[test]
fn a_selected_local_entry_follows_its_edges_across_installs() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::at(dir.path().join("store/files"));
    let linker = Linker::new_with_gvs(&store, LinkStrategy::Copy, true)
        .with_hoist(false)
        .with_project_local_dep_paths(["foo@1.0.0".to_string()]);
    assert_a_reused_entry_follows_its_edges(&linker, &store, dir.path());
}

#[test]
fn a_copy_that_is_to_be_replaced_makes_way_for_a_new_one() {
    type Layout = fn(Linker) -> Linker;
    let layouts: [(&str, bool, Layout); 4] = [
        ("own copies", false, |linker| linker),
        ("shared store", true, |linker| linker),
        ("ejected", true, |linker| {
            linker.with_disk_materialize(&["foo".to_string()])
        }),
        ("kept in the project", true, |linker| {
            linker.with_project_local_dep_paths(["foo@1.0.0".to_string()])
        }),
    ];
    let cases = layouts.iter().flat_map(|layout| {
        [(false, true), (true, true), (false, false), (true, false)].map(|case| (layout, case))
    });
    for (&(name, gvs, layout), (workspace, in_project)) in cases {
        let what = format!("{name}, workspace: {workspace}, in the project too: {in_project}");
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("project");
        std::fs::create_dir_all(&project).unwrap();
        let (store, indices) = setup_store_with_files(dir.path());
        let linker = Linker::new_with_gvs(&store, LinkStrategy::Copy, gvs).with_hoist(false);
        let linker = layout(linker);
        let link = || {
            let graph = make_graph();
            if workspace {
                linker.link_workspace(&project, &graph, &indices, &BTreeMap::new())
            } else {
                linker.link_all(&project, &graph, &indices)
            }
            .unwrap();
        };
        link();
        let aube_dir = project.join("node_modules/.aube");
        let mut stores = vec![store.virtual_store_dir()];
        if in_project {
            stores.push(aube_dir.clone());
            store.set_project_copies(move || aube_store::entries_in(&aube_dir).collect());
        }
        let copies = stores.iter().flat_map(|dir| {
            [("foo@1.0.0", "foo"), ("bar@2.0.0", "bar")]
                .map(|(entry, name)| dir.join(format!("{entry}/node_modules/{name}/index.js")))
        });
        let copies: Vec<_> = copies.filter(|file| file.exists()).collect();
        assert_eq!(copies.is_empty(), !gvs && !in_project, "{what}");
        for file in &copies {
            std::fs::write(file, "damaged").unwrap();
        }

        store.replace_copies("foo@1.0.0");
        link();
        for file in &copies {
            let expected = match file.ends_with("foo/index.js") {
                true => "module.exports = 'foo';",
                false => "damaged",
            };
            let content = std::fs::read_to_string(file).unwrap();
            assert_eq!(content, expected, "{what}: {}", file.display());
            let entry = file.ancestors().nth(3).unwrap();
            assert!(aube_store::copy_stays(entry), "{what}");
        }
    }
}

const FOO_PATCH: &str = "diff --git a/index.js b/index.js
--- a/index.js
+++ b/index.js
@@ -1 +1 @@
-module.exports = 'foo';
\\ No newline at end of file
+module.exports = 'patched';
\\ No newline at end of file
";

/// The files of a copy aren't always the store's, so a look at those doesn't tell what happened
/// to these.
#[test]
fn a_shared_copy_is_looked_at_once_after_the_first_start_of_the_machine() {
    use std::time::{Duration, SystemTime};

    const FOO: &str = "module.exports = 'foo';";
    const PATCHED: &str = "module.exports = 'patched';";
    let now = SystemTime::now();
    let a_year = Duration::from_secs(365 * 86_400);
    for (case, copied, content, stays) in [
        ("whole", now - a_year, FOO, true),
        ("empty", now - a_year, "", false),
        ("from the future", now + a_year, "", false),
        ("empty since the start", now, "", true),
        ("built", now - a_year, "", true),
        ("patched", now - a_year, PATCHED, true),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("project");
        std::fs::create_dir_all(&project).unwrap();
        let (store, indices) = setup_store_with_files(dir.path());
        let patches = match case {
            "patched" => patch_of_foo(FOO_PATCH),
            _ => Default::default(),
        };
        let linker = Linker::new_with_gvs(&store, LinkStrategy::Copy, true)
            .with_hoist(false)
            .with_patches(patches);
        let link = || {
            linker.link_all(&project, &make_graph(), &indices).unwrap();
            std::fs::remove_dir_all(project.join("node_modules")).unwrap();
        };
        link();
        let entry = store.virtual_store_dir().join("foo@1.0.0");
        let package = entry.join("node_modules/foo");
        let file = package.join("index.js");
        let key = aube_store::tree_key("foo@1.0.0", &indices["foo@1.0.0"]);
        let in_tree = store.tree_path(&key).join("from the first install");
        std::fs::create_dir_all(&in_tree).unwrap();
        std::fs::write(&file, content).unwrap();
        if case == "built" {
            std::fs::write(crate::build_marker_path(&package, "foo"), "").unwrap();
        }
        aube_util::fs::set_date(&entry, copied).unwrap();

        link();
        let expected = if stays { content } else { FOO };
        assert_eq!(std::fs::read_to_string(&file).unwrap(), expected, "{case}");
        assert_eq!(in_tree.exists(), stays, "{case}");

        std::fs::write(&file, "").unwrap();
        link();
        let content = std::fs::read_to_string(&file).unwrap();
        assert_eq!(content, "", "{case}: looked at twice");
    }
}

/// While it lives, the entry can't be moved: on Windows because a file in it is open, elsewhere
/// because the linker is told so.
struct Held {
    #[cfg(windows)]
    _file: std::fs::File,
    #[cfg(not(windows))]
    entry: PathBuf,
}

impl Held {
    #[cfg(windows)]
    fn new(entry: PathBuf) -> Self {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_SHARE_READ: u32 = 1;
        let file = entry.join("node_modules/foo/package.json");
        let mut options = std::fs::OpenOptions::new();
        let _file = options.read(true).share_mode(FILE_SHARE_READ).open(file);
        let _file = _file.unwrap();
        Self { _file }
    }

    #[cfg(not(windows))]
    fn new(entry: PathBuf) -> Self {
        Self::with(entry, std::io::ErrorKind::PermissionDenied)
    }

    #[cfg(not(windows))]
    fn with(entry: PathBuf, error: std::io::ErrorKind) -> Self {
        let mut unmovable = crate::materialize::UNMOVABLE.lock().unwrap();
        unmovable.push((entry.clone(), error));
        Self { entry }
    }
}

#[cfg(not(windows))]
impl Drop for Held {
    fn drop(&mut self) {
        let mut unmovable = crate::materialize::UNMOVABLE.lock().unwrap();
        unmovable.retain(|(entry, _)| *entry != self.entry);
    }
}

/// A project whose copies are in the shared store with `gvs`, else its own, linked once: how
/// to link it again, its store, and its entry of `foo`.
fn linked(root: &Path, gvs: bool) -> (impl Fn() -> Result<LinkStats, Error>, Store, PathBuf) {
    let project = root.join("project");
    std::fs::create_dir_all(&project).unwrap();
    let (store, indices) = setup_store_with_files(root);
    let linker = Linker::new_with_gvs(&store, LinkStrategy::Copy, gvs).with_hoist(false);
    let aube_dir = project.join("node_modules/.aube");
    let link = move || linker.link_all(&project, &make_graph(), &indices);
    link().unwrap();
    let stores = if gvs {
        store.virtual_store_dir()
    } else {
        aube_dir.clone()
    };
    store.set_project_copies(move || aube_store::entries_in(&aube_dir).collect());
    (link, store, stores.join("foo@1.0.0"))
}

#[test]
fn a_copy_that_cannot_be_replaced_stays_only_if_it_is_whole() {
    type Change = fn(&Path);
    let changes: [(&str, bool, Change); 5] = [
        ("nothing", true, |_| {}),
        ("a file of its build", true, |package| {
            std::fs::create_dir(package.join("build")).unwrap();
            std::fs::write(package.join("build/addon.node"), "built").unwrap();
        }),
        ("another content", false, |package| {
            std::fs::write(package.join("index.js"), "damaged").unwrap();
        }),
        ("a lost file", false, |package| {
            std::fs::remove_file(package.join("index.js")).unwrap();
        }),
        ("a link to another package", false, |package| {
            let link = package.with_file_name("bar");
            aube_store::remove_entry(&link).unwrap();
            crate::sys::create_dir_link(package, &link).unwrap();
        }),
    ];
    for (gvs, (what, is_whole, change)) in [false, true]
        .into_iter()
        .flat_map(|gvs| changes.map(|change| (gvs, change)))
    {
        let what = format!("{what}, shared: {gvs}");
        let dir = tempfile::tempdir().unwrap();
        let (link, store, entry) = linked(dir.path(), gvs);
        let index_js = entry.join("node_modules/foo/index.js");
        change(index_js.parent().unwrap());
        let changed = std::fs::read(&index_js).ok();

        store.replace_copies("foo@1.0.0");
        let held = Held::new(entry.clone());
        let linked = link();
        assert_eq!(std::fs::read(&index_js).ok(), changed, "{what}");
        assert_eq!(aube_store::copy_stays(&entry), is_whole, "{what}");
        match linked {
            Ok(_) => assert!(is_whole, "{what}"),
            Err(Error::NotReplaced {
                package,
                path,
                help,
                ..
            }) => {
                assert!(!is_whole, "{what}");
                assert_eq!((package.as_str(), path), ("foo@1.0.0", entry.clone()));
                assert_eq!(help.is_some(), cfg!(windows));
            }
            Err(error) => panic!("{what}: {error}"),
        }

        drop(held);
        link().unwrap();
        let content = std::fs::read_to_string(&index_js).unwrap();
        assert_eq!(content, "module.exports = 'foo';", "{what}");
        assert!(aube_store::copy_stays(&entry), "{what}");
    }
}

/// Each place that needs a name in the virtual store for something else frees it this way.
#[cfg(unix)]
#[test]
fn an_entry_that_cannot_be_removed_is_an_error() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let (stores, entry) = (dir.path(), dir.path().join("foo@1.0.0"));
    std::fs::create_dir(&entry).unwrap();
    let allow = |mode| {
        std::fs::set_permissions(stores, std::fs::Permissions::from_mode(mode)).unwrap();
        std::fs::set_permissions(&entry, std::fs::Permissions::from_mode(mode)).unwrap();
    };
    let clear = || crate::sweep::clear_store_entry(&entry, &make_graph().packages["foo@1.0.0"]);

    allow(0o555);
    let cleared = clear();
    allow(0o755);
    let refused = matches!(&cleared, Err(Error::NotReplaced { path, .. }) if *path == entry);
    assert!(refused, "{cleared:?}");
    clear().unwrap();
    assert!(!entry.exists());
    clear().unwrap();
}

/// A folder in the lower layer of a container image can't be renamed, but its files can go.
#[cfg(not(windows))]
#[test]
fn a_damaged_copy_of_a_lower_layer_is_replaced() {
    for gvs in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let (link, store, entry) = linked(dir.path(), gvs);
        let index_js = entry.join("node_modules/foo/index.js");
        std::fs::write(&index_js, "damaged").unwrap();
        store.replace_copies("foo@1.0.0");
        let _held = Held::with(entry.clone(), std::io::ErrorKind::CrossesDevices);
        link().unwrap();
        let content = std::fs::read_to_string(&index_js).unwrap();
        assert_eq!(content, "module.exports = 'foo';", "shared: {gvs}");
        assert!(aube_store::copy_stays(&entry), "shared: {gvs}");
    }
}

/// The store finds the copies of a package by names that the linker gives them.
#[test]
fn the_copies_of_a_package_are_found_by_its_key_in_the_graph() {
    let key = "@scope/package@1.0.0-beta.1+build";
    let with_peers = format!("{key}(react@19.0.0)(react-dom@19.0.0(react@19.0.0))");
    let upper = "JSONStream@1.3.5";
    let dep_paths = [
        key,
        &with_peers,
        upper,
        "@scope/package@1.0.0",
        "other@1.0.0",
    ];
    for max_length in [34, 40, 60, DEFAULT_VIRTUAL_STORE_DIR_MAX_LENGTH] {
        for of in [key, upper] {
            let dir = tempfile::tempdir().unwrap();
            let store = Store::at(dir.path().join("store/files"));
            let entry = |dep_path: &str| {
                let name = dep_path_to_filename(dep_path, max_length);
                store.virtual_store_dir().join(name)
            };
            for dep_path in dep_paths {
                std::fs::create_dir_all(entry(dep_path)).unwrap();
            }

            store.replace_copies(of);
            for dep_path in dep_paths {
                let replaced = !aube_store::copy_stays(&entry(dep_path));
                if dep_path.starts_with(of) {
                    assert!(replaced, "{dep_path} cut to {max_length}");
                } else if max_length == DEFAULT_VIRTUAL_STORE_DIR_MAX_LENGTH {
                    assert!(!replaced, "{dep_path} is not {of}");
                }
            }
        }
    }
}

#[test]
fn workspace_selected_package_materializes_locally_while_dependencies_use_gvs() {
    let dir = tempfile::tempdir().unwrap();
    let project_dir = dir.path().join("project");
    std::fs::create_dir_all(project_dir.join("packages/app")).unwrap();

    let (store, indices) = setup_store_with_files(dir.path());
    let mut graph = make_graph();
    graph.importers.insert(
        "packages/app".to_string(),
        vec![DirectDep {
            name: "foo".to_string(),
            dep_path: "foo@1.0.0".to_string(),
            dep_type: DepType::Dev,
            specifier: None,
        }],
    );
    let workspace_dirs = BTreeMap::new();
    Linker::new_with_gvs(&store, LinkStrategy::Copy, true)
        .with_hoist(false)
        .link_workspace(&project_dir, &graph, &indices, &workspace_dirs)
        .unwrap();
    let aube_dir = project_dir.join("node_modules/.aube");
    assert!(std::fs::read_link(aube_dir.join("foo@1.0.0")).is_ok());

    let linker = Linker::new_with_gvs(&store, LinkStrategy::Copy, true)
        .with_hoist(false)
        .with_project_local_dep_paths(["foo@1.0.0".to_string()]);
    linker
        .link_workspace(&project_dir, &graph, &indices, &workspace_dirs)
        .unwrap();

    let foo = aube_dir.join("foo@1.0.0");
    let bar = aube_dir.join("bar@2.0.0");
    assert!(foo.is_dir());
    assert!(
        std::fs::read_link(&foo).is_err(),
        "selected workspace package must be project-local"
    );
    assert!(
        std::fs::read_link(&bar).is_ok(),
        "unselected workspace dependency must stay in the GVS"
    );
    assert!(
        project_dir
            .join("packages/app/node_modules/foo/index.js")
            .exists()
    );

    let second = linker
        .link_workspace(&project_dir, &graph, &indices, &workspace_dirs)
        .unwrap();
    assert_eq!(second.packages_linked, 0);
    assert_eq!(second.packages_cached, 2);
}

#[test]
fn test_link_file_fresh_reports_missing_cas_shard_and_invalidates_cache() {
    // Reproduces aubepkg/aube#393: a partially corrupt CAS leaves the
    // cached package index pointing at a missing shard. Materialize
    // must distinguish "source CAS file missing" from a generic ENOENT
    // and drop the stale index JSON so the next install re-imports
    // the tarball.
    let dir = tempfile::tempdir().unwrap();
    let project_dir = dir.path().join("project");
    std::fs::create_dir_all(&project_dir).unwrap();

    let (store, indices) = setup_store_with_files(dir.path());
    // Persist foo's index so invalidate_cached_index has something
    // to remove. Real installs save indices via the fetch path.
    let foo_index = indices.get("foo@1.0.0").unwrap();
    store.save_index("foo", "1.0.0", None, foo_index).unwrap();
    let cached_path = store.index_dir().join("foo@1.0.0.json");
    assert!(
        cached_path.exists(),
        "test setup: index cache must be written"
    );

    // Delete the CAS shard for foo's package.json (matches the
    // failure mode in #393 where one shard is missing while others
    // remain).
    let pkgjson_store_path = foo_index.get("package.json").unwrap().store_path.clone();
    std::fs::remove_file(&pkgjson_store_path).unwrap();

    let linker = Linker::new_with_gvs(&store, LinkStrategy::Copy, true);
    let graph = make_graph();
    let err = linker
        .link_all(&project_dir, &graph, &indices)
        .expect_err("link must fail when a referenced CAS shard is gone");
    assert!(
        matches!(&err, Error::MissingStoreFile { rel_path, .. } if rel_path == "package.json"),
        "expected MissingStoreFile {{ rel_path: \"package.json\" }}, got {err:?}"
    );

    // Side effect: cached index dropped, so the next install will
    // miss load_index and re-fetch instead of looping on the same
    // dead shard reference.
    assert!(
        !cached_path.exists(),
        "stale index cache must be invalidated on MissingStoreFile"
    );
}

#[test]
fn failed_materialize_leaves_no_entry_to_be_mistaken_for_a_complete_one() {
    // nubjs/nub#552. Step 1 of the non-GVS link used to materialize straight
    // into the final `.aube/<dep_path>` with no staging, and the parent-dir
    // pre-pass creates that directory BEFORE any file is linked. So a failure
    // partway through left a half-populated entry that every later run's
    // `if aube_entry.exists() { cached }` gate reported as already linked —
    // the tree never converged and `rm -rf node_modules` was the only fix.
    //
    // Any mid-materialize failure exercises the invariant; a missing CAS shard
    // is the one that reproduces deterministically. `PackageIndex` iterates in
    // hash order, so whether the good file links before the bad one is
    // unspecified — that does not matter, because the directory is created up
    // front either way.
    let dir = tempfile::tempdir().unwrap();
    let project_dir = dir.path().join("project");
    std::fs::create_dir_all(&project_dir).unwrap();

    let (store, indices) = setup_store_with_files(dir.path());
    let pkgjson_store_path = indices
        .get("foo@1.0.0")
        .unwrap()
        .get("package.json")
        .unwrap()
        .store_path
        .clone();
    std::fs::remove_file(&pkgjson_store_path).unwrap();

    // GVS off: the branch whose five call sites wrote directly into the final
    // entry. GVS-on packages were always staged through the shared store.
    let linker = Linker::new_with_gvs(&store, LinkStrategy::Copy, false);
    linker
        .link_all(&project_dir, &make_graph(), &indices)
        .expect_err("link must fail when a referenced CAS shard is gone");

    let entry = project_dir
        .join("node_modules/.aube")
        .join(dep_path_to_filename(
            "foo@1.0.0",
            DEFAULT_VIRTUAL_STORE_DIR_MAX_LENGTH,
        ));
    assert!(
        !entry.exists(),
        "a failed materialize must leave NO entry behind — {} survived, and the \
         next install's exists() gate would report this half-written package as \
         complete",
        entry.display()
    );
}

#[test]
#[cfg(unix)]
fn test_link_file_fresh_hardlink_short_circuits_when_source_missing() {
    // Hardlink path used to silently fall through to `std::fs::copy`
    // on ENOENT and emit a misleading "hardlink failed, falling back
    // to copy" trace, even though the real cause was the source
    // shard going missing. Short-circuit returns MissingStoreFile
    // directly so traces stay accurate.
    let dir = tempfile::tempdir().unwrap();
    let store = Store::at(dir.path().join("store/files"));
    let stored = store.import_bytes(b"hello", false).unwrap();
    // Capture the path before we move `stored` into link_file_fresh.
    let store_path = stored.store_path.clone();
    std::fs::remove_file(&store_path).unwrap();

    let dst_dir = dir.path().join("dst");
    std::fs::create_dir_all(&dst_dir).unwrap();
    let dst = dst_dir.join("hello.txt");

    let linker = Linker::new_with_gvs(&store, LinkStrategy::Hardlink, true);
    let err = linker
        .link_file_fresh(&stored, "hello.txt", &dst, None)
        .expect_err("source missing must fail");
    assert!(
        matches!(
            &err,
            Error::MissingStoreFile { store_path: p, rel_path } if p == &store_path && rel_path == "hello.txt"
        ),
        "expected MissingStoreFile from Hardlink branch, got {err:?}"
    );
}

/// RAII guard that serializes `FORCE_REFLINK_FAILURE` across the parallel
/// test runner and always restores the flag — even if the body panics.
///
/// `FORCE_REFLINK_FAILURE` is a process-wide `AtomicBool`, so two reflink
/// fallback tests running concurrently could otherwise observe each other's
/// `store(false)` mid-`link_file_fresh` (a reflink-capable FS would then take
/// the real clonefile path and skew the inode assertion), and a bare manual
/// reset would leak the `true` state to the next test on a panic. Holding the
/// `Mutex` for the whole forced-failure window mutually excludes the tests; the
/// `Drop` impl makes the reset panic-safe.
#[cfg(unix)]
struct ForcedReflinkFailure {
    _guard: std::sync::MutexGuard<'static, ()>,
}

#[cfg(unix)]
impl ForcedReflinkFailure {
    fn engage() -> Self {
        use std::sync::atomic::Ordering;
        static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
        // Recover from a poisoned lock: a prior test panicking inside the guard
        // is exactly the case this exists for, and the `Drop` reset still ran.
        let guard = LOCK.lock().unwrap_or_else(|e| e.into_inner());
        crate::materialize::FORCE_REFLINK_FAILURE.store(true, Ordering::Relaxed);
        Self { _guard: guard }
    }
}

#[cfg(unix)]
impl Drop for ForcedReflinkFailure {
    fn drop(&mut self) {
        use std::sync::atomic::Ordering;
        crate::materialize::FORCE_REFLINK_FAILURE.store(false, Ordering::Relaxed);
    }
}

/// Materialize one file under `strategy` with the reflink attempt forced
/// to fail, then report whether the result is a hardlink (same inode as
/// the source) or a copy (distinct inode). Isolates the clonefile-failure
/// fallback so the split between `ReflinkAuto` and explicit `Reflink` is
/// observable on any filesystem, including reflink-capable APFS/btrfs CI.
#[cfg(unix)]
fn realized_inode_matches_source_on_reflink_failure(strategy: LinkStrategy) -> bool {
    use std::os::unix::fs::MetadataExt;

    let dir = tempfile::tempdir().unwrap();
    let store = Store::at(dir.path().join("store/files"));
    // >16 KiB so the macOS small-file copy shortcut does not pre-empt the
    // reflink path under test.
    let content = vec![b'x'; 32 * 1024];
    let stored = store.import_bytes(&content, false).unwrap();
    let store_path = stored.store_path.clone();

    let dst_dir = dir.path().join("dst");
    std::fs::create_dir_all(&dst_dir).unwrap();
    let dst = dst_dir.join("payload.bin");

    let linker = Linker::new_with_gvs(&store, strategy, true);
    let result = {
        // Hold the guard across the materialize so a sibling test can't flip
        // the global flag mid-call; the flag is restored on drop, panic-safe.
        let _forced = ForcedReflinkFailure::engage();
        linker.link_file_fresh(&stored, "payload.bin", &dst, None)
    };
    result.expect("a reflink strategy must still materialize the file via its fallback");

    // Data integrity holds whichever fallback fired.
    assert_eq!(std::fs::read(&dst).unwrap(), content);

    std::fs::metadata(&store_path).unwrap().ino() == std::fs::metadata(&dst).unwrap().ino()
}

#[test]
#[cfg(unix)]
fn test_reflink_auto_falls_back_to_hardlink_not_copy() {
    // `auto` on a same-FS macOS target resolves to `ReflinkAuto`; the
    // probe already proved the target shares a mount, so a clonefile
    // failure (non-APFS same-FS volume, e.g. HFS+) must degrade to a
    // zero-cost hardlink before a per-file copy.
    assert!(
        realized_inode_matches_source_on_reflink_failure(LinkStrategy::ReflinkAuto),
        "ReflinkAuto must fall back to a hardlink (same inode), not a copy, on reflink failure"
    );
}

#[test]
#[cfg(unix)]
fn test_explicit_reflink_falls_back_to_copy_not_hardlink() {
    // Explicit `clone` / `clone-or-copy` map to `Reflink`, whose
    // documented contract is reflink with a plain *copy* fallback. They
    // must NOT take the auto-only hardlink step on a clonefile failure —
    // the result is a distinct inode (copy), never the source's inode.
    assert!(
        !realized_inode_matches_source_on_reflink_failure(LinkStrategy::Reflink),
        "explicit Reflink must fall back to a copy (distinct inode), not a hardlink"
    );
}

/// The name a file is linked to may already be a hardlink to a store file: a
/// killed run left it, or two paths in one package differ only in case. Writing
/// through it would change the store's copy for every project.
#[test]
fn linking_over_a_store_hardlink_leaves_the_store_file_alone() {
    for strategy in [
        LinkStrategy::Hardlink,
        LinkStrategy::ReflinkAuto,
        LinkStrategy::Reflink,
        LinkStrategy::Copy,
    ] {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::at(dir.path().join("store/files"));
        let first = store.import_bytes(b"first", false).unwrap();
        let second = store.import_bytes(b"second", false).unwrap();
        let dst = dir.path().join("file.js");
        let linker = Linker::new_with_gvs(&store, strategy, true);

        for leftover in [&first, &second] {
            let _ = std::fs::remove_file(&dst);
            std::fs::hard_link(&leftover.store_path, &dst).unwrap();
            linker
                .link_file_fresh(&second, "file.js", &dst, None)
                .unwrap();

            assert_eq!(std::fs::read(&dst).unwrap(), b"second", "{strategy:?}");
            assert_eq!(std::fs::read(&first.store_path).unwrap(), b"first");
            assert_eq!(std::fs::read(&second.store_path).unwrap(), b"second");
        }
    }
}

#[test]
fn test_link_all_creates_top_level_entries() {
    let dir = tempfile::tempdir().unwrap();
    let project_dir = dir.path().join("project");
    std::fs::create_dir_all(&project_dir).unwrap();

    let (store, indices) = setup_store_with_files(dir.path());
    let linker = Linker::new(&store, LinkStrategy::Copy);
    let graph = make_graph();

    let stats = linker.link_all(&project_dir, &graph, &indices).unwrap();

    // Top-level foo/ should exist (it's a direct dep)
    let foo_top = project_dir.join("node_modules/foo/index.js");
    assert!(foo_top.exists());
    assert_eq!(
        std::fs::read_to_string(&foo_top).unwrap(),
        "module.exports = 'foo';"
    );

    // bar should NOT be top-level (it's only a transitive dep)
    let bar_top = project_dir.join("node_modules/bar/index.js");
    assert!(!bar_top.exists());

    assert_eq!(stats.top_level_linked, 1);
}

#[test]
fn test_link_all_transitive_symlinks() {
    let dir = tempfile::tempdir().unwrap();
    let project_dir = dir.path().join("project");
    std::fs::create_dir_all(&project_dir).unwrap();

    let (store, indices) = setup_store_with_files(dir.path());
    let linker = Linker::new(&store, LinkStrategy::Copy);
    let graph = make_graph();

    linker.link_all(&project_dir, &graph, &indices).unwrap();

    // foo's node_modules/bar should be a symlink (inside the global virtual store)
    // The path resolves through the .aube symlink into the global store
    let bar_symlink = project_dir.join("node_modules/.aube/foo@1.0.0/node_modules/bar");
    assert!(bar_symlink.symlink_metadata().unwrap().is_symlink());
}

#[test]
fn test_link_all_cleans_existing_node_modules() {
    let dir = tempfile::tempdir().unwrap();
    let project_dir = dir.path().join("project");
    let nm = project_dir.join("node_modules");
    std::fs::create_dir_all(&nm).unwrap();
    std::fs::write(nm.join("stale-file.txt"), "old").unwrap();

    let (store, indices) = setup_store_with_files(dir.path());
    let linker = Linker::new(&store, LinkStrategy::Copy);
    let graph = make_graph();

    linker.link_all(&project_dir, &graph, &indices).unwrap();

    // Old file should be gone
    assert!(!nm.join("stale-file.txt").exists());
    // New structure should exist
    assert!(nm.join(".aube").exists());
}

#[test]
fn test_link_all_nested_node_modules_for_direct_deps() {
    let dir = tempfile::tempdir().unwrap();
    let project_dir = dir.path().join("project");
    std::fs::create_dir_all(&project_dir).unwrap();

    let (store, indices) = setup_store_with_files(dir.path());
    let linker = Linker::new(&store, LinkStrategy::Copy);
    let graph = make_graph();

    linker.link_all(&project_dir, &graph, &indices).unwrap();

    // foo is a direct dep with bar as a transitive dep.
    // The top-level node_modules/foo is a symlink to .aube/foo@1.0.0/node_modules/foo,
    // and bar lives as a sibling at .aube/foo@1.0.0/node_modules/bar (also a symlink
    // pointing to .aube/bar@2.0.0/node_modules/bar). Node's directory walk from inside
    // foo finds bar this way without aube creating any nested node_modules.
    let foo_link = project_dir.join("node_modules/foo");
    assert!(foo_link.symlink_metadata().unwrap().is_symlink());
    let bar_sibling = project_dir.join("node_modules/.aube/foo@1.0.0/node_modules/bar");
    assert!(bar_sibling.symlink_metadata().unwrap().is_symlink());
}

#[test]
fn test_hoisted_duplicates_same_dep_path_at_multiple_sites() {
    // A version conflict at the root forces `shared@1.0.0` to nest under
    // BOTH `a` and `b` — two placements of the SAME dep_path at the SAME
    // depth. The hoisted materializer fills a depth level in parallel, so
    // this drives two concurrent materializations of one dep_path; on
    // macOS+APFS that means two concurrent `build_tree` calls for one
    // shared `trees/` entry. Asserts every copy lands complete (the
    // regression guard for the build_tree staging-dir collision: a shared
    // staging dir published a partial tree, dropping files here).
    let dir = tempfile::tempdir().unwrap();
    let project_dir = dir.path().join("project");
    std::fs::create_dir_all(&project_dir).unwrap();

    let store = Store::at(dir.path().join("store/files"));
    let mut indices = BTreeMap::new();

    // shared@1.0.0 carries several files so a partial tree is detectable.
    let mut shared_v1 = PackageIndex::default();
    for (path, body) in [
        (
            "package.json",
            "{\"name\":\"shared\",\"version\":\"1.0.0\"}",
        ),
        ("index.js", "module.exports = 'shared@1';"),
        ("lib/util.js", "module.exports = 42;"),
    ] {
        shared_v1.insert(
            path.to_string(),
            store.import_bytes(body.as_bytes(), false).unwrap(),
        );
    }
    indices.insert("shared@1.0.0".to_string(), shared_v1);
    indices.insert(
        "shared@2.0.0".to_string(),
        package_index(
            &store,
            "{\"name\":\"shared\",\"version\":\"2.0.0\"}",
            "module.exports = 'shared@2';",
        ),
    );
    indices.insert(
        "a@1.0.0".to_string(),
        package_index(
            &store,
            "{\"name\":\"a\",\"version\":\"1.0.0\"}",
            "module.exports = 'a';",
        ),
    );
    indices.insert(
        "b@1.0.0".to_string(),
        package_index(
            &store,
            "{\"name\":\"b\",\"version\":\"1.0.0\"}",
            "module.exports = 'b';",
        ),
    );

    let pkg = |name: &str, version: &str, deps: &[(&str, &str)]| LockedPackage {
        name: name.to_string(),
        version: version.to_string(),
        dep_path: format!("{name}@{version}"),
        dependencies: deps
            .iter()
            .map(|(n, v)| (n.to_string(), v.to_string()))
            .collect(),
        ..Default::default()
    };
    let mut packages = BTreeMap::new();
    packages.insert("shared@2.0.0".to_string(), pkg("shared", "2.0.0", &[]));
    packages.insert("shared@1.0.0".to_string(), pkg("shared", "1.0.0", &[]));
    packages.insert(
        "a@1.0.0".to_string(),
        pkg("a", "1.0.0", &[("shared", "1.0.0")]),
    );
    packages.insert(
        "b@1.0.0".to_string(),
        pkg("b", "1.0.0", &[("shared", "1.0.0")]),
    );

    let dep = |name: &str, dep_path: &str| DirectDep {
        name: name.to_string(),
        dep_path: dep_path.to_string(),
        dep_type: DepType::Production,
        specifier: None,
    };
    let mut importers = BTreeMap::new();
    importers.insert(
        ".".to_string(),
        vec![
            dep("shared", "shared@2.0.0"),
            dep("a", "a@1.0.0"),
            dep("b", "b@1.0.0"),
        ],
    );
    let graph = LockfileGraph {
        importers,
        packages,
        ..Default::default()
    };

    let linker = Linker::new(&store, LinkStrategy::Copy).with_node_linker(NodeLinker::Hoisted);
    linker.link_all(&project_dir, &graph, &indices).unwrap();

    let nm = project_dir.join("node_modules");
    // shared@2.0.0 at the root; shared@1.0.0 nested under both requesters.
    assert_eq!(
        std::fs::read_to_string(nm.join("shared/index.js")).unwrap(),
        "module.exports = 'shared@2';"
    );
    for parent in ["a", "b"] {
        let nested = nm.join(parent).join("node_modules/shared");
        assert_eq!(
            std::fs::read_to_string(nested.join("index.js")).unwrap(),
            "module.exports = 'shared@1';",
            "{parent}'s nested shared@1 index.js"
        );
        // The multi-file payload must be complete at every site — a
        // raced partial tree would drop lib/util.js.
        assert_eq!(
            std::fs::read_to_string(nested.join("lib/util.js")).unwrap(),
            "module.exports = 42;",
            "{parent}'s nested shared@1 lib/util.js"
        );
        assert!(
            nested.join("package.json").exists(),
            "{parent}'s nested shared@1 package.json"
        );
    }
}

/// `a@1` needs `b@1`, that `a@2`, that `b@2`, and that `a@1` again: nested copies would
/// never end. The copy of `b` that would open the second round is a link to the first.
#[test]
fn test_hoisted_ends_a_loop_of_versions_with_a_link() {
    let dir = tempfile::tempdir().unwrap();
    let project_dir = dir.path().join("project");
    std::fs::create_dir_all(&project_dir).unwrap();
    let store = Store::at(dir.path().join("store/files"));
    let mut indices = BTreeMap::new();
    let mut graph = LockfileGraph::default();
    for (name, version, dep, dep_version) in [
        ("a", "1.0.0", "b", "1.0.0"),
        ("b", "1.0.0", "a", "2.0.0"),
        ("a", "2.0.0", "b", "2.0.0"),
        ("b", "2.0.0", "a", "1.0.0"),
    ] {
        let dep_path = format!("{name}@{version}");
        indices.insert(dep_path.clone(), package_index(&store, "{}", &dep_path));
        let package = LockedPackage {
            name: name.to_string(),
            version: version.to_string(),
            dep_path: dep_path.clone(),
            dependencies: [(dep.to_string(), dep_version.to_string())].into(),
            ..Default::default()
        };
        graph.packages.insert(dep_path, package);
    }
    let root = DirectDep {
        name: "a".to_string(),
        dep_path: "a@1.0.0".to_string(),
        dep_type: DepType::Production,
        specifier: None,
    };
    graph.importers.insert(".".to_string(), vec![root]);

    let linker = Linker::new(&store, LinkStrategy::Copy).with_node_linker(NodeLinker::Hoisted);
    for _ in 0..2 {
        linker.link_all(&project_dir, &graph, &indices).unwrap();
        // Twice around, looking each package up from the one before it as Node does.
        let mut at = project_dir.join("node_modules/a");
        for (name, id) in [
            ("b", "b@1.0.0"),
            ("a", "a@2.0.0"),
            ("b", "b@2.0.0"),
            ("a", "a@1.0.0"),
        ]
        .repeat(2)
        {
            at = at
                .ancestors()
                .map(|dir| dir.join("node_modules").join(name))
                .find(|dir| dir.exists())
                .unwrap()
                .canonicalize()
                .unwrap();
            assert_eq!(std::fs::read_to_string(at.join("index.js")).unwrap(), id);
        }
    }
}

#[test]
fn test_hoisted_workspace_shares_dep_at_root_and_nests_conflict() {
    // Issue #484: under `nodeLinker=hoisted` a workspace must plan ONE
    // shared tree, not a full closure per member. Two members share
    // `shared@1.0.0` (materializes ONCE at the workspace root, never under a
    // member) while `left` conflicts (root+a want 1.0.0 → root; b wants
    // 2.0.0 → nests under b). The pre-fix per-importer planner duplicated
    // the shared dep under every member — two module identities → the
    // reporter's invalid React hooks.
    let dir = tempfile::tempdir().unwrap();
    let root_dir = dir.path().join("ws");
    for member in ["packages/a", "packages/b"] {
        std::fs::create_dir_all(root_dir.join(member)).unwrap();
    }

    let store = Store::at(dir.path().join("store/files"));
    let mut indices = BTreeMap::new();
    for (dp, pj, body) in [
        (
            "shared@1.0.0",
            "{\"name\":\"shared\",\"version\":\"1.0.0\"}",
            "module.exports='shared@1';",
        ),
        (
            "left@1.0.0",
            "{\"name\":\"left\",\"version\":\"1.0.0\"}",
            "module.exports='left@1';",
        ),
        (
            "left@2.0.0",
            "{\"name\":\"left\",\"version\":\"2.0.0\"}",
            "module.exports='left@2';",
        ),
    ] {
        indices.insert(dp.to_string(), package_index(&store, pj, body));
    }

    let pkg = |name: &str, version: &str| LockedPackage {
        name: name.to_string(),
        version: version.to_string(),
        dep_path: format!("{name}@{version}"),
        ..Default::default()
    };
    let mut packages = BTreeMap::new();
    for dp in ["shared@1.0.0", "left@1.0.0", "left@2.0.0"] {
        let (name, version) = dp.split_once('@').unwrap();
        packages.insert(dp.to_string(), pkg(name, version));
    }

    let dep = |name: &str, dep_path: &str| DirectDep {
        name: name.to_string(),
        dep_path: dep_path.to_string(),
        dep_type: DepType::Production,
        specifier: None,
    };
    let mut importers = BTreeMap::new();
    importers.insert(".".to_string(), vec![dep("left", "left@1.0.0")]);
    importers.insert(
        "packages/a".to_string(),
        vec![dep("shared", "shared@1.0.0"), dep("left", "left@1.0.0")],
    );
    importers.insert(
        "packages/b".to_string(),
        vec![dep("shared", "shared@1.0.0"), dep("left", "left@2.0.0")],
    );
    let graph = LockfileGraph {
        importers,
        packages,
        ..Default::default()
    };

    let linker = Linker::new(&store, LinkStrategy::Copy).with_node_linker(NodeLinker::Hoisted);
    linker
        .link_workspace(&root_dir, &graph, &indices, &BTreeMap::new())
        .unwrap();

    let root_nm = root_dir.join("node_modules");
    let a_nm = root_dir.join("packages/a/node_modules");
    let b_nm = root_dir.join("packages/b/node_modules");
    // The shared single-version dep is hoisted once, to the workspace root.
    assert_eq!(
        std::fs::read_to_string(root_nm.join("shared/index.js")).unwrap(),
        "module.exports='shared@1';"
    );
    assert!(
        !a_nm.join("shared").exists() && !b_nm.join("shared").exists(),
        "the shared dep must NOT be duplicated under any member"
    );
    // The conflict: majority left@1 at root, minority left@2 nested under b.
    assert_eq!(
        std::fs::read_to_string(root_nm.join("left/index.js")).unwrap(),
        "module.exports='left@1';"
    );
    assert_eq!(
        std::fs::read_to_string(b_nm.join("left/index.js")).unwrap(),
        "module.exports='left@2';"
    );
    assert!(
        !a_nm.join("left").exists(),
        "member a's left hoisted to root — no member-local copy"
    );
}

#[test]
fn test_global_virtual_store_is_populated() {
    let dir = tempfile::tempdir().unwrap();
    let project_dir = dir.path().join("project");
    std::fs::create_dir_all(&project_dir).unwrap();

    let (store, indices) = setup_store_with_files(dir.path());
    let virtual_store = store.virtual_store_dir();
    let linker = Linker::new_with_gvs(&store, LinkStrategy::Copy, true).with_hoist(false);
    let graph = make_graph();

    linker.link_all(&project_dir, &graph, &indices).unwrap();

    // Global virtual store should contain materialized packages
    let foo_global = virtual_store.join("foo@1.0.0/node_modules/foo/index.js");
    assert!(foo_global.exists());
    assert_eq!(
        std::fs::read_to_string(&foo_global).unwrap(),
        "module.exports = 'foo';"
    );

    let bar_global = virtual_store.join("bar@2.0.0/node_modules/bar/index.js");
    assert!(bar_global.exists());
}

#[test]
fn warm_link_repairs_stale_global_virtual_store_dependency_link() {
    let dir = tempfile::tempdir().unwrap();
    let project_dir = dir.path().join("project");
    std::fs::create_dir_all(&project_dir).unwrap();

    let (store, indices) = setup_store_with_files(dir.path());
    let virtual_store = store.virtual_store_dir();
    // A default hoist vetoes the shared store here (the project-local
    // hidden tree wins), so opt out of it to exercise the global entry.
    let linker = Linker::new_with_gvs(&store, LinkStrategy::Copy, true).with_hoist(false);
    let graph = make_graph();
    linker.link_all(&project_dir, &graph, &indices).unwrap();

    let nested_bar = virtual_store.join("foo@1.0.0/node_modules/bar");
    let stale_bar = virtual_store.join("bar@2.0.0-stale/node_modules/bar");
    std::fs::create_dir_all(&stale_bar).unwrap();
    crate::sweep::try_remove_entry(&nested_bar);
    crate::sys::create_dir_link(&stale_bar, &nested_bar).unwrap();
    assert_eq!(
        std::fs::canonicalize(&nested_bar).unwrap(),
        std::fs::canonicalize(&stale_bar).unwrap()
    );

    linker.link_all(&project_dir, &graph, &indices).unwrap();

    let expected_bar = virtual_store.join("bar@2.0.0/node_modules/bar");
    assert_eq!(
        std::fs::canonicalize(&nested_bar).unwrap(),
        std::fs::canonicalize(&expected_bar).unwrap(),
        "a cached parent entry must reconcile its nested dependency identity"
    );
}

/// The repair follows an edge to the package the graph holds, however its
/// reader spelled the key, as the first link did.
#[test]
fn warm_link_keeps_a_git_dependency_under_the_key_the_graph_gives_it() {
    let dir = tempfile::tempdir().unwrap();
    let project_dir = dir.path().join("project");
    std::fs::create_dir_all(&project_dir).unwrap();
    let (store, mut indices) = setup_store_with_files(dir.path());
    let linker = Linker::new_with_gvs(&store, LinkStrategy::Copy, true).with_hoist(false);

    let spec = "github:acme/bar#0123456789abcdef0123456789abcdef01234567";
    let key = format!("bar@{spec}");
    let mut graph = make_graph();
    let mut bar = graph.packages.remove("bar@2.0.0").unwrap();
    bar.dep_path = key.clone();
    graph.packages.insert(key.clone(), bar);
    let foo = graph.packages.get_mut("foo@1.0.0").unwrap();
    foo.dependencies.insert("bar".to_string(), spec.to_string());
    let bar_index = indices.remove("bar@2.0.0").unwrap();
    indices.insert(key, bar_index);

    let nested_bar = store
        .virtual_store_dir()
        .join("foo@1.0.0/node_modules/bar/index.js");
    for pass in ["first", "second"] {
        linker.link_all(&project_dir, &graph, &indices).unwrap();
        assert!(nested_bar.exists(), "bar is gone after the {pass} link");
    }
}

#[test]
fn cached_entry_repair_rejects_dependency_path_escape() {
    let dir = tempfile::tempdir().unwrap();
    let (store, _) = setup_store_with_files(dir.path());
    let linker = Linker::new_with_gvs(&store, LinkStrategy::Copy, true);
    let outside = dir.path().join("outside");
    std::fs::create_dir_all(&outside).unwrap();
    let sentinel = outside.join("sentinel");
    std::fs::write(&sentinel, "keep").unwrap();
    let mut pkg = make_graph().packages.remove("foo@1.0.0").unwrap();
    pkg.dependencies =
        BTreeMap::from([(outside.to_string_lossy().into_owned(), "1.0.0".to_string())]);

    assert!(
        linker
            .reconcile_virtual_store_entry("foo@1.0.0", &make_graph(), &pkg, None)
            .is_err()
    );
    assert_eq!(std::fs::read_to_string(sentinel).unwrap(), "keep");
}

#[test]
fn test_hidden_hoist_prefers_root_direct_dep_over_transitive_version() {
    let dir = tempfile::tempdir().unwrap();
    let project_dir = dir.path().join("project");
    std::fs::create_dir_all(&project_dir).unwrap();

    let store = Store::at(dir.path().join("store/files"));
    let mut indices = BTreeMap::new();
    indices.insert(
        "@hookform/resolvers@5.2.2".to_string(),
        package_index(
            &store,
            r#"{"name":"@hookform/resolvers","version":"5.2.2"}"#,
            "module.exports = 'resolver';",
        ),
    );
    indices.insert(
        "transitive@1.0.0".to_string(),
        package_index(
            &store,
            r#"{"name":"transitive","version":"1.0.0"}"#,
            "module.exports = 'transitive';",
        ),
    );
    indices.insert(
        "zod@4.1.11".to_string(),
        package_index(
            &store,
            r#"{"name":"zod","version":"4.1.11"}"#,
            "module.exports = 'zod-4.1.11';",
        ),
    );
    indices.insert(
        "zod@4.3.5".to_string(),
        package_index(
            &store,
            r#"{"name":"zod","version":"4.3.5"}"#,
            "module.exports = 'zod-4.3.5';",
        ),
    );

    let mut packages = BTreeMap::new();
    packages.insert(
        "@hookform/resolvers@5.2.2".to_string(),
        LockedPackage {
            name: "@hookform/resolvers".to_string(),
            version: "5.2.2".to_string(),
            dep_path: "@hookform/resolvers@5.2.2".to_string(),
            ..Default::default()
        },
    );
    packages.insert(
        "transitive@1.0.0".to_string(),
        LockedPackage {
            name: "transitive".to_string(),
            version: "1.0.0".to_string(),
            dependencies: BTreeMap::from([("zod".to_string(), "4.1.11".to_string())]),
            dep_path: "transitive@1.0.0".to_string(),
            ..Default::default()
        },
    );
    packages.insert(
        "zod@4.1.11".to_string(),
        LockedPackage {
            name: "zod".to_string(),
            version: "4.1.11".to_string(),
            dep_path: "zod@4.1.11".to_string(),
            ..Default::default()
        },
    );
    packages.insert(
        "zod@4.3.5".to_string(),
        LockedPackage {
            name: "zod".to_string(),
            version: "4.3.5".to_string(),
            dep_path: "zod@4.3.5".to_string(),
            ..Default::default()
        },
    );

    let mut importers = BTreeMap::new();
    importers.insert(
        ".".to_string(),
        vec![
            DirectDep {
                name: "@hookform/resolvers".to_string(),
                dep_path: "@hookform/resolvers@5.2.2".to_string(),
                dep_type: DepType::Production,
                specifier: None,
            },
            DirectDep {
                name: "zod".to_string(),
                dep_path: "zod@4.3.5".to_string(),
                dep_type: DepType::Production,
                specifier: None,
            },
            DirectDep {
                name: "transitive".to_string(),
                dep_path: "transitive@1.0.0".to_string(),
                dep_type: DepType::Production,
                specifier: None,
            },
        ],
    );
    let graph = LockfileGraph {
        importers,
        packages,
        ..Default::default()
    };

    // Reaching the collective tree takes BOTH of these, and each one alone
    // leaves the test asserting nothing. Without `with_hoist(false)`, `link_all`
    // returns `self.without_global_virtual_store().link_all(..)` and the GVS
    // path is never entered. Without a non-empty disk-materialize set, the
    // collective branch is skipped and `link_hidden_hoist_at` returns early on
    // `!self.hoist`, so no tree is built at all — see
    // `no_collective_hidden_hoist_when_ejected_set_empty_under_gvs`, which
    // asserts exactly that. Ejecting the resolver is also what this test's own
    // "realpaths project-local" assertion requires.
    let linker = Linker::new_with_gvs(&store, LinkStrategy::Copy, true)
        .with_hoist(false)
        .with_disk_materialize(&["@hookform/resolvers".to_string()]);
    linker.link_all(&project_dir, &graph, &indices).unwrap();

    let resolver_real =
        std::fs::canonicalize(project_dir.join("node_modules/@hookform/resolvers/index.js"))
            .unwrap();
    assert!(
        resolver_real.starts_with(std::fs::canonicalize(&project_dir).unwrap()),
        "hidden-hoist fallback must keep package realpaths project-local"
    );

    let project_hidden = project_dir.join("node_modules/.aube/node_modules/zod");
    assert!(project_hidden.symlink_metadata().unwrap().is_symlink());
    assert_eq!(
        std::fs::read_to_string(project_hidden.join("index.js")).unwrap(),
        "module.exports = 'zod-4.3.5';"
    );
    assert!(
        store
            .virtual_store_dir()
            .join("node_modules/zod")
            .symlink_metadata()
            .is_err(),
        "global virtual store must not expose an unversioned zod alias"
    );
}

#[test]
fn test_hidden_hoist_claims_by_depth_then_dep_path() {
    // Both keys of the comparator, in one graph. Neither contested name has a
    // root-direct-dep copy, so pass 1 decides neither.
    //
    // DEPTH: `shallow` brings ms@2.1.2 at depth 1; `deep` → `mid` brings
    // ms@2.0.0 at depth 2. Claiming in dep_path order instead picks ms@2.0.0,
    // since "ms@2.0.0" sorts first while being the deeper copy — the inversion
    // this guards.
    //
    // TIE: `tie@1.0.0` and `tie@2.0.0` are both depth 1, so dep_path decides
    // and the lower version wins. That is not a preference for old versions —
    // it is the tie-break being deterministic.
    let dir = tempfile::tempdir().unwrap();
    let project_dir = dir.path().join("project");
    std::fs::create_dir_all(&project_dir).unwrap();

    let store = Store::at(dir.path().join("store/files"));
    let mut indices = BTreeMap::new();
    for (dep_path, manifest, body) in [
        (
            "shallow@1.0.0",
            r#"{"name":"shallow","version":"1.0.0"}"#,
            "module.exports = 'shallow';",
        ),
        (
            "deep@1.0.0",
            r#"{"name":"deep","version":"1.0.0"}"#,
            "module.exports = 'deep';",
        ),
        (
            "mid@1.0.0",
            r#"{"name":"mid","version":"1.0.0"}"#,
            "module.exports = 'mid';",
        ),
        (
            "ms@2.1.2",
            r#"{"name":"ms","version":"2.1.2"}"#,
            "module.exports = 'ms-2.1.2';",
        ),
        (
            "ms@2.0.0",
            r#"{"name":"ms","version":"2.0.0"}"#,
            "module.exports = 'ms-2.0.0';",
        ),
        (
            "tie@1.0.0",
            r#"{"name":"tie","version":"1.0.0"}"#,
            "module.exports = 'tie-1.0.0';",
        ),
        (
            "tie@2.0.0",
            r#"{"name":"tie","version":"2.0.0"}"#,
            "module.exports = 'tie-2.0.0';",
        ),
    ] {
        indices.insert(dep_path.to_string(), package_index(&store, manifest, body));
    }

    let mut packages = BTreeMap::new();
    for (dep_path, name, version, deps) in [
        (
            "shallow@1.0.0",
            "shallow",
            "1.0.0",
            vec![("ms", "2.1.2"), ("tie", "1.0.0")],
        ),
        (
            "deep@1.0.0",
            "deep",
            "1.0.0",
            vec![("mid", "1.0.0"), ("tie", "2.0.0")],
        ),
        ("mid@1.0.0", "mid", "1.0.0", vec![("ms", "2.0.0")]),
        ("ms@2.1.2", "ms", "2.1.2", vec![]),
        ("ms@2.0.0", "ms", "2.0.0", vec![]),
        ("tie@1.0.0", "tie", "1.0.0", vec![]),
        ("tie@2.0.0", "tie", "2.0.0", vec![]),
    ] {
        packages.insert(
            dep_path.to_string(),
            LockedPackage {
                name: name.to_string(),
                version: version.to_string(),
                dep_path: dep_path.to_string(),
                dependencies: deps
                    .into_iter()
                    .map(|(n, t)| (n.to_string(), t.to_string()))
                    .collect(),
                ..Default::default()
            },
        );
    }

    let mut importers = BTreeMap::new();
    importers.insert(
        ".".to_string(),
        ["shallow@1.0.0", "deep@1.0.0"]
            .into_iter()
            .map(|dep_path| DirectDep {
                name: dep_path.split('@').next().unwrap().to_string(),
                dep_path: dep_path.to_string(),
                dep_type: DepType::Production,
                specifier: None,
            })
            .collect(),
    );
    let graph = LockfileGraph {
        importers,
        packages,
        ..Default::default()
    };

    // Both settings are required to build the collective tree — see the note in
    // `test_hidden_hoist_prefers_root_direct_dep_over_transitive_version`. The
    // ejected package only has to make the set non-empty; this test asserts on
    // the tree's contents, not on resolution through it.
    let linker = Linker::new_with_gvs(&store, LinkStrategy::Copy, true)
        .with_hoist(false)
        .with_disk_materialize(&["deep".to_string()]);
    linker.link_all(&project_dir, &graph, &indices).unwrap();

    let hidden_ms = project_dir.join("node_modules/.aube/node_modules/ms");
    assert!(
        hidden_ms.symlink_metadata().unwrap().is_symlink(),
        "the hidden hoist tree must carry an `ms` alias"
    );
    assert_eq!(
        std::fs::read_to_string(hidden_ms.join("index.js")).unwrap(),
        "module.exports = 'ms-2.1.2';",
        "the shallower ms@2.1.2 must win the alias over the deeper ms@2.0.0"
    );

    let hidden_tie = project_dir.join("node_modules/.aube/node_modules/tie");
    assert_eq!(
        std::fs::read_to_string(hidden_tie.join("index.js")).unwrap(),
        "module.exports = 'tie-1.0.0';",
        "at equal depth the lower dep_path must win, deterministically"
    );
}

#[test]
fn test_global_virtual_store_removes_stale_hidden_hoist_tree() {
    let dir = tempfile::tempdir().unwrap();
    let project_dir = dir.path().join("project");
    std::fs::create_dir_all(&project_dir).unwrap();

    let (store, indices) = setup_store_with_files(dir.path());
    let virtual_store = store.virtual_store_dir();
    let hidden = virtual_store.join("node_modules");
    std::fs::create_dir_all(&hidden).unwrap();
    std::fs::write(hidden.join(".sentinel"), "old").unwrap();
    let stale_target = virtual_store.join("zod@4.1.11/node_modules/zod");
    std::fs::create_dir_all(&stale_target).unwrap();
    sys::create_dir_link(
        &pathdiff::diff_paths(&stale_target, &hidden).unwrap(),
        &hidden.join("zod"),
    )
    .unwrap();

    let linker = Linker::new_with_gvs(&store, LinkStrategy::Copy, true);
    linker
        .link_all(&project_dir, &make_graph(), &indices)
        .unwrap();

    assert!(
        hidden.symlink_metadata().is_err(),
        "shared hidden-hoist aliases must be removed, not pruned in place"
    );
    assert!(
        project_dir
            .join("node_modules/.aube/node_modules/bar")
            .symlink_metadata()
            .unwrap()
            .is_symlink(),
        "project-local hidden hoist remains populated"
    );
}

#[test]
fn test_second_install_reuses_global_store() {
    let dir = tempfile::tempdir().unwrap();

    let (store, indices) = setup_store_with_files(dir.path());
    let linker = Linker::new_with_gvs(&store, LinkStrategy::Copy, true).with_hoist(false);
    let graph = make_graph();

    // First install
    let project1 = dir.path().join("project1");
    std::fs::create_dir_all(&project1).unwrap();
    let stats1 = linker.link_all(&project1, &graph, &indices).unwrap();
    assert_eq!(stats1.packages_linked, 2);
    assert_eq!(stats1.packages_cached, 0);

    // Second install with same deps — should reuse global virtual store
    let project2 = dir.path().join("project2");
    std::fs::create_dir_all(&project2).unwrap();
    let stats2 = linker.link_all(&project2, &graph, &indices).unwrap();
    assert_eq!(stats2.packages_linked, 0);
    assert_eq!(stats2.packages_cached, 2);
    assert_eq!(stats2.files_linked, 0); // no CAS linking needed

    // Both projects should work
    let foo1 = project1.join("node_modules/foo/index.js");
    let foo2 = project2.join("node_modules/foo/index.js");
    assert!(foo1.exists());
    assert!(foo2.exists());
    assert_eq!(
        std::fs::read_to_string(&foo1).unwrap(),
        std::fs::read_to_string(&foo2).unwrap()
    );
}

#[test]
fn gvs_shareable_source_dep_without_index_errors_loudly() {
    // A git / remote-tarball dep is keyed in the GVS under a
    // content-addressed path whose hash folds in the dep's content
    // fingerprint. That fingerprint comes from its package index, so
    // under the global virtual store the dep MUST have an index — a
    // missing one would otherwise leave the dep unmaterialized and
    // dangle every dependent's sibling symlink. The loop used to
    // silently `continue`; assert it now fails loudly with a
    // `MissingPackageIndex` diagnostic instead (the registry pass
    // already does, but git/tarball deps have no `load_index` fallback
    // because their indices aren't persisted by coordinate).
    use aube_lockfile::{GitSource, LocalSource};

    let dir = tempfile::tempdir().unwrap();
    let store = Store::at(dir.path().join("store/files"));

    let git = LocalSource::Git(GitSource {
        url: "https://github.com/request/request.git".to_string(),
        committish: None,
        resolved: "0123456789abcdef0123456789abcdef01234567".to_string(),
        integrity: None,
        subpath: None,
    });
    let dep_path = git.dep_path("request");

    let mut packages = BTreeMap::new();
    packages.insert(
        dep_path.clone(),
        LockedPackage {
            name: "request".to_string(),
            version: "2.88.0".to_string(),
            integrity: None,
            dependencies: BTreeMap::new(),
            dep_path: dep_path.clone(),
            local_source: Some(git),
            ..Default::default()
        },
    );
    let mut importers = BTreeMap::new();
    importers.insert(
        ".".to_string(),
        vec![DirectDep {
            name: "request".to_string(),
            dep_path: dep_path.clone(),
            dep_type: DepType::Production,
            specifier: None,
        }],
    );
    let graph = LockfileGraph {
        importers,
        packages,
        ..Default::default()
    };

    // Deliberately omit `dep_path` from the indices map — the contract
    // violation the fetch driver normally prevents.
    let indices: BTreeMap<String, aube_store::PackageIndex> = BTreeMap::new();

    let project_dir = dir.path().join("project");
    std::fs::create_dir_all(&project_dir).unwrap();
    let linker = Linker::new_with_gvs(&store, LinkStrategy::Copy, true).with_hoist(false);
    let err = linker
        .link_all(&project_dir, &graph, &indices)
        .expect_err("a shareable source dep with no index must error, not dangle");
    assert!(
        matches!(err, Error::MissingPackageIndex(ref dp) if dp == &dep_path),
        "expected MissingPackageIndex({dep_path}), got: {err:?}"
    );
}

/// Regression (#341): with the global virtual store OFF, the source-dep
/// pass keyed its "already materialized?" check on the raw `dep_path`
/// (`@scope/name@url+<hash>`, still containing `/`) instead of the
/// flattened `.aube/` entry name (`@scope+name@url+<hash>`). For a
/// SCOPED git/url source the raw path resolves to a nested dir that
/// never exists, so a relink re-ran `materialize_into` over the already
/// populated entry and its transitive-dep sibling symlink collided with
/// EEXIST. The second `link_all` must relink it cleanly.
#[test]
fn gvs_off_relinks_scoped_git_source_without_eexist() {
    use aube_lockfile::{GitSource, LocalSource};

    let dir = tempfile::tempdir().unwrap();
    let store = Store::at(dir.path().join("store/files"));

    let git = LocalSource::Git(GitSource {
        url: "https://github.com/lishid/cm-language".to_string(),
        committish: None,
        resolved: "0123456789abcdef0123456789abcdef01234567".to_string(),
        integrity: None,
        subpath: None,
    });
    let lang_dep_path = git.dep_path("@codemirror/language");
    assert!(
        lang_dep_path.starts_with("@codemirror/language@git+"),
        "fixture must exercise a scoped git source: {lang_dep_path}"
    );

    // The scoped git source declares one transitive dep, so
    // `materialize_into` creates a sibling symlink under the entry's
    // `node_modules/@codemirror/` — exactly the collision site.
    let mut lang_deps = BTreeMap::new();
    lang_deps.insert("@codemirror/state".to_string(), "6.0.0".to_string());

    let mut packages = BTreeMap::new();
    packages.insert(
        lang_dep_path.clone(),
        LockedPackage {
            name: "@codemirror/language".to_string(),
            version: "0.0.0".to_string(),
            dependencies: lang_deps,
            dep_path: lang_dep_path.clone(),
            local_source: Some(git),
            ..Default::default()
        },
    );
    packages.insert(
        "@codemirror/state@6.0.0".to_string(),
        LockedPackage {
            name: "@codemirror/state".to_string(),
            version: "6.0.0".to_string(),
            dep_path: "@codemirror/state@6.0.0".to_string(),
            ..Default::default()
        },
    );

    let mut importers = BTreeMap::new();
    importers.insert(
        ".".to_string(),
        vec![DirectDep {
            name: "@codemirror/language".to_string(),
            dep_path: lang_dep_path.clone(),
            dep_type: DepType::Production,
            specifier: None,
        }],
    );
    let graph = LockfileGraph {
        importers,
        packages,
        ..Default::default()
    };

    let mut indices = BTreeMap::new();
    indices.insert(
        lang_dep_path.clone(),
        package_index(
            &store,
            "{\"name\":\"@codemirror/language\",\"version\":\"0.0.0\"}",
            "module.exports = 'language';",
        ),
    );
    indices.insert(
        "@codemirror/state@6.0.0".to_string(),
        package_index(
            &store,
            "{\"name\":\"@codemirror/state\",\"version\":\"6.0.0\"}",
            "module.exports = 'state';",
        ),
    );

    let project_dir = dir.path().join("project");
    std::fs::create_dir_all(&project_dir).unwrap();
    // GVS off — the branch the bug lives in.
    let linker = Linker::new_with_gvs(&store, LinkStrategy::Copy, false).with_hoist(false);

    linker
        .link_all(&project_dir, &graph, &indices)
        .expect("fresh install of a scoped git source must succeed");

    let entry_name = dep_path_to_filename(&lang_dep_path, DEFAULT_VIRTUAL_STORE_DIR_MAX_LENGTH);
    let sibling = project_dir
        .join("node_modules/.aube")
        .join(&entry_name)
        .join("node_modules/@codemirror/state");
    assert!(
        sibling.symlink_metadata().unwrap().is_symlink(),
        "the transitive-dep sibling symlink must exist after the fresh install"
    );

    // Relink over the populated entry: pre-fix this hit EEXIST creating
    // the sibling symlink because the entry-existence check missed.
    linker
        .link_all(&project_dir, &graph, &indices)
        .expect("relinking an existing scoped git source entry must not fail with EEXIST");
}

#[test]
fn warm_link_repairs_stale_shared_source_dependency_link() {
    use aube_lockfile::{GitSource, LocalSource};

    let dir = tempfile::tempdir().unwrap();
    let project_dir = dir.path().join("project");
    std::fs::create_dir_all(&project_dir).unwrap();
    let (store, mut indices) = setup_store_with_files(dir.path());
    let git = LocalSource::Git(GitSource {
        url: "https://github.com/example/source-parent.git".to_string(),
        committish: None,
        resolved: "0123456789abcdef0123456789abcdef01234567".to_string(),
        integrity: None,
        subpath: None,
    });
    let parent_dep_path = git.dep_path("source-parent");
    let parent_file = store
        .import_bytes(b"module.exports = 'parent';", false)
        .unwrap();
    let mut parent_index = PackageIndex::default();
    parent_index.insert("index.js".to_string(), parent_file);
    indices.insert(parent_dep_path.clone(), parent_index);

    let graph = LockfileGraph {
        importers: BTreeMap::from([(
            ".".to_string(),
            vec![DirectDep {
                name: "source-parent".to_string(),
                dep_path: parent_dep_path.clone(),
                dep_type: DepType::Production,
                specifier: None,
            }],
        )]),
        packages: BTreeMap::from([
            (
                parent_dep_path.clone(),
                LockedPackage {
                    name: "source-parent".to_string(),
                    version: "1.0.0".to_string(),
                    dependencies: BTreeMap::from([("bar".to_string(), "2.0.0".to_string())]),
                    dep_path: parent_dep_path.clone(),
                    local_source: Some(git),
                    ..Default::default()
                },
            ),
            (
                "bar@2.0.0".to_string(),
                LockedPackage {
                    name: "bar".to_string(),
                    version: "2.0.0".to_string(),
                    dep_path: "bar@2.0.0".to_string(),
                    ..Default::default()
                },
            ),
        ]),
        ..Default::default()
    };
    // Same as the registry variant above: no default hoist, so the shared
    // store is exercised.
    let linker = Linker::new_with_gvs(&store, LinkStrategy::Copy, true).with_hoist(false);
    linker.link_all(&project_dir, &graph, &indices).unwrap();

    let parent_entry = store.virtual_store_dir().join(dep_path_to_filename(
        &parent_dep_path,
        DEFAULT_VIRTUAL_STORE_DIR_MAX_LENGTH,
    ));
    let nested_bar = parent_entry.join("node_modules/bar");
    let stale_bar = store
        .virtual_store_dir()
        .join("bar@2.0.0-stale/node_modules/bar");
    std::fs::create_dir_all(&stale_bar).unwrap();
    crate::sweep::try_remove_entry(&nested_bar);
    crate::sys::create_dir_link(&stale_bar, &nested_bar).unwrap();

    linker.link_all(&project_dir, &graph, &indices).unwrap();

    assert_eq!(
        std::fs::canonicalize(&nested_bar).unwrap(),
        std::fs::canonicalize(store.virtual_store_dir().join("bar@2.0.0/node_modules/bar"))
            .unwrap()
    );
}

/// Regression: a version bump keeps the same top-level name
/// (`foo`) but must repoint `node_modules/foo` at the new
/// `.aube/foo@<new>` entry. The old `.aube/foo@<old>/` is left
/// on disk (no one sweeps the virtual store by name), so a
/// plain `path.exists()` check would see a still-resolving
/// stale symlink and keep it. The target-aware
/// `reconcile_top_level_link` compares the expected target
/// string and rewrites the link.
#[test]
fn test_link_all_repoints_symlink_after_version_bump() {
    let dir = tempfile::tempdir().unwrap();
    let project_dir = dir.path().join("project");
    std::fs::create_dir_all(&project_dir).unwrap();
    let store = Store::at(dir.path().join("store/files"));

    // Install 1: foo@1.0.0 as the root's direct dep.
    let mut indices_v1 = BTreeMap::new();
    let foo_v1 = store
        .import_bytes(b"module.exports = 'foo@1';", false)
        .unwrap();
    let mut foo_v1_index = PackageIndex::default();
    foo_v1_index.insert("index.js".to_string(), foo_v1);
    indices_v1.insert("foo@1.0.0".to_string(), foo_v1_index);

    let mut graph_v1 = LockfileGraph::default();
    graph_v1.packages.insert(
        "foo@1.0.0".to_string(),
        LockedPackage {
            name: "foo".to_string(),
            version: "1.0.0".to_string(),
            dep_path: "foo@1.0.0".to_string(),
            ..Default::default()
        },
    );
    graph_v1.importers.insert(
        ".".to_string(),
        vec![DirectDep {
            name: "foo".to_string(),
            dep_path: "foo@1.0.0".to_string(),
            dep_type: DepType::Production,
            specifier: None,
        }],
    );

    let linker = Linker::new(&store, LinkStrategy::Copy);
    linker
        .link_all(&project_dir, &graph_v1, &indices_v1)
        .unwrap();
    let foo_link = project_dir.join("node_modules/foo");
    assert!(foo_link.symlink_metadata().unwrap().is_symlink());
    assert_eq!(
        std::fs::read_to_string(foo_link.join("index.js")).unwrap(),
        "module.exports = 'foo@1';"
    );

    // Install 2: foo upgraded to 2.0.0. The `.aube/foo@1.0.0/`
    // tree stays on disk (nothing prunes the virtual store by
    // name), so the old `node_modules/foo` symlink still
    // resolves — a naive "does the target exist?" check would
    // keep it.
    let mut indices_v2 = BTreeMap::new();
    let foo_v2 = store
        .import_bytes(b"module.exports = 'foo@2';", false)
        .unwrap();
    let mut foo_v2_index = PackageIndex::default();
    foo_v2_index.insert("index.js".to_string(), foo_v2);
    indices_v2.insert("foo@2.0.0".to_string(), foo_v2_index);

    let mut graph_v2 = LockfileGraph::default();
    graph_v2.packages.insert(
        "foo@2.0.0".to_string(),
        LockedPackage {
            name: "foo".to_string(),
            version: "2.0.0".to_string(),
            dep_path: "foo@2.0.0".to_string(),
            ..Default::default()
        },
    );
    graph_v2.importers.insert(
        ".".to_string(),
        vec![DirectDep {
            name: "foo".to_string(),
            dep_path: "foo@2.0.0".to_string(),
            dep_type: DepType::Production,
            specifier: None,
        }],
    );
    linker
        .link_all(&project_dir, &graph_v2, &indices_v2)
        .unwrap();

    // The top-level symlink must now resolve to foo@2.0.0's
    // bytes, not foo@1.0.0's.
    assert_eq!(
        std::fs::read_to_string(project_dir.join("node_modules/foo/index.js")).unwrap(),
        "module.exports = 'foo@2';"
    );
}

/// Regression: `shamefully_hoist` hoists transitive deps to the
/// top-level `node_modules/<name>`. When the hoisted version
/// changes between installs (transitive bump), the previous
/// implementation kept the stale symlink because
/// `keep_or_reclaim_broken_symlink` only checked "does target
/// resolve?" and the old `.aube/<old-dep-path>/` was still on
/// disk. `reconcile_top_level_link` + the explicit
/// direct-dep/claimed tracking in `hoist_remaining_into` together
/// fix this.
#[test]
fn test_shamefully_hoist_repoints_after_transitive_version_bump() {
    let dir = tempfile::tempdir().unwrap();
    let project_dir = dir.path().join("project");
    std::fs::create_dir_all(&project_dir).unwrap();
    let store = Store::at(dir.path().join("store/files"));

    // Install 1: root → bar@1.0.0 → foo@1.0.0 (transitive).
    let foo_v1 = store
        .import_bytes(b"module.exports = 'foo@1';", false)
        .unwrap();
    let mut foo_v1_idx = PackageIndex::default();
    foo_v1_idx.insert("index.js".to_string(), foo_v1);
    let bar_v1 = store
        .import_bytes(b"module.exports = 'bar@1';", false)
        .unwrap();
    let mut bar_v1_idx = PackageIndex::default();
    bar_v1_idx.insert("index.js".to_string(), bar_v1);
    let mut indices_v1 = BTreeMap::new();
    indices_v1.insert("foo@1.0.0".to_string(), foo_v1_idx);
    indices_v1.insert("bar@1.0.0".to_string(), bar_v1_idx);

    let mut graph_v1 = LockfileGraph::default();
    let mut bar_deps_v1 = BTreeMap::new();
    bar_deps_v1.insert("foo".to_string(), "1.0.0".to_string());
    graph_v1.packages.insert(
        "bar@1.0.0".to_string(),
        LockedPackage {
            name: "bar".to_string(),
            version: "1.0.0".to_string(),
            dep_path: "bar@1.0.0".to_string(),
            dependencies: bar_deps_v1,
            ..Default::default()
        },
    );
    graph_v1.packages.insert(
        "foo@1.0.0".to_string(),
        LockedPackage {
            name: "foo".to_string(),
            version: "1.0.0".to_string(),
            dep_path: "foo@1.0.0".to_string(),
            ..Default::default()
        },
    );
    graph_v1.importers.insert(
        ".".to_string(),
        vec![DirectDep {
            name: "bar".to_string(),
            dep_path: "bar@1.0.0".to_string(),
            dep_type: DepType::Production,
            specifier: None,
        }],
    );

    let linker = Linker::new(&store, LinkStrategy::Copy).with_shamefully_hoist(true);
    linker
        .link_all(&project_dir, &graph_v1, &indices_v1)
        .unwrap();
    assert_eq!(
        std::fs::read_to_string(project_dir.join("node_modules/foo/index.js")).unwrap(),
        "module.exports = 'foo@1';",
        "install 1 should hoist foo@1.0.0"
    );

    // Install 2: bar@1.0.0 → foo@2.0.0 (transitive bump). The
    // stale `.aube/foo@1.0.0/` tree is still on disk (nothing
    // sweeps the virtual store by name), so the old hoisted
    // symlink would still resolve — the old `exists?` check
    // would silently keep it.
    let foo_v2 = store
        .import_bytes(b"module.exports = 'foo@2';", false)
        .unwrap();
    let mut foo_v2_idx = PackageIndex::default();
    foo_v2_idx.insert("index.js".to_string(), foo_v2);
    let mut indices_v2 = BTreeMap::new();
    // Reuse bar's materialized index from v1.
    let bar_v1_for_v2 = store
        .import_bytes(b"module.exports = 'bar@1';", false)
        .unwrap();
    let mut bar_v1_idx_v2 = PackageIndex::default();
    bar_v1_idx_v2.insert("index.js".to_string(), bar_v1_for_v2);
    indices_v2.insert("bar@1.0.0".to_string(), bar_v1_idx_v2);
    indices_v2.insert("foo@2.0.0".to_string(), foo_v2_idx);

    let mut graph_v2 = LockfileGraph::default();
    let mut bar_deps_v2 = BTreeMap::new();
    bar_deps_v2.insert("foo".to_string(), "2.0.0".to_string());
    graph_v2.packages.insert(
        "bar@1.0.0".to_string(),
        LockedPackage {
            name: "bar".to_string(),
            version: "1.0.0".to_string(),
            dep_path: "bar@1.0.0".to_string(),
            dependencies: bar_deps_v2,
            ..Default::default()
        },
    );
    graph_v2.packages.insert(
        "foo@2.0.0".to_string(),
        LockedPackage {
            name: "foo".to_string(),
            version: "2.0.0".to_string(),
            dep_path: "foo@2.0.0".to_string(),
            ..Default::default()
        },
    );
    graph_v2.importers.insert(
        ".".to_string(),
        vec![DirectDep {
            name: "bar".to_string(),
            dep_path: "bar@1.0.0".to_string(),
            dep_type: DepType::Production,
            specifier: None,
        }],
    );

    linker
        .link_all(&project_dir, &graph_v2, &indices_v2)
        .unwrap();
    assert_eq!(
        std::fs::read_to_string(project_dir.join("node_modules/foo/index.js")).unwrap(),
        "module.exports = 'foo@2';",
        "install 2 should repoint the hoisted symlink to foo@2.0.0"
    );
}

// ---------------------------------------------------------------
// `validate_index_key` rejects every shape of index key that
// would make `base.join(key)` escape `base`. Primary defence is
// in `aube-store::import_tarball`; this is the last-chance guard
// before the linker actually writes to disk.
// ---------------------------------------------------------------

#[test]
fn validate_index_key_accepts_normal_keys() {
    validate_index_key("index.js").unwrap();
    validate_index_key("lib/sub/a.js").unwrap();
    validate_index_key("package.json").unwrap();
    validate_index_key("a/b/c/d/e/f.js").unwrap();
}

#[cfg(not(windows))]
#[test]
fn validate_index_key_accepts_posix_colon_filename() {
    validate_index_key("dist/__mocks__/package-json:version.d.ts").unwrap();
}

#[test]
fn validate_index_key_rejects_empty() {
    assert!(matches!(
        validate_index_key(""),
        Err(Error::UnsafeIndexKey(_))
    ));
}

#[test]
fn validate_index_key_rejects_leading_slash() {
    assert!(matches!(
        validate_index_key("/etc/passwd"),
        Err(Error::UnsafeIndexKey(_))
    ));
    assert!(matches!(
        validate_index_key("\\evil"),
        Err(Error::UnsafeIndexKey(_))
    ));
}

#[test]
fn validate_index_key_rejects_parent_dir() {
    assert!(matches!(
        validate_index_key("../../etc/passwd"),
        Err(Error::UnsafeIndexKey(_))
    ));
    assert!(matches!(
        validate_index_key("lib/../../../etc"),
        Err(Error::UnsafeIndexKey(_))
    ));
}

#[test]
fn validate_index_key_rejects_nul_and_backslash() {
    assert!(matches!(
        validate_index_key("lib\0evil"),
        Err(Error::UnsafeIndexKey(_))
    ));
    assert!(matches!(
        validate_index_key("lib\\..\\etc"),
        Err(Error::UnsafeIndexKey(_))
    ));
}

#[cfg(windows)]
#[test]
fn validate_index_key_rejects_windows_drive() {
    assert!(matches!(
        validate_index_key("C:Windows"),
        Err(Error::UnsafeIndexKey(_))
    ));
}

// --- Whole-dir clonefile(2) materialization (macOS+APFS) ---------------
//
// These cover the load-bearing invariant: a package filled by the
// whole-dir clone fast path must be byte-identical to one filled by
// the per-file loop — files, nested directories, symlinks, and the +x
// mode bits. A wrong tree is worse than a slow one.

/// Recursively compare two trees for byte-identical content, identical
/// symlink targets, identical +x bits, and identical directory shape.
/// Returns a human-readable mismatch description, or `None` on match.
#[cfg(target_os = "macos")]
fn diff_trees(a: &Path, b: &Path) -> Option<String> {
    use std::collections::BTreeSet;
    use std::os::unix::fs::PermissionsExt;

    let mut names_a = BTreeSet::new();
    for e in std::fs::read_dir(a)
        .map_err(|e| format!("read_dir {a:?}: {e}"))
        .ok()?
    {
        names_a.insert(e.ok()?.file_name());
    }
    let mut names_b = BTreeSet::new();
    for e in std::fs::read_dir(b)
        .map_err(|e| format!("read_dir {b:?}: {e}"))
        .ok()?
    {
        names_b.insert(e.ok()?.file_name());
    }
    if names_a != names_b {
        return Some(format!(
            "entry sets differ at {a:?} vs {b:?}: {names_a:?} != {names_b:?}"
        ));
    }
    for name in names_a {
        let pa = a.join(&name);
        let pb = b.join(&name);
        let ma = std::fs::symlink_metadata(&pa).ok()?;
        let mb = std::fs::symlink_metadata(&pb).ok()?;
        let ta = ma.file_type();
        let tb = mb.file_type();
        if ta.is_symlink() != tb.is_symlink() {
            return Some(format!("symlink-ness differs at {name:?}"));
        }
        if ta.is_symlink() {
            let la = std::fs::read_link(&pa).ok()?;
            let lb = std::fs::read_link(&pb).ok()?;
            if la != lb {
                return Some(format!(
                    "symlink target differs at {name:?}: {la:?} != {lb:?}"
                ));
            }
            continue;
        }
        if ta.is_dir() != tb.is_dir() {
            return Some(format!("dir-ness differs at {name:?}"));
        }
        if ta.is_dir() {
            if let Some(d) = diff_trees(&pa, &pb) {
                return Some(d);
            }
            continue;
        }
        // Regular file: compare content + the +x bit.
        let ca = std::fs::read(&pa).ok()?;
        let cb = std::fs::read(&pb).ok()?;
        if ca != cb {
            return Some(format!("content differs at {name:?}"));
        }
        let xa = ma.permissions().mode() & 0o111;
        let xb = mb.permissions().mode() & 0o111;
        if xa != xb {
            return Some(format!(
                "exec bits differ at {name:?}: {:o} != {:o}",
                ma.permissions().mode() & 0o777,
                mb.permissions().mode() & 0o777
            ));
        }
    }
    None
}

/// Direct test of the clone primitive: a hand-built package directory
/// with every tricky shape — a regular file, an executable bin, a
/// nested subdir, an in-package symlink, and a nested `node_modules`
/// — must come across a raw `clonefile(2)` byte-identical.
#[cfg(target_os = "macos")]
#[test]
fn clonefile_dir_preserves_files_symlinks_exec_and_nested_node_modules() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("src");
    std::fs::create_dir_all(src.join("lib/deep")).unwrap();
    std::fs::create_dir_all(src.join("bin")).unwrap();
    std::fs::create_dir_all(src.join("node_modules/inner")).unwrap();

    std::fs::write(
        src.join("package.json"),
        br#"{"name":"x","version":"1.0.0"}"#,
    )
    .unwrap();
    std::fs::write(src.join("lib/deep/mod.js"), b"module.exports = 42;\n").unwrap();
    let bin = src.join("bin/cli.js");
    std::fs::write(&bin, b"#!/usr/bin/env node\nconsole.log(1);\n").unwrap();
    std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
    std::os::unix::fs::symlink("deep/mod.js", src.join("lib/alias.js")).unwrap();
    std::fs::write(src.join("node_modules/inner/index.js"), b"1").unwrap();

    let dst = dir.path().join("dst");
    crate::clonedir::clonefile_dir(&src, &dst).expect("clonefile of a directory tree");

    assert!(
        diff_trees(&src, &dst).is_none(),
        "clone diverged: {:?}",
        diff_trees(&src, &dst)
    );
    // Spell out the load-bearing specifics so a failure names the cause.
    assert_eq!(
        std::fs::metadata(dst.join("bin/cli.js"))
            .unwrap()
            .permissions()
            .mode()
            & 0o111,
        0o111,
        "+x bit must survive the clone"
    );
    assert!(
        std::fs::symlink_metadata(dst.join("lib/alias.js"))
            .unwrap()
            .file_type()
            .is_symlink(),
        "in-package symlink must clone as a symlink"
    );
    assert_eq!(
        std::fs::read_link(dst.join("lib/alias.js")).unwrap(),
        Path::new("deep/mod.js")
    );
    assert!(dst.join("node_modules/inner/index.js").exists());

    // CoW independence: mutating the clone must not write through to src.
    std::fs::write(dst.join("package.json"), b"MUTATED").unwrap();
    assert_eq!(
        std::fs::read(src.join("package.json")).unwrap(),
        br#"{"name":"x","version":"1.0.0"}"#,
        "clone must be an independent CoW copy"
    );
}

/// End-to-end: materialize the same package via the CloneDir fast path
/// (real `ensure_in_aube_dir` on APFS, which builds the tree then
/// clones) and via the per-file loop (a hand-rolled baseline using the
/// same `link_file_fresh` the loop uses), and assert the two package
/// directories are byte-identical including +x bits. This is the
/// "materialize both ways and diff" guard the design hinges on.
#[cfg(target_os = "macos")]
#[test]
fn clonedir_materialize_matches_per_file_byte_for_byte() {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::tempdir().unwrap();
    let store = Store::at(dir.path().join("store/files"));

    // A package with a plain file, a package.json, a nested subdir
    // file, and an executable bin — the shapes the +x and nested-dir
    // handling must get right.
    let idx_js = store
        .import_bytes(b"module.exports = 'pkg';\n", false)
        .unwrap();
    let pkg_json = store
        .import_bytes(
            br#"{"name":"pkg","version":"1.2.3","bin":{"pkg":"bin/cli.js"}}"#,
            false,
        )
        .unwrap();
    let deep = store.import_bytes(b"export const x = 1;\n", false).unwrap();
    let cli = store
        .import_bytes(b"#!/usr/bin/env node\nconsole.log('cli');\n", true)
        .unwrap();
    let mut index = PackageIndex::default();
    index.insert("index.js".to_string(), idx_js);
    index.insert("package.json".to_string(), pkg_json);
    index.insert("lib/deep/mod.js".to_string(), deep);
    index.insert("bin/cli.js".to_string(), cli);

    let pkg = LockedPackage {
        name: "pkg".to_string(),
        version: "1.2.3".to_string(),
        integrity: None,
        dependencies: BTreeMap::new(),
        dep_path: "pkg@1.2.3".to_string(),
        ..Default::default()
    };

    // --- Path A: the real CloneDir materialize via ensure_in_aube_dir.
    // On the APFS dev box / CI this exercises build_tree + clonefile_dir.
    let aube_dir = dir.path().join("projectA/node_modules/.aube");
    std::fs::create_dir_all(&aube_dir).unwrap();
    let linker = Linker::new_with_gvs(&store, LinkStrategy::Reflink, false);
    let mut stats = LinkStats::default();
    linker
        .ensure_in_aube_dir(
            &aube_dir,
            "pkg@1.2.3",
            &aube_lockfile::LockfileGraph::default(),
            &pkg,
            &index,
            &mut stats,
            None,
        )
        .expect("clonedir materialize");
    let entry_name = linker.aube_dir_entry_name("pkg@1.2.3");
    let clonedir_pkg = aube_dir.join(&entry_name).join("node_modules").join("pkg");

    // Confirm the tree tier was actually built and the clone path taken
    // (otherwise this test would silently degrade to comparing per-file
    // against per-file and prove nothing).
    let tree = store.tree_path(&aube_store::tree_key(
        &linker.virtual_store_subdir("pkg@1.2.3"),
        &index,
    ));
    assert!(
        tree.exists(),
        "tree tier must have been built (clonedir path not exercised?)"
    );

    // --- Path B: per-file baseline. Reflink each file straight into a
    // fresh dir exactly as the per-file loop does, then chmod +x.
    let baseline = dir.path().join("baseline/node_modules/pkg");
    for rel in ["index.js", "package.json", "lib/deep/mod.js", "bin/cli.js"] {
        let stored = &index[rel];
        let target = baseline.join(rel);
        std::fs::create_dir_all(target.parent().unwrap()).unwrap();
        linker.link_file_fresh(stored, rel, &target, None).unwrap();
        if stored.executable {
            xx::file::make_executable(&target).unwrap();
        }
    }

    // The two materializations must be byte-identical.
    assert!(
        diff_trees(&baseline, &clonedir_pkg).is_none(),
        "clonedir vs per-file diverged: {:?}",
        diff_trees(&baseline, &clonedir_pkg)
    );
    // And the bin must be executable in the cloned result specifically.
    assert_eq!(
        std::fs::metadata(clonedir_pkg.join("bin/cli.js"))
            .unwrap()
            .permissions()
            .mode()
            & 0o111,
        0o111,
        "cloned bin must carry +x"
    );
    // Stats parity: the clone counts every index entry as linked.
    assert_eq!(stats.files_linked, index.len());
}

/// Two packages with the same dep path but different files — two projects
/// each depending on their own `file:../p.tgz`, or one tarball rebuilt in
/// place — must each materialize their OWN files. The whole-dir clone
/// copies a shared store tree verbatim, so a tree keyed by dep path alone
/// handed the second project the first tarball's bytes with no error.
/// The tree is named after the per-project entry, not the graph-hashed
/// shared-store name, so `store prune` can find it from the project.
#[cfg(target_os = "macos")]
#[test]
fn clonedir_never_reuses_a_tree_across_different_content_at_one_dep_path() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::at(dir.path().join("store/files"));
    let dep_path = "probe@file+3697c86abcf40c0a";
    let pkg = LockedPackage {
        name: "probe".to_string(),
        version: "1.0.0".to_string(),
        dep_path: dep_path.to_string(),
        ..Default::default()
    };
    // A `file:` package in shared-store mode: its dep path carries a graph
    // hash, but it is materialized into the project's own `.aube/`.
    let linker =
        Linker::new_with_gvs(&store, LinkStrategy::Reflink, false).with_graph_hashes(GraphHashes {
            node_hash: [(dep_path.to_string(), "d5a626a38a6be695".to_string())].into(),
        });
    assert_ne!(
        linker.virtual_store_subdir(dep_path),
        linker.aube_dir_entry_name(dep_path)
    );

    for (project, body) in [("a", "AAA"), ("b", "BBB")] {
        let mut index = PackageIndex::default();
        index.insert(
            "index.js".to_string(),
            store
                .import_bytes(format!("module.exports='{body}'\n").as_bytes(), false)
                .unwrap(),
        );
        let aube_dir = dir.path().join(project).join("node_modules/.aube");
        std::fs::create_dir_all(&aube_dir).unwrap();
        let mut stats = LinkStats::default();
        linker
            .ensure_in_aube_dir(
                &aube_dir,
                dep_path,
                &aube_lockfile::LockfileGraph::default(),
                &pkg,
                &index,
                &mut stats,
                None,
            )
            .expect("materialize");
        assert!(
            store
                .tree_path(&aube_store::tree_key(
                    &linker.aube_dir_entry_name(dep_path),
                    &index
                ))
                .exists(),
            "the clonedir path must have run for project {project}"
        );
        let installed = aube_dir
            .join(linker.aube_dir_entry_name(dep_path))
            .join("node_modules/probe/index.js");
        assert_eq!(
            std::fs::read_to_string(&installed).unwrap(),
            format!("module.exports='{body}'\n"),
            "project {project} must get its own file content"
        );
    }
}

/// A tree's mtime is its last-use stamp for `store prune`, which ages out
/// every variant of a live coordinate but the most recently used. So cloning
/// from an existing tree must reuse it as-is and refresh a day-old stamp;
/// otherwise a variant one project still clones from daily would age out
/// beside a newer one and cost that project a rebuild.
#[cfg(target_os = "macos")]
#[test]
fn clonedir_reuse_refreshes_a_stale_tree_use_stamp() {
    use std::os::unix::fs::MetadataExt;
    let dir = tempfile::tempdir().unwrap();
    let store = Store::at(dir.path().join("store/files"));
    let dep_path = "probe@1.0.0";
    let pkg = LockedPackage {
        name: "probe".to_string(),
        version: "1.0.0".to_string(),
        dep_path: dep_path.to_string(),
        ..Default::default()
    };
    let linker = Linker::new_with_gvs(&store, LinkStrategy::Reflink, false);
    let mut index = PackageIndex::default();
    index.insert(
        "index.js".to_string(),
        store.import_bytes(b"module.exports=1\n", false).unwrap(),
    );
    let tree = store.tree_path(&aube_store::tree_key(
        &linker.virtual_store_subdir(dep_path),
        &index,
    ));
    let materialize = |project: &str| {
        let aube_dir = dir.path().join(project).join("node_modules/.aube");
        std::fs::create_dir_all(&aube_dir).unwrap();
        linker
            .ensure_in_aube_dir(
                &aube_dir,
                dep_path,
                &aube_lockfile::LockfileGraph::default(),
                &pkg,
                &index,
                &mut LinkStats::default(),
                None,
            )
            .expect("materialize");
    };

    materialize("a");
    let built = std::fs::metadata(&tree).expect("tree tier must have been built");
    let two_days_ago = std::time::SystemTime::now() - std::time::Duration::from_secs(2 * 86_400);
    std::fs::File::open(&tree)
        .and_then(|f| f.set_modified(two_days_ago))
        .unwrap();

    materialize("b");
    let reused = std::fs::metadata(&tree).unwrap();
    assert_eq!(
        reused.ino(),
        built.ino(),
        "the existing tree must be reused, not rebuilt"
    );
    let age = std::time::SystemTime::now()
        .duration_since(reused.modified().unwrap())
        .unwrap_or_default();
    assert!(
        age.as_secs() < 3600,
        "reusing the tree must refresh its use stamp, but it is {}s old",
        age.as_secs()
    );
}

// nub#566 / nub#576: a POPULATED real directory sitting in a
// shared-store entry's slot must be replaced by the link, not collide
// with it. The slot gets that shape whenever a tree materialized
// per-project (a `CI=1` / project-local-store install, or a package
// leaving the disk-materialize eject set) is relinked with the shared
// store on. `classify_entry_state` correctly calls it `Stale`, but the
// removal that used to run was non-recursive, so it failed silently and
// the link creation then aborted the whole install with `EEXIST` on
// Unix / `ERROR_ALREADY_EXISTS` (os 183) on Windows.
#[test]
fn gvs_relink_replaces_a_populated_real_dir_in_the_entry_slot() {
    let dir = tempfile::tempdir().unwrap();
    let project_dir = dir.path().join("project");
    let (store, indices) = setup_store_with_files(dir.path());
    let graph = make_graph();
    let linker = Linker::new_with_gvs(&store, LinkStrategy::Copy, true).with_hoist(false);

    linker.link_all(&project_dir, &graph, &indices).unwrap();

    // Rewrite one entry into the per-project shape: a real directory
    // holding the package, exactly what a GVS-off install leaves behind.
    let entry = project_dir
        .join("node_modules/.aube")
        .join(dep_path_to_filename(
            "bar@2.0.0",
            DEFAULT_VIRTUAL_STORE_DIR_MAX_LENGTH,
        ));
    try_remove_entry(&entry);
    let pkg_dir = entry.join("node_modules/bar");
    std::fs::create_dir_all(&pkg_dir).unwrap();
    std::fs::write(pkg_dir.join("index.js"), b"stale per-project copy").unwrap();
    assert!(aube_util::fs::is_real_dir(&entry));

    linker
        .link_all(&project_dir, &graph, &indices)
        .expect("relink must reclaim a populated per-project entry, not collide with it");

    assert!(
        std::fs::read_link(&entry).is_ok(),
        "entry must end up a link into the shared store"
    );
    assert!(entry.join("node_modules/bar/index.js").exists());
}

// The workspace twin of the test above. `link_all` and `link_workspace`
// carry near-duplicate step-1 GVS-populate loops, and the fix for
// nub#566 / nub#576 landed only in `link_all` — so the identical
// `EntryState::Stale` arm here kept its non-recursive removal and a
// WORKSPACE wedged permanently on os-183 where a single-package project
// recovered. Confirmed on a real Windows box against
// `0.6.0-canary.20260729.129`: same fixture, same perturbation, same
// command — single package exit 0, workspace exit 1 with
// `failed to link workspace node_modules`.
//
// Reached deliberately rather than naturally: the mode-change wipe in
// `detect_aube_dir_gvs_mode` normally pre-empts a mixed tree, and that
// wipe is a DIFFERENT layer. Any other source of one — a partial cache
// restore, a crash, external tooling — lands straight here.
#[test]
fn gvs_workspace_relink_replaces_a_populated_real_dir_in_the_entry_slot() {
    let dir = tempfile::tempdir().unwrap();
    let root_dir = dir.path().join("workspace");
    let (store, indices) = setup_store_with_files(dir.path());

    // Two members sharing one dependency, so the entry under test is
    // reached from more than one importer.
    let mut graph = make_graph();
    let foo = graph.importers.get(".").cloned().unwrap_or_default();
    graph
        .importers
        .insert("packages/a".to_string(), foo.clone());
    graph.importers.insert("packages/b".to_string(), foo);

    let linker = Linker::new_with_gvs(&store, LinkStrategy::Copy, true).with_hoist(false);
    linker
        .link_workspace(&root_dir, &graph, &indices, &BTreeMap::new())
        .unwrap();

    // Rewrite one shared entry into the per-project shape.
    let entry = root_dir
        .join("node_modules/.aube")
        .join(dep_path_to_filename(
            "bar@2.0.0",
            DEFAULT_VIRTUAL_STORE_DIR_MAX_LENGTH,
        ));
    try_remove_entry(&entry);
    let pkg_dir = entry.join("node_modules/bar");
    std::fs::create_dir_all(&pkg_dir).unwrap();
    std::fs::write(pkg_dir.join("index.js"), b"stale per-project copy").unwrap();
    assert!(aube_util::fs::is_real_dir(&entry));

    linker
        .link_workspace(&root_dir, &graph, &indices, &BTreeMap::new())
        .expect("workspace relink must reclaim a populated per-project entry, not collide with it");

    assert!(
        std::fs::read_link(&entry).is_ok(),
        "entry must end up a link into the shared store"
    );
    assert!(entry.join("node_modules/bar/index.js").exists());
}

// `is_real_dir` exists to tell a plain directory apart from a
// directory-SHAPED link, so the link case is the whole point — and it is
// only meaningful against the real primitive: `create_dir_link` writes a
// Unix symlink on Unix and an NTFS junction on Windows, and a junction
// reports `is_dir() == true` / `is_symlink() == false`, which is what
// defeats the obvious file-type test.
#[test]
fn is_real_dir_distinguishes_a_plain_dir_from_a_dir_shaped_link() {
    let tmp = tempfile::tempdir().unwrap();
    let real = tmp.path().join("real");
    std::fs::create_dir(&real).unwrap();
    let file = tmp.path().join("file");
    std::fs::write(&file, b"x").unwrap();
    let link = tmp.path().join("link");
    sys::create_dir_link(&real, &link).unwrap();

    assert!(aube_util::fs::is_real_dir(&real));
    assert!(!aube_util::fs::is_real_dir(&link));
    assert!(!aube_util::fs::is_real_dir(&file));
    assert!(!aube_util::fs::is_real_dir(&tmp.path().join("missing")));
}

// `node_modules/<name>` written by an incumbent npm or yarn is a POPULATED
// REAL directory, and reclaiming that slot is the linker's job — unlike the
// generic-helper case below, this caller OWNS the entry. On Windows
// `remove_dir` cannot evict one and the `remove_file` fallback answers os 5,
// which the retry ladder reads as transient, so `nub install` over an npm
// tree burned ~10s and then aborted with a bare `Access is denied`.
// Reproduced on 0.6.0 and canary.
//
// NOTE: on Unix this exercises the `cfg(not(windows))` branch, which has
// always recursed — so it passes with or without the fix here. Its value is
// the windows-latest leg of `aube-parity`; do not read a local green as
// evidence the fix works.
#[test]
fn reconcile_top_level_link_reclaims_an_incumbent_package_manager_tree() {
    let tmp = tempfile::tempdir().unwrap();
    let store_pkg = tmp.path().join("store/express");
    std::fs::create_dir_all(&store_pkg).unwrap();
    std::fs::write(store_pkg.join("index.js"), b"//ours").unwrap();

    // What `npm install` leaves behind: a real directory holding real files.
    let link_path = tmp.path().join("node_modules/express");
    std::fs::create_dir_all(link_path.join("lib")).unwrap();
    std::fs::write(link_path.join("package.json"), b"{}").unwrap();

    assert!(
        !crate::link::reconcile_top_level_link(&link_path, &store_pkg).unwrap(),
        "an incumbent tree must be reclaimed, not reported as already correct"
    );
    assert!(
        link_path.symlink_metadata().is_err(),
        "incumbent tree survived, so the create_dir_link that follows would collide"
    );

    // The slot is free and the real link lands in it.
    sys::create_dir_link(&store_pkg, &link_path).unwrap();
    assert_eq!(
        std::fs::read(link_path.join("index.js")).unwrap(),
        b"//ours"
    );
}

// A junction is the other shape reaching that removal, and its TARGET must
// survive being unlinked — the recursion is gated on `is_real_dir` precisely
// so it cannot follow one.
#[test]
fn reconcile_top_level_link_unlinks_a_stale_link_without_touching_its_target() {
    let tmp = tempfile::tempdir().unwrap();
    let old_target = tmp.path().join("store/old");
    std::fs::create_dir_all(&old_target).unwrap();
    std::fs::write(old_target.join("keep.js"), b"keep").unwrap();
    let new_target = tmp.path().join("store/new");
    std::fs::create_dir_all(&new_target).unwrap();

    let link_path = tmp.path().join("node_modules/pkg");
    std::fs::create_dir_all(link_path.parent().unwrap()).unwrap();
    sys::create_dir_link(&old_target, &link_path).unwrap();

    assert!(!crate::link::reconcile_top_level_link(&link_path, &new_target).unwrap());
    assert!(link_path.symlink_metadata().is_err(), "link not reclaimed");
    assert_eq!(
        std::fs::read(old_target.join("keep.js")).unwrap(),
        b"keep",
        "reclaiming the link recursed through it and destroyed the old target"
    );
}

// `create_dir_link` is the last writer before the install aborts, so it
// carries its own clear-and-retry for a leftover link in the slot. The
// restraint is deliberate and load-bearing: a POPULATED directory is a
// real conflict a generic helper must not silently destroy, and the
// caller that owns the slot clears it instead (see the test above).
#[test]
fn create_dir_link_reclaims_a_leftover_link_but_not_a_populated_dir() {
    let tmp = tempfile::tempdir().unwrap();
    let target = tmp.path().join("target");
    let other = tmp.path().join("other");
    std::fs::create_dir(&target).unwrap();
    std::fs::create_dir(&other).unwrap();

    let slot = tmp.path().join("slot");
    sys::create_dir_link(&other, &slot).unwrap();
    sys::create_dir_link(&target, &slot).expect("a stale link in the slot is reclaimed");

    let occupied = tmp.path().join("occupied");
    std::fs::create_dir_all(occupied.join("node_modules/pkg")).unwrap();
    assert_eq!(
        sys::create_dir_link(&target, &occupied)
            .expect_err("a populated dir must surface, not be wiped")
            .kind(),
        std::io::ErrorKind::AlreadyExists
    );
    assert!(occupied.join("node_modules/pkg").exists());
}

// pnpm surfaces workspace members in the root `node_modules` alongside the
// registry packages a hoist pattern matches, and takes them from the project
// list rather than the dependency graph — so a member nothing depends on is
// still hoisted. Verified against pnpm 10.15.1 on a two-member workspace with
// `public-hoist-pattern=*`: root `node_modules` held `alpha beta debug ms`,
// where `alpha`/`beta` are the members and `debug`/`ms` the registry deps
// proving the pass ran. Flipping `hoist-workspace-packages=false` left
// `debug ms` — the control the second half of this test mirrors.
#[test]
fn public_hoist_surfaces_workspace_members_in_the_root_modules_dir() {
    let dir = tempfile::tempdir().unwrap();
    let root_dir = dir.path().join("workspace");
    let (store, indices) = setup_store_with_files(dir.path());

    let member_dir = root_dir.join("packages/alpha");
    std::fs::create_dir_all(&member_dir).unwrap();
    std::fs::write(member_dir.join("package.json"), br#"{"name":"alpha"}"#).unwrap();

    let mut workspace_dirs = BTreeMap::new();
    workspace_dirs.insert("alpha".to_string(), member_dir);

    let graph = make_graph();

    Linker::new(&store, LinkStrategy::Copy)
        .with_public_hoist_pattern(&["*".to_string()])
        .link_workspace(&root_dir, &graph, &indices, &workspace_dirs)
        .unwrap();
    assert!(
        root_dir.join("node_modules/alpha/package.json").exists(),
        "a workspace member matched by the public-hoist pattern must reach the root node_modules"
    );

    // Control: same fixture, workspace hoisting off. Without it, the assertion
    // above could pass because some other pass linked the member.
    let off_root = dir.path().join("workspace-off");
    let off_member = off_root.join("packages/alpha");
    std::fs::create_dir_all(&off_member).unwrap();
    std::fs::write(off_member.join("package.json"), br#"{"name":"alpha"}"#).unwrap();
    let mut off_dirs = BTreeMap::new();
    off_dirs.insert("alpha".to_string(), off_member);

    Linker::new(&store, LinkStrategy::Copy)
        .with_public_hoist_pattern(&["*".to_string()])
        .with_hoist_workspace_packages(false)
        .link_workspace(&off_root, &graph, &indices, &off_dirs)
        .unwrap();
    assert!(
        !off_root.join("node_modules/alpha").exists(),
        "hoist_workspace_packages=false must leave workspace members out of the root"
    );
}

/// Whether `app` gets the project it depends on, and the root one that nobody does, with
/// `hoist-workspace-packages=false`.
fn projects_linked_without_hoisting(layout: NodeLinker) -> [bool; 2] {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("ws");
    let projects = ["app", "lib", "other"].map(|name| {
        let project = root.join("packages").join(name);
        std::fs::create_dir_all(&project).unwrap();
        (name.to_string(), project)
    });
    let (store, indices) = setup_store_with_files(dir.path());
    let mut graph = make_graph();
    // The resolver leaves the package of a project out.
    let lib = DirectDep {
        name: "lib".to_string(),
        dep_path: "lib@1.0.0".to_string(),
        dep_type: DepType::Production,
        specifier: Some("workspace:*".to_string()),
    };
    graph.importers.insert("packages/app".into(), vec![lib]);

    Linker::new(&store, LinkStrategy::Copy)
        .with_node_linker(layout)
        .with_public_hoist_pattern(&["*".to_string()])
        .with_hoist_workspace_packages(false)
        .link_workspace(&root, &graph, &indices, &projects.into())
        .unwrap();
    ["packages/app/node_modules/lib", "node_modules/other"].map(|link| root.join(link).exists())
}

#[test]
fn a_project_gets_the_one_it_depends_on_if_none_is_hoisted() {
    let linked = projects_linked_without_hoisting(NodeLinker::Isolated);
    assert_eq!(linked, [true, false]);
}

#[test]
fn a_project_gets_the_one_it_depends_on_if_none_is_hoisted_in_the_hoisted_layout() {
    let linked = projects_linked_without_hoisting(NodeLinker::Hoisted);
    assert_eq!(linked, [true, false]);
}

/// Projects named like the packages `foo` and `bar`. `foo` depends on `bar`.
fn projects_named_like_packages(root: &Path) -> BTreeMap<String, PathBuf> {
    let project = |name: &str| {
        let project = root.join("packages").join(name);
        std::fs::create_dir_all(&project).unwrap();
        std::fs::write(project.join("package.json"), "{}").unwrap();
        std::fs::write(project.join("index.js"), "the project").unwrap();
        (name.to_string(), project)
    };
    ["foo", "bar"].map(project).into()
}

#[test]
fn a_package_goes_around_a_project_of_its_name_in_the_hoisted_layout() {
    const FOO: &str = "module.exports = 'foo';";
    const BAR: &str = "module.exports = 'bar';";
    const PROJECT: &str = "the project";
    let root_has_bar = [
        ("node_modules/bar", PROJECT),
        ("node_modules/foo/node_modules/bar", BAR),
    ];
    let app_has_bar = [
        ("app/node_modules/bar", PROJECT),
        ("app/node_modules/foo", FOO),
        ("app/node_modules/foo/node_modules/bar", BAR),
    ];
    let cases = [
        (
            HoistingLimits::None,
            ["foo bar@project bar", ""],
            &root_has_bar[..],
        ),
        (
            HoistingLimits::None,
            ["foo@project", "foo bar@project"],
            &app_has_bar,
        ),
        (
            HoistingLimits::Workspaces,
            ["", "foo bar@project bar"],
            &app_has_bar,
        ),
    ];
    for (limits, importers, expected) in cases {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("ws");
        let projects = projects_named_like_packages(&root);
        let (store, indices) = setup_store_with_files(dir.path());
        let mut graph = make_graph();
        for (importer, rows) in [".", "app"].into_iter().zip(importers) {
            // The resolver leaves the package of a project out. Bun's lockfile has a row for
            // each section, so one name can have both.
            let row = |row: &str| {
                let dep_path = match row {
                    "foo" => "foo@1.0.0",
                    "bar" => "bar@2.0.0",
                    project => project,
                };
                DirectDep {
                    name: row.trim_end_matches("@project").to_string(),
                    dep_path: dep_path.to_string(),
                    dep_type: DepType::Production,
                    specifier: None,
                }
            };
            let rows = rows.split_whitespace().map(row).collect();
            graph.importers.insert(importer.to_string(), rows);
        }

        Linker::new(&store, LinkStrategy::Copy)
            .with_node_linker(NodeLinker::Hoisted)
            .with_hoisting_limits(limits)
            .link_workspace(&root, &graph, &indices, &projects)
            .unwrap();

        let found: Vec<_> = expected
            .iter()
            .map(|(at, _)| std::fs::read_to_string(root.join(at).join("index.js")))
            .map(Result::unwrap_or_default)
            .collect();
        let expected: Vec<_> = expected.iter().map(|(_, has)| *has).collect();
        assert_eq!(found, expected, "{limits:?} {importers:?}");
    }
}

#[test]
fn a_package_replaces_the_link_that_an_older_version_put_in_its_place() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("ws");
    let project = projects_named_like_packages(&root).remove("bar").unwrap();
    let (store, indices) = setup_store_with_files(dir.path());
    let graph = make_graph();
    let linker = Linker::new(&store, LinkStrategy::Copy).with_node_linker(NodeLinker::Hoisted);
    let linked = linker.link_all(&root, &graph, &indices).unwrap();
    let bar = root.join("node_modules/bar");
    std::fs::remove_dir_all(&bar).unwrap();
    sys::create_dir_link(&project, &bar).unwrap();

    let unchanged = graph.packages.keys().cloned().collect();
    let reusable = ReusableHoisted::new(unchanged, &linked.hoisted_placements.unwrap());
    let linker = linker.with_reusable_hoisted(reusable);
    linker.link_all(&root, &graph, &indices).unwrap();

    let found = [&bar, &project].map(|at| std::fs::read_to_string(at.join("index.js")).unwrap());
    assert_eq!(found, ["module.exports = 'bar';", "the project"]);
}

#[test]
fn a_link_names_what_projects_depend_on_and_do_not_find() {
    let row = |name: &str, specifier: Option<&str>| DirectDep {
        name: name.to_string(),
        dep_path: format!("{name}@1.0.0"),
        dep_type: DepType::Production,
        specifier: specifier.map(str::to_string),
    };
    for layout in [NodeLinker::Isolated, NodeLinker::Hoisted] {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("ws");
        for project in ["packages/app", "packages/lib"] {
            std::fs::create_dir_all(root.join(project)).unwrap();
        }
        let projects = BTreeMap::from([("lib".to_string(), root.join("packages/lib"))]);
        let (store, indices) = setup_store_with_files(dir.path());
        let mut graph = make_graph();
        let app = ["foo", "later", "lib", "gone"].map(|name| row(name, Some("^1.0.0")));
        graph.importers.insert("packages/app".into(), app.into());
        let later = LockedPackage {
            name: "later".to_string(),
            dep_path: "later@1.0.0".to_string(),
            local_source: Some(aube_lockfile::LocalSource::Link("packages/later".into())),
            ..Default::default()
        };
        graph.packages.insert(later.dep_path.clone(), later);

        let linker = Linker::new(&store, LinkStrategy::Copy).with_node_linker(layout);
        linker
            .link_workspace(&root, &graph, &indices, &projects)
            .unwrap();
        // Found, but not by this link.
        std::fs::create_dir_all(dir.path().join("node_modules/gone")).unwrap();
        let gone = ("packages/app", "gone");
        assert_eq!(linker.unlinked(&root, &graph), [gone]);

        // One layout has a link for each project, to here. The other shares the root's package.
        let foo = match layout {
            NodeLinker::Isolated => "node_modules/.aube/foo@1.0.0",
            NodeLinker::Hoisted => "node_modules/foo",
        };
        std::fs::remove_dir_all(root.join(foo)).unwrap();
        let found = linker.unlinked(&root, &graph);
        assert_eq!(found, [(".", "foo"), ("packages/app", "foo"), gone]);

        std::fs::remove_dir_all(root.join("packages/app/node_modules")).unwrap();
        graph.importers.remove(".");
        graph
            .importers
            .insert("packages/app".into(), vec![row("lib", Some("^1.0.0"))]);
        let linker = linker.with_hoist_workspace_packages(false);
        let found = linker.unlinked(&root, &graph);
        assert_eq!(found, [("packages/app", "lib")]);

        // Nobody asked for these links.
        graph.importers.remove("packages/app");
        let of_npm = aube_lockfile::NpmNode::Link("packages/lib".into());
        graph.npm_tree = [("node_modules/lib".to_string(), of_npm)].into();
        graph.importers.insert(".".into(), vec![row("gone", None)]);
        assert!(linker.unlinked(&root, &graph).is_empty());
        graph
            .importers
            .insert(".".into(), vec![row("gone", Some("^1.0.0"))]);
        assert_eq!(linker.unlinked(&root, &graph), [(".", "gone")]);
        let linker = linker.with_virtual_store_only(true);
        assert!(linker.unlinked(&root, &graph).is_empty());
    }
}

// Under the global virtual store a disk-materialized or project-local package
// is a real directory named by dep_path alone, so a changed patch never moved
// it. The patch-change wipe used to run only without the global store, so
// `patch-commit` wrote the patched copy into the shared store, recorded the
// patch as applied, and kept serving the old project-local bytes.
#[test]
fn patch_change_rewrites_project_local_entries_under_gvs() {
    for layout in ["disk-materialized", "project-local"] {
        let dir = tempfile::tempdir().unwrap();
        let project_dir = dir.path().join("project");
        std::fs::create_dir_all(&project_dir).unwrap();
        let (store, indices) = setup_store_with_files(dir.path());
        let graph = make_graph();
        // The install folds the patch into foo's graph hash, so its
        // shared-store subdir moves with the patch while `.aube/foo@1.0.0`
        // keeps its name.
        let link = |patches: crate::Patches, hash: &str| {
            let linker = Linker::new_with_gvs(&store, LinkStrategy::Copy, true)
                .with_hoist(false)
                .with_graph_hashes(GraphHashes {
                    node_hash: [("foo@1.0.0".to_string(), hash.to_string())].into(),
                })
                .with_patches(patches);
            let linker = if layout == "disk-materialized" {
                linker.with_disk_materialize(&["foo".to_string()])
            } else {
                linker.with_project_local_dep_paths(["foo@1.0.0".to_string()])
            };
            linker.link_all(&project_dir, &graph, &indices).unwrap();
            std::fs::read_to_string(project_dir.join("node_modules/foo/index.js")).unwrap()
        };
        let patched = patch_of_foo(FOO_PATCH);

        assert_eq!(link(Default::default(), "1111"), "module.exports = 'foo';");
        assert_eq!(
            link(patched.clone(), "2222"),
            "module.exports = 'patched';",
            "{layout}: patch-commit must rewrite the project-local entry"
        );
        assert_eq!(
            link(patched, "2222"),
            "module.exports = 'patched';",
            "{layout}: a relink with the patch unchanged keeps it applied"
        );
        assert_eq!(
            link(Default::default(), "1111"),
            "module.exports = 'foo';",
            "{layout}: patch-remove must restore the unpatched bytes"
        );
    }
}

// A link that fails after it rewrote an entry never reaches the record of what
// it applied. The patch going back to what the record says must still rewrite it.
#[test]
fn a_patch_reverted_after_a_failed_link_is_reverted_in_the_tree() {
    let dir = tempfile::tempdir().unwrap();
    let project_dir = dir.path().join("project");
    std::fs::create_dir_all(&project_dir).unwrap();
    let (store, indices) = setup_store_with_files(dir.path());
    let graph = make_graph();
    let patch = "--- a/index.js\n+++ b/index.js\n@@ -1 +1 @@\n-module.exports = 'foo';\n\\ No newline at end of file\n+module.exports = 'patched';\n\\ No newline at end of file\n";
    let link = |patches: crate::Patches| {
        Linker::new_with_gvs(&store, LinkStrategy::Copy, false)
            .with_hoist(false)
            .with_patches(patches)
            .link_all(&project_dir, &graph, &indices)
    };
    let nm = project_dir.join("node_modules");
    let foo = || std::fs::read_to_string(nm.join("foo/index.js")).unwrap();
    link(Default::default()).unwrap();

    let bar = &indices["bar@2.0.0"]["index.js"].store_path;
    let hidden = dir.path().join("hidden");
    std::fs::rename(bar, &hidden).unwrap();
    // macOS clones the whole package from here and reads no stored file.
    if store.trees_dir().exists() {
        std::fs::remove_dir_all(store.trees_dir()).unwrap();
    }
    std::fs::remove_dir_all(nm.join(".aube/bar@2.0.0")).unwrap();
    link(patch_of_foo(patch)).unwrap_err();
    assert_eq!(foo(), "module.exports = 'patched';");

    std::fs::rename(&hidden, bar).unwrap();
    link(Default::default()).unwrap();
    assert_eq!(foo(), "module.exports = 'foo';");
}

// A sidecar from a linker that skipped the wipe under the global store may
// record a patch its entry never received, or one it did receive that has
// since been removed. Either way an old-format record must not be trusted:
// every entry it names gets rewritten once.
#[test]
fn unversioned_applied_patches_record_is_not_trusted() {
    let dir = tempfile::tempdir().unwrap();
    let project_dir = dir.path().join("project");
    std::fs::create_dir_all(&project_dir).unwrap();
    let (store, indices) = setup_store_with_files(dir.path());
    let graph = make_graph();
    let patch = "--- a/index.js\n+++ b/index.js\n@@ -1 +1 @@\n-module.exports = 'foo';\n\\ No newline at end of file\n+module.exports = 'patched';\n\\ No newline at end of file\n";
    let patches = patch_of_foo(patch);
    let hash = crate::patches::current_patch_hashes(&patches)["foo@1.0.0"].clone();
    let nm = project_dir.join("node_modules");
    let sidecar = nm.join(crate::patches::applied_patches_sidecar_name());
    let legacy_record = || {
        std::fs::write(&sidecar, format!("{{\"foo@1.0.0\":\"{hash}\"}}")).unwrap();
    };
    let link = |patches: crate::Patches| {
        Linker::new_with_gvs(&store, LinkStrategy::Copy, true)
            .with_hoist(false)
            .with_disk_materialize(&["foo".to_string()])
            .with_patches(patches)
            .link_all(&project_dir, &graph, &indices)
            .unwrap();
        std::fs::read_to_string(nm.join("foo/index.js")).unwrap()
    };

    // Unpatched bytes under a record claiming the patch: the state 0.11.3 left.
    link(Default::default());
    legacy_record();
    assert_eq!(link(patches.clone()), "module.exports = 'patched';");

    // Patched bytes under a legacy record, then the patch is removed.
    legacy_record();
    assert_eq!(link(Default::default()), "module.exports = 'foo';");
    assert!(!sidecar.exists(), "no patches left means no record");
}
