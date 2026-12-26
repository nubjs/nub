//! Whether each local (`file:`, `portal:`) package's own manifest still matches what the lockfile
//! records for it.
//!
//! The importer drift check in `aube-lockfile` compares the specifiers the importers declare, and
//! `file:./pkg` reads the same after that package's dependencies change. This is the counterpart
//! of pnpm's `localDirectoryDepIsUpToDate`. It reports drift only on evidence it can verify from
//! disk: a spec it cannot judge offline (a tag, a git or tarball URL, `workspace:`, `catalog:`,
//! an overridden name) counts as up to date.

use crate::local_source::{LocalManifest, read_local_manifest};
use crate::manifest_rewrite::rewrite_dependency;
use crate::semver_util::{is_semver_range, strip_alias_prefix, version_satisfies};
use crate::{DependencyPolicy, Error, ReadPackageHook};
use aube_lockfile::{LocalSource, LockedPackage, LockfileGraph};
use aube_util::name_match::NamePatternSet;
use aube_util::overrides::OverrideMap;
use aube_util::path::normalize_lexical;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

/// Leave only the dependencies of a local package that a resolve looks for: what the package
/// ships isn't among them, nor an optional one the project ignores. The resolver enqueues these
/// and [`local_dependency_drift`] expects them.
pub(crate) fn drop_unresolved(
    dependencies: &mut BTreeMap<String, String>,
    optional_dependencies: &mut BTreeMap<String, String>,
    bundled: &[String],
    ignored_optional: &BTreeSet<String>,
) {
    dependencies.retain(|dep, _| !bundled.contains(dep));
    optional_dependencies
        .retain(|dep, _| !bundled.contains(dep) && !ignored_optional.matches_name(dep));
}

/// What [`local_dependency_drift`] needs besides the lockfile graph.
pub struct LocalDependencyContext<'a> {
    /// The directory lockfile paths are relative to.
    pub project_root: &'a Path,
    pub manifests: &'a LocalManifests,
    /// Override selectors in effect. A dependency one of them targets is not compared, since the
    /// lockfile records the replacement; a changed override is drift of its own.
    pub overrides: &'a OverrideMap,
    pub ignored_optional: &'a BTreeSet<String>,
    /// Workspace member names, which a plain range may link instead of resolving.
    pub workspace_packages: &'a BTreeSet<String>,
    /// What a `--frozen-lockfile` install links, when the comparison is for one. It accepts an
    /// optional dependency the lockfile lacks, since one that failed to resolve is never recorded,
    /// and whatever a rewrite adds, since versions up to 0.11.9 left most of that out.
    pub frozen: Option<&'a LockfileGraph>,
    /// The lockfile lists the peers that a package declares, and none that a rewrite adds: npm's.
    pub declared_peers_only: bool,
}

/// The manifest of each local package a lockfile holds, as a resolve rewrites it. The
/// `readPackage` hook runs in a process of its own, so every verdict an install draws about the
/// manifests reads this one value.
#[derive(Default)]
pub struct LocalManifests(BTreeMap<PathBuf, ReadManifest>);

struct ReadManifest {
    manifest: LocalManifest,
    /// The names that a rewrite added to one of the dependency maps.
    added: BTreeSet<String>,
}

impl LocalManifests {
    /// The manifests of those among `packages` that are local, which are the ones
    /// [`local_dependency_drift`] compares.
    ///
    /// `projects` has the importer path of each workspace project by the directory a copy of
    /// it is made from. A copy depends on what the project's own `package.json` says, wherever
    /// it is published from.
    pub async fn read<'a>(
        packages: impl IntoIterator<Item = &'a LockedPackage>,
        project_root: &Path,
        projects: &BTreeMap<String, &str>,
        policy: &DependencyPolicy,
        mut hook: Option<&mut Box<dyn ReadPackageHook>>,
    ) -> Result<Self, Error> {
        let mut manifests = BTreeMap::new();
        for pkg in packages {
            let Some((local, path)) = compared_source(pkg) else {
                continue;
            };
            // Peer-context copies of one package share its manifest.
            if manifests.contains_key(path) {
                continue;
            }
            let project = match local {
                LocalSource::Directory(_) => projects.get(&local.path_posix()),
                _ => None,
            };
            let project = project.map(|importer| LocalSource::Directory(importer.into()));
            // A missing or unreadable target fails the fetch with its own error.
            let Ok(declared) = read_local_manifest(project.as_ref().unwrap_or(local), project_root)
            else {
                continue;
            };
            let mut extended = declared.clone();
            if let Some(rules) = &policy.recorded_extensions {
                rules.extend(&mut extended, Some(local))?;
            }
            if declared.name.is_empty() {
                extended.name = pkg.registry_name().to_string();
            }
            let hook = hook.as_deref_mut();
            let manifest = rewrite_dependency(extended, policy, hook).await?;
            let added = added_names(&declared, &manifest);
            manifests.insert(path.to_path_buf(), ReadManifest { manifest, added });
        }
        Ok(Self(manifests))
    }
}

