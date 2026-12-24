//! Whether each local (`file:`, `portal:`) package's own manifest still matches what the lockfile
//! records for it.
//!
//! The importer drift check in `aube-lockfile` compares the specifiers the importers declare, and
//! `file:./pkg` reads the same after that package's dependencies change. This is the counterpart
//! of pnpm's `localDirectoryDepIsUpToDate`. It reports drift only on evidence it can verify from
//! disk: a spec it cannot judge offline (a tag, a git or tarball URL, `workspace:`, `catalog:`,
//! an overridden name) counts as up to date.

use crate::PackageExtension;
use crate::local_source::{LocalManifest, read_local_manifest};
use crate::package_ext::{apply_package_extensions_to_deps, package_selector_matches};
use crate::semver_util::{is_semver_range, strip_alias_prefix, version_satisfies};
use aube_lockfile::{LocalSource, LockedPackage, LockfileGraph};
use aube_util::name_match::NamePatternSet;
use aube_util::overrides::OverrideMap;
use aube_util::path::normalize_lexical;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

/// The dependencies a non-registry package's manifest contributes, after the rewrites every
/// resolve applies. The resolver enqueues these and [`local_dependency_drift`] expects them.
pub(crate) fn apply_local_manifest_rules(
    name: &str,
    version: &str,
    dependencies: &mut BTreeMap<String, String>,
    optional_dependencies: &mut BTreeMap<String, String>,
    bundled: &[String],
    package_extensions: &[PackageExtension],
    ignored_optional: &BTreeSet<String>,
) {
    apply_package_extensions_to_deps(name, version, dependencies, package_extensions);
    aube_registry::drop_optional_overlap(dependencies, optional_dependencies);
    dependencies.retain(|dep, _| !bundled.contains(dep));
    optional_dependencies
        .retain(|dep, _| !bundled.contains(dep) && !ignored_optional.matches_name(dep));
}

/// What [`local_dependency_drift`] needs besides the lockfile graph.
pub struct LocalDependencyContext<'a> {
    /// The directory lockfile paths are relative to.
    pub project_root: &'a Path,
    pub package_extensions: &'a [PackageExtension],
    /// Override selectors in effect. A dependency one of them targets is not compared, since the
    /// lockfile records the replacement; a changed override is drift of its own.
    pub overrides: &'a OverrideMap,
    pub ignored_optional: &'a BTreeSet<String>,
    /// The workspace's projects by the directory a copy of one is made from. A copy depends
    /// on what the project's own `package.json` says, wherever it is published from.
    pub projects: &'a BTreeMap<String, &'a aube_manifest::PackageJson>,
    /// Workspace member names, which a plain range may link instead of resolving.
    pub workspace_packages: &'a BTreeSet<String>,
    /// What a `--frozen-lockfile` install links, when the comparison is for one. It accepts an
    /// optional dependency the lockfile lacks, since one that failed to resolve is never recorded.
    pub frozen: Option<&'a LockfileGraph>,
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
    graph.packages.iter().find_map(|(dep_path, pkg)| {
        let local = pkg.local_source.as_ref()?;
        // A `link:` package's dependencies are not recorded, so there is nothing to compare.
        if !matches!(
            local,
            LocalSource::Directory(_) | LocalSource::Tarball(_) | LocalSource::Portal(_)
        ) {
            return None;
        }
        // A frozen install refuses an archive that differs from its recorded checksum
        // ([`LocalArchives::drift`]), and one that matches can only declare what was locked. One
        // with no checksum is compared where the install links it.
        if matches!(local, LocalSource::Tarball(_))
            && let Some(linked) = context.frozen
            && (pkg.integrity.is_some() || !linked.packages.contains_key(dep_path))
        {
            return None;
        }
        let project = match local {
            LocalSource::Directory(_) => context.projects.get(&local.path_posix()),
            _ => None,
        };
        let manifest = match project {
            Some(project) => LocalManifest::from_package_json((*project).clone()),
            // A missing or unreadable target fails the fetch with its own error.
            None => read_local_manifest(local, context.project_root).ok()?,
        };
        package_drift(graph, pkg, manifest, &overridden, context)
            .map(|reason| format!("{} ({}): {reason}", pkg.name, local.specifier()))
    })
}