/// Where a package is whose locked dependencies follow from a manifest on disk. Those of a
/// `link:` package are not recorded, so there is nothing to compare.
fn compared_source(pkg: &LockedPackage) -> Option<(&LocalSource, &Path)> {
    match pkg.local_source.as_ref()? {
        local @ (LocalSource::Directory(path)
        | LocalSource::Tarball(path)
        | LocalSource::Portal(path)) => Some((local, path)),
        _ => None,
    }
}

fn added_names(declared: &LocalManifest, rewritten: &LocalManifest) -> BTreeSet<String> {
    fn missing<'a, V>(
        from: &'a BTreeMap<String, V>,
        among: &'a BTreeMap<String, V>,
    ) -> impl Iterator<Item = &'a String> {
        among.keys().filter(|name| !from.contains_key(*name))
    }
    missing(&declared.dependencies, &rewritten.dependencies)
        .chain(missing(
            &declared.optional_dependencies,
            &rewritten.optional_dependencies,
        ))
        .chain(missing(
            &declared.peer_dependencies,
            &rewritten.peer_dependencies,
        ))
        .chain(missing(
            &declared.peer_dependencies_meta,
            &rewritten.peer_dependencies_meta,
        ))
        .cloned()
        .collect()
}

/// Each `file:` tarball a lockfile holds, hashed once and compared with the
/// checksum its entry records. Every verdict an install draws about the archives
/// reads this one value: a frozen install's own, and whether a plain install
/// would still update the lockfile.
pub struct LocalArchives(Vec<LocalArchive>);

struct LocalArchive {
    dep_path: String,
    /// The package and its specifier, as a reason names it.
    label: String,
    state: ArchiveState,
}

#[derive(Clone, Copy)]
enum ArchiveState {
    Matches,
    Changed,
    Unrecorded,
}

impl LocalArchives {
    pub fn read(graph: &LockfileGraph, project_root: &Path) -> Self {
        // Peer-context copies of one package share its archive and checksum.
        let mut read: BTreeMap<(&Path, Option<&str>), Option<ArchiveState>> = BTreeMap::new();
        let mut archives = Vec::new();
        for (dep_path, pkg) in &graph.packages {
            let Some(local @ LocalSource::Tarball(path)) = &pkg.local_source else {
                continue;
            };
            let integrity = pkg.integrity.as_deref();
            let state = *read.entry((path.as_path(), integrity)).or_insert_with(|| {
                let path = project_root.join(path);
                // A missing archive fails the fetch with its own error.
                match integrity {
                    Some(integrity) => aube_store::local_archive_matches(&path, integrity)
                        .ok()
                        .map(|matches| {
                            if matches {
                                ArchiveState::Matches
                            } else {
                                ArchiveState::Changed
                            }
                        }),
                    None => path.is_file().then_some(ArchiveState::Unrecorded),
                }
            });
            if let Some(state) = state {
                archives.push(LocalArchive {
                    dep_path: dep_path.clone(),
                    label: format!("{} ({})", pkg.name, local.specifier()),
                    state,
                });
            }
        }
        Self(archives)
    }

    /// Why the archives and the lockfile disagree. Kept apart from the
    /// manifest comparison: every pnpm refuses a changed archive under
    /// `--frozen-lockfile`. `frozen` is what such an install links: it
    /// answers for no other archive, and passes an entry with no checksum. An
    /// install that may rewrite the lockfile updates every entry, and gives
    /// each a checksum.
    pub fn drift(&self, frozen: Option<&LockfileGraph>) -> Option<String> {
        self.0.iter().find_map(|archive| {
            if frozen.is_some_and(|linked| !linked.packages.contains_key(&archive.dep_path)) {
                return None;
            }
            let reason = match archive.state {
                ArchiveState::Changed => "the archive changed",
                ArchiveState::Unrecorded if frozen.is_none() => {
                    "the lockfile records no checksum for the archive"
                }
                ArchiveState::Unrecorded | ArchiveState::Matches => return None,
            };
            Some(format!("{}: {reason}", archive.label))
        })
    }
}

/// Why a local package's locked dependencies no longer match its manifest, if they don't.
pub fn local_dependency_drift(
    graph: &LockfileGraph,
    context: &LocalDependencyContext<'_>,
) -> Option<String> {
    let overridden: BTreeSet<String> = crate::override_rule::compile(context.overrides)
        .into_iter()
        .filter(|rule| rule.replacement.is_some())
        .map(|rule| rule.target.name)
        .collect();
    if let Some(reason) = moved_dependency(graph, context.project_root) {
        return Some(reason);
    }
    graph.packages.iter().find_map(|(dep_path, pkg)| {
        let (local, path) = compared_source(pkg)?;
        let read = context.manifests.0.get(path)?;
        // A frozen install refuses an archive that differs from its recorded checksum
        // ([`LocalArchives::drift`]), and one that matches can only declare what was locked. One
        // with no checksum is compared where the install links it.
        if matches!(local, LocalSource::Tarball(_))
            && let Some(linked) = context.frozen
            && (pkg.integrity.is_some() || !linked.packages.contains_key(dep_path))
        {
            return None;
        }
        package_drift(graph, pkg, read, &overridden, context)
            .map(|reason| format!("{} ({}): {reason}", pkg.name, local.specifier()))
    })
}

/// A project's own `file:` dependency that the lockfile has somewhere else, where nothing is.
/// Versions up to 0.11.9 wrote such a path with `lockfileDir`.
fn moved_dependency(graph: &LockfileGraph, project_root: &Path) -> Option<String> {
    graph.importers.iter().find_map(|(importer, dependencies)| {
        let directory = project_root.join(importer);
        dependencies.iter().find_map(|dependency| {
            let spec = dependency.specifier.as_deref()?;
            let package = graph.packages.get(&dependency.dep_path)?;
            let locked = package.local_source.as_ref()?;
            let is_gone = !project_root.join(locked.path()?).exists();
            let has_moved = is_gone && path_moved(spec, Some(locked), &directory, project_root);
            let (name, locked) = (&dependency.name, locked.specifier());
            has_moved.then(|| format!("{name}: manifest says {spec}, lockfile says {locked}"))
        })
    })
}