fn package_drift(
    graph: &LockfileGraph,
    pkg: &LockedPackage,
    manifest: LocalManifest,
    overridden: &BTreeSet<String>,
    context: &LocalDependencyContext<'_>,
) -> Option<String> {
    let bundled_dependencies = manifest.bundled_names();
    let LocalManifest {
        version,
        mut dependencies,
        mut optional_dependencies,
        peer_dependencies,
        peer_dependencies_meta,
        ..
    } = manifest;
    apply_local_manifest_rules(
        pkg.registry_name(),
        &version,
        &mut dependencies,
        &mut optional_dependencies,
        &bundled_dependencies,
        context.package_extensions,
        context.ignored_optional,
    );
    let peers: BTreeSet<&String> = peer_dependencies
        .keys()
        .chain(peer_dependencies_meta.keys())
        .collect();
    // pnpm gives a local package an extension's peers and optional dependencies as well, and
    // records them. A resolve here gives them to registry packages only, so they may be missing.
    let extensions: Vec<&PackageExtension> = context
        .package_extensions
        .iter()
        .filter(|extension| {
            package_selector_matches(&extension.selector, pkg.registry_name(), &version)
        })
        .collect();
    let added_peer = |name: &str| {
        extensions.iter().any(|extension| {
            extension.peer_dependencies.contains_key(name)
                || extension.peer_dependencies_meta.contains_key(name)
        }) || is_peer_types(name, &peer_dependencies)
    };
    if let Some(reason) = peer_drift(
        pkg,
        &peer_dependencies,
        &peer_dependencies_meta,
        overridden,
        added_peer,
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
                if (!may_be_member && !locks_spec(spec, locked, child))
                    || directory.as_deref().is_some_and(|directory| {
                        path_moved(spec, child, directory, context.project_root)
                    })
                {
                    return Some(format!(
                        "{name}: manifest says {spec}, lockfile says {locked}"
                    ));
                }
            }
            None if spec.starts_with("workspace:")
                || may_be_member
                || *name == pkg.name
                || (context.frozen.is_some() && optional) => {}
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
                && !extensions
                    .iter()
                    .any(|extension| extension.optional_dependencies.contains_key(*name))
                && !bundled_dependencies.contains(*name)
        })
        .map(|name| format!("manifest removes {name}"))
}

/// Whether `name` is the types package of one of `peers`: `@types/react` of `react`,
/// `@types/babel__core` of `@babel/core`. pnpm 12's `addMissingPeerTypes` records it as an
/// optional peer of every package that doesn't declare it.
fn is_peer_types(name: &str, peers: &BTreeMap<String, String>) -> bool {
    name.strip_prefix("@types/").is_some_and(|types| {
        peers.keys().any(|peer| match peer.strip_prefix('@') {
            Some(scoped) => scoped.replacen('/', "__", 1) == types,
            None => peer == types,
        })
    })
}

/// Peers resolve against the dependent, so only their declarations are compared: the range
/// (`*` for a peer named in the metadata alone) and whether it is optional. The lockfile may hold
/// an `added` one that the manifest doesn't declare.
fn peer_drift(
    pkg: &LockedPackage,
    declared: &BTreeMap<String, String>,
    meta: &BTreeMap<String, aube_registry::PeerDepMeta>,
    overridden: &BTreeSet<String>,
    added: impl Fn(&str) -> bool,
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
            (Some(_), None) => Some(format!("peer dependency {name} was added")),
            (None, _) if added(name) => None,
            (None, _) => Some(format!("peer dependency {name} was removed")),
            (Some(range), Some(locked))
                if range != locked
                    && !range.starts_with("catalog:")
                    && !range.starts_with("workspace:") =>
            {
                Some(format!("peer dependency {name} changed to {range}"))
            }
            _ if meta.get(name).is_some_and(|meta| meta.optional)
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
    let declared = LocalSource::parse(spec, directory)
        .map(|declared| declared.rebase(directory, project_root));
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
        drift_with(&[], manifest, locked, overrides, workspace, edit)
    }

    fn drift_with(
        package_extensions: &[PackageExtension],
        manifest: &str,
        locked: &[(&str, &str)],
        overrides: &[(&str, &str)],
        workspace: &[&str],
        edit: impl FnOnce(&mut LockfileGraph),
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
        edit(&mut graph);
        let overrides = overrides
            .iter()
            .map(|(name, value)| (name.to_string(), value.to_string()))
            .collect();
        let context = LocalDependencyContext {
            project_root: &root,
            package_extensions,
            overrides: &overrides,
            ignored_optional: &BTreeSet::new(),
            projects: &BTreeMap::new(),
            workspace_packages: &workspace.iter().map(ToString::to_string).collect(),
            frozen: None,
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
    fn what_pnpm_adds_to_a_local_package_is_not_drift() {
        let extension = PackageExtension {
            selector: "dep".into(),
            peer_dependencies: [("host".to_string(), "^1.0.0".to_string())].into(),
            optional_dependencies: [("extra".to_string(), "^1.0.0".to_string())].into(),
            ..Default::default()
        };
        let against = |extensions: &[PackageExtension], types: &str| {
            drift_with(
                extensions,
                r#"{"peerDependencies":{"@acme/p":"*"}}"#,
                &[("host", "1.2.0")],
                &[],
                &[],
                |graph| {
                    let dep = graph.packages.get_mut("dep@file+x").unwrap();
                    dep.optional_dependencies
                        .insert("extra".into(), "1.0.0".into());
                    for (name, range) in [("@acme/p", "*"), (types, "*"), ("host", "^1.0.0")] {
                        dep.peer_dependencies.insert(name.into(), range.into());
                    }
                    let optional = aube_lockfile::PeerDepMeta { optional: true };
                    dep.peer_dependencies_meta.insert(types.into(), optional);
                },
            )
        };
        let extended = std::slice::from_ref(&extension);
        assert_eq!(against(extended, "@types/acme__p"), None);
        let undeclared = against(extended, "@types/acme__q").unwrap();
        assert!(
            undeclared.contains("@types/acme__q was removed"),
            "{undeclared}"
        );
        let unextended = against(&[], "@types/acme__p").unwrap();
        assert!(unextended.contains("host was removed"), "{unextended}");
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