fn package_drift(
    graph: &LockfileGraph,
    pkg: &LockedPackage,
    read: &ReadManifest,
    overridden: &BTreeSet<String>,
    context: &LocalDependencyContext<'_>,
) -> Option<String> {
    let ReadManifest { manifest, added } = read;
    let bundled_dependencies = manifest.bundled_names();
    let LocalManifest {
        peer_dependencies,
        peer_dependencies_meta,
        ..
    } = manifest;
    let mut dependencies = manifest.dependencies.clone();
    let mut optional_dependencies = manifest.optional_dependencies.clone();
    drop_unresolved(
        &mut dependencies,
        &mut optional_dependencies,
        &bundled_dependencies,
        context.ignored_optional,
    );
    let peers: BTreeSet<&String> = peer_dependencies
        .keys()
        .chain(peer_dependencies_meta.keys())
        .collect();
    let peer_may_differ = |name: &str| {
        added.contains(name) && (context.frozen.is_some() || context.declared_peers_only)
    };
    if let Some(reason) = peer_drift(
        pkg,
        peer_dependencies,
        peer_dependencies_meta,
        overridden,
        peer_may_differ,
    ) {
        return Some(reason);
    }

    // A relative path inside a directory package's manifest starts at that directory.
    let directory = match &pkg.local_source {
        Some(LocalSource::Directory(rel) | LocalSource::Portal(rel)) => {
            Some(context.project_root.join(rel))
        }
        _ => None,
    };
    let declared = dependencies.iter().chain(optional_dependencies.iter());
    for (name, spec) in declared {
        if peers.contains(name) || overridden.contains(name) {
            continue;
        }
        let locked = pkg
            .dependencies
            .get(name)
            .or_else(|| pkg.optional_dependencies.get(name));
        let optional = optional_dependencies.contains_key(name);
        // A name the workspace also holds may bind to the member, except through `file:`,
        // which always means the path.
        let may_be_member = context.workspace_packages.contains(name) && !spec.starts_with("file:");
        match locked {
            Some(_) if optional != pkg.optional_dependencies.contains_key(name) => {
                return Some(format!(
                    "{name} moved between dependencies and optionalDependencies"
                ));
            }
            Some(locked) => {
                let child = graph
                    .edge_target(name, locked)
                    .and_then(|key| graph.packages[&key].local_source.as_ref());
                // `bun.lock` has the range as well, and Bun compares that.
                let recorded = pkg.declared_dependencies.get(name);
                let is_reworded = directory.is_some()
                    && is_semver_range(spec)
                    && recorded.is_some_and(|recorded| recorded != spec);
                if is_reworded
                    || (!may_be_member && !locks_spec(spec, locked, child))
                    || directory.as_deref().is_some_and(|directory| {
                        path_moved(spec, child, directory, context.project_root)
                    })
                {
                    let locked = recorded.filter(|_| is_reworded).unwrap_or(locked);
                    return Some(format!(
                        "{name}: manifest says {spec}, lockfile says {locked}"
                    ));
                }
            }
            None if spec.starts_with("workspace:")
                || may_be_member
                || *name == pkg.name
                || (context.frozen.is_some() && (optional || added.contains(name))) => {}
            None => return Some(format!("manifest adds {name}@{spec}")),
        }
    }

    // npm's lockfile ties a bundled name to the copy the tarball ships.
    pkg.dependencies
        .keys()
        .chain(pkg.optional_dependencies.keys())
        .find(|name| {
            !dependencies.contains_key(*name)
                && !optional_dependencies.contains_key(*name)
                && !peers.contains(name)
                && !overridden.contains(*name)
                && !context.ignored_optional.matches_name(name)
                && !pkg.peer_dependencies.contains_key(*name)
                && !pkg.peer_dependencies_meta.contains_key(*name)
                && !bundled_dependencies.contains(*name)
        })
        .map(|name| format!("manifest removes {name}"))
}

/// Peers resolve against the dependent, so only their declarations are compared: the range
/// (`*` for a peer named in the metadata alone) and whether it is optional. For a peer that
/// `may_differ`, only a range the lockfile does record counts.
fn peer_drift(
    pkg: &LockedPackage,
    declared: &BTreeMap<String, String>,
    meta: &BTreeMap<String, aube_registry::PeerDepMeta>,
    overridden: &BTreeSet<String>,
    may_differ: impl Fn(&str) -> bool,
) -> Option<String> {
    let names: BTreeSet<&String> = declared
        .keys()
        .chain(meta.keys())
        .chain(pkg.peer_dependencies.keys())
        .chain(pkg.peer_dependencies_meta.keys())
        .filter(|name| !overridden.contains(*name))
        .collect();
    // A peer only `peerDependenciesMeta` names counts on both sides: npm's
    // lockfile records it there alone, a resolve under `peerDependencies` too.
    names.into_iter().find_map(|name| {
        let range = declared
            .get(name)
            .map(String::as_str)
            .or_else(|| meta.contains_key(name).then_some("*"));
        let locked = pkg
            .peer_dependencies
            .get(name)
            .map(String::as_str)
            .or_else(|| pkg.peer_dependencies_meta.contains_key(name).then_some("*"));
        match (range, locked) {
            (Some(_), None) if may_differ(name) => None,
            (Some(_), None) => Some(format!("peer dependency {name} was added")),
            (None, _) => Some(format!("peer dependency {name} was removed")),
            (Some(range), Some(locked))
                if range != locked
                    && !range.starts_with("catalog:")
                    && !range.starts_with("workspace:") =>
            {
                Some(format!("peer dependency {name} changed to {range}"))
            }
            _ if !may_differ(name)
                && meta.get(name).is_some_and(|meta| meta.optional)
                    != pkg
                        .peer_dependencies_meta
                        .get(name)
                        .is_some_and(|meta| meta.optional) =>
            {
                Some(format!("peer dependency {name} changed optionality"))
            }
            _ => None,
        }
    })
}

/// Whether a `file:` dependency now points somewhere other than the locked entry. `link:`
/// paths are not compared: pnpm writes a child `link:` relative to the package and nub to the
/// lockfile, so the two cannot be told apart.
fn path_moved(
    spec: &str,
    child: Option<&LocalSource>,
    directory: &Path,
    project_root: &Path,
) -> bool {
    if !spec.starts_with("file:") {
        return false;
    }
    let declared = LocalSource::declared(spec, directory, project_root);
    match (
        declared.as_ref().and_then(LocalSource::path),
        child.and_then(LocalSource::path),
    ) {
        (Some(declared), Some(locked)) => normalize_lexical(declared) != normalize_lexical(locked),
        _ => false,
    }
}

/// Whether the locked edge still answers `spec`: its version, or the kind of local source
/// (`child`) it points at.
fn locks_spec(spec: &str, locked: &str, child: Option<&LocalSource>) -> bool {
    // `1.2.3(react@18.0.0)` carries its peer context, and an alias `name@1.2.3` its real name.
    let locked = locked.split('(').next().unwrap_or(locked);
    let locked = match locked.rfind('@') {
        Some(at) if at > 0 => &locked[at + 1..],
        _ => locked,
    };
    let locked_is_version = node_semver::Version::parse(locked).is_ok();
    if spec.starts_with("file:") {
        return !locked_is_version && !matches!(child, Some(LocalSource::Link(_)));
    }
    if spec.starts_with("link:") || spec.starts_with("portal:") {
        return !locked_is_version
            && !matches!(
                child,
                Some(LocalSource::Directory(_) | LocalSource::Tarball(_))
            );
    }
    let range = strip_alias_prefix(spec);
    // `*` also takes a prerelease here, as a package with no stable release resolves to one.
    let any = matches!(range.trim(), "" | "*" | "latest");
    if !any && !is_semver_range(range) {
        return true;
    }
    // A registry range over a local copy is a declaration that replaced a path.
    !matches!(
        child,
        Some(
            LocalSource::Directory(_)
                | LocalSource::Tarball(_)
                | LocalSource::Link(_)
                | LocalSource::Portal(_)
        )
    ) && (any || !locked_is_version || version_satisfies(locked, range))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    /// Whether a lockfile recording `locked` for `vendor/dep` is stale against `manifest`.
    fn drift(
        manifest: &str,
        locked: &[(&str, &str)],
        overrides: &[(&str, &str)],
    ) -> Option<String> {
        drift_from(manifest, locked, overrides, &[], |_| {})
    }

    fn drift_from(
        manifest: &str,
        locked: &[(&str, &str)],
        overrides: &[(&str, &str)],
        workspace: &[&str],
        edit: impl FnOnce(&mut LockfileGraph),
    ) -> Option<String> {
        let policy = DependencyPolicy::default();
        drift_under(&policy, manifest, locked, |graph, context| {
            edit(graph);
            for (name, value) in overrides {
                context
                    .overrides
                    .insert(name.to_string(), value.to_string());
            }
            context.workspace = workspace.iter().map(ToString::to_string).collect();
        })
    }

    #[derive(Default)]
    struct Surroundings {
        overrides: OverrideMap,
        workspace: BTreeSet<String>,
        frozen: bool,
        declared_peers_only: bool,
    }

    fn drift_under(
        policy: &DependencyPolicy,
        manifest: &str,
        locked: &[(&str, &str)],
        edit: impl FnOnce(&mut LockfileGraph, &mut Surroundings),
    ) -> Option<String> {
        static SEQ: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let root = std::env::temp_dir().join(format!(
            "aube-local-drift-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        std::fs::create_dir_all(root.join("vendor/dep")).unwrap();
        std::fs::write(root.join("vendor/dep/package.json"), manifest).unwrap();

        let mut graph = LockfileGraph::default();
        graph.packages.insert(
            "dep@file+x".into(),
            LockedPackage {
                name: "dep".into(),
                local_source: Some(LocalSource::Directory(PathBuf::from("vendor/dep"))),
                dependencies: locked
                    .iter()
                    .map(|(name, value)| (name.to_string(), value.to_string()))
                    .collect(),
                ..Default::default()
            },
        );
        let mut around = Surroundings::default();
        edit(&mut graph, &mut around);
        let manifests = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap()
            .block_on(LocalManifests::read(
                graph.packages.values(),
                &root,
                &BTreeMap::new(),
                policy,
                None,
            ))
            .unwrap();
        let context = LocalDependencyContext {
            project_root: &root,
            manifests: &manifests,
            overrides: &around.overrides,
            ignored_optional: &BTreeSet::new(),
            workspace_packages: &around.workspace,
            frozen: around.frozen.then_some(&graph),
            declared_peers_only: around.declared_peers_only,
        };
        let result = local_dependency_drift(&graph, &context);
        std::fs::remove_dir_all(&root).unwrap();
        result
    }

    #[test]
    fn a_manifest_that_moved_on_is_drift() {
        let bumped = drift(r#"{"dependencies":{"a":"2.0.0"}}"#, &[("a", "1.0.0")], &[]);
        assert!(bumped.unwrap().contains("a: manifest says 2.0.0"));
        let added = drift(r#"{"dependencies":{"a":"^1.0.0"}}"#, &[], &[]);
        assert!(added.unwrap().contains("manifest adds a@^1.0.0"));
        let removed = drift("{}", &[("a", "1.0.0")], &[]);
        assert!(removed.unwrap().contains("manifest removes a"));
        let peer = drift(r#"{"peerDependencies":{"p":"*"}}"#, &[], &[]);
        assert!(peer.unwrap().contains("peer dependency p was added"));
    }

    #[test]
    fn a_dependency_that_changed_kind_is_drift() {
        // The lockfile records `a` as a required registry dependency and `p` as a `^1` peer.
        let section = drift(
            r#"{"optionalDependencies":{"a":"1.0.0"}}"#,
            &[("a", "1.0.0")],
            &[],
        );
        assert!(section.unwrap().contains("moved between"));
        let range = drift_from(
            r#"{"peerDependencies":{"p":">=1"}}"#,
            &[],
            &[],
            &[],
            |graph| {
                let dep = graph.packages.get_mut("dep@file+x").unwrap();
                dep.peer_dependencies.insert("p".into(), "^1".into());
            },
        );
        assert!(range.unwrap().contains("changed to >=1"));
        let source = drift_from(
            r#"{"dependencies":{"a":"^1.0.0"}}"#,
            &[("a", "file+y")],
            &[],
            &[],
            |graph| {
                graph.packages.insert(
                    "a@file+y".into(),
                    LockedPackage {
                        local_source: Some(LocalSource::Directory(PathBuf::from("vendor/a"))),
                        ..Default::default()
                    },
                );
            },
        );
        assert!(source.unwrap().contains("a: manifest says ^1.0.0"));
    }

    #[test]
    fn a_workspace_member_of_the_same_name_does_not_hide_a_file_path() {
        let added = drift_from(
            r#"{"dependencies":{"a":"file:../other"}}"#,
            &[],
            &[],
            &["a"],
            |_| {},
        );
        assert!(added.unwrap().contains("manifest adds a@file:../other"));
        let moved = drift_from(
            r#"{"dependencies":{"a":"file:../other"}}"#,
            &[("a", "file+y")],
            &[],
            &["a"],
            |graph| {
                graph.packages.insert(
                    "a@file+y".into(),
                    LockedPackage {
                        local_source: Some(LocalSource::Directory(PathBuf::from("vendor/a"))),
                        ..Default::default()
                    },
                );
            },
        );
        assert!(moved.unwrap().contains("a: manifest says file:../other"));
    }

    #[test]
    fn a_folder_that_the_lockfile_has_somewhere_else_is_drift() {
        let locked_at = |folder: &str| {
            drift_from("{}", &[], &[], &[], |graph| {
                let dep = graph.packages.get_mut("dep@file+x").unwrap();
                dep.local_source = Some(LocalSource::Directory(folder.into()));
                let dep = aube_lockfile::DirectDep {
                    name: "dep".into(),
                    dep_path: "dep@file+x".into(),
                    dep_type: aube_lockfile::DepType::Production,
                    specifier: Some("file:./vendor/dep".into()),
                };
                graph.importers.insert(".".into(), vec![dep]);
            })
        };
        assert_eq!(locked_at("vendor/dep"), None);
        let moved = locked_at("locks/vendor/dep").unwrap();
        assert!(
            moved.contains("dep: manifest says file:./vendor/dep"),
            "{moved}"
        );
    }

    /// The lockfile records a local package as the project's extensions rewrite it. An install
    /// that may write the lockfile adds what an earlier version left out.
    #[test]
    fn a_rewrite_of_a_local_package_is_compared() {
        let range = || "^1.0.0".to_string();
        let extension = crate::PackageExtension {
            selector: "dep".into(),
            peer_dependencies: [("host".to_string(), range())].into(),
            optional_dependencies: [("extra".to_string(), range())].into(),
            ..Default::default()
        };
        let extended = DependencyPolicy {
            package_extensions: vec![extension],
            add_missing_peer_types: true,
            ..Default::default()
        };
        let plain = DependencyPolicy::default();
        let manifest = r#"{"name":"dep","peerDependencies":{"@acme/p":"*"}}"#;
        let record = |dep: &mut LockedPackage| {
            dep.optional_dependencies
                .insert("extra".into(), "1.0.0".into());
            let types = ["@types/acme__p", "@types/host"];
            for (name, range) in [("host", "^1.0.0"), (types[0], "*"), (types[1], "*")] {
                dep.peer_dependencies.insert(name.into(), range.into());
            }
            for name in types {
                let optional = aube_lockfile::PeerDepMeta { optional: true };
                dep.peer_dependencies_meta.insert(name.into(), optional);
            }
        };
        let against = |policy: &DependencyPolicy, recorded: bool, frozen: bool, npm: bool| {
            drift_under(policy, manifest, &[], |graph, around| {
                let dep = graph.packages.get_mut("dep@file+x").unwrap();
                dep.peer_dependencies.insert("@acme/p".into(), "*".into());
                if recorded {
                    record(dep);
                }
                around.frozen = frozen;
                around.declared_peers_only = npm;
            })
        };
        assert_eq!(against(&extended, true, false, false), None);
        assert_eq!(against(&extended, true, true, false), None);
        let missing = against(&extended, false, false, false).unwrap();
        assert!(missing.contains("was added"), "{missing}");
        assert_eq!(against(&extended, false, true, false), None);
        // npm's lockfile has no place for an added peer, only for a dependency.
        let npm = against(&extended, false, false, true).unwrap();
        assert!(npm.contains("adds extra"), "{npm}");
        for frozen in [false, true] {
            let left_over = against(&plain, true, frozen, false).unwrap();
            assert!(left_over.contains("was removed"), "{left_over}");
        }
        // `dep` has no version, so a selector with a range passes it by.
        let mut ranged = extended;
        ranged.package_extensions[0].selector = "dep@*".into();
        let not_selected = against(&ranged, true, false, false).unwrap();
        assert!(not_selected.contains("was removed"), "{not_selected}");
    }

    /// A false positive re-resolves on every install and fails every frozen one, so each
    /// spelling a current lockfile can hold has to read as up to date.
    #[test]
    fn what_a_current_lockfile_records_is_not_drift() {
        let cases = [
            ("^1.0.0", "1.4.2"),
            ("^1.0.0", "1.4.2(react@18.2.0)"),
            ("npm:other@^1.0.0", "other@1.4.2"),
            ("*", "1.0.0-beta.1"),
            ("latest", "3.0.0"),
            ("next", "4.0.0-rc.0"),
            ("workspace:*", "link:../a"),
            ("file:../a", "file+0123456789abcdef"),
            ("github:acme/a", "git+0123456789abcdef"),
        ];
        for (spec, locked) in cases {
            let manifest = format!(r#"{{"dependencies":{{"a":"{spec}"}}}}"#);
            assert_eq!(
                drift(&manifest, &[("a", locked)], &[]),
                None,
                "{spec} {locked}"
            );
        }
        let overridden = drift(
            r#"{"dependencies":{"a":"^1.0.0"}}"#,
            &[("a", "2.0.0")],
            &[("a", "2.0.0")],
        );
        assert_eq!(overridden, None);
        let bundled = drift(
            r#"{"dependencies":{"a":"1.0.0"},"bundledDependencies":["a"]}"#,
            &[],
            &[],
        );
        assert_eq!(bundled, None);
        // npm records an optional peer that only `peerDependenciesMeta`
        // names in that map alone.
        let meta_only = drift_from(
            r#"{"peerDependenciesMeta":{"p":{"optional":true}}}"#,
            &[],
            &[],
            &[],
            |graph| {
                for pkg in graph.packages.values_mut() {
                    pkg.peer_dependencies_meta.insert(
                        "p".to_string(),
                        aube_lockfile::PeerDepMeta { optional: true },
                    );
                }
            },
        );
        assert_eq!(meta_only, None);
    }
}
