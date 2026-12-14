//! Whether each local (`file:`, `portal:`) package's own manifest still matches what the lockfile
//! records for it.
//!
//! The importer drift check in `aube-lockfile` compares the specifiers the importers declare, and
//! `file:./pkg` reads the same after that package's dependencies change. This is the counterpart
//! of pnpm's `localDirectoryDepIsUpToDate`. It reports drift only on evidence it can verify from
//! disk: a spec it cannot judge offline (a tag, a git or tarball URL, `workspace:`, `catalog:`,
//! an overridden name) counts as up to date.

use crate::PackageExtension;
use crate::local_source::{LocalManifest, read_local_manifest, rebase_local};
use crate::package_ext::apply_package_extensions_to_deps;
use crate::semver_util::{is_semver_range, strip_alias_prefix, version_satisfies};
use aube_lockfile::{LocalSource, LockedPackage, LockfileGraph};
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
        .retain(|dep, _| !bundled.contains(dep) && !ignored_optional.contains(dep));
}

/// What [`local_dependency_drift`] needs besides the lockfile graph.
pub struct LocalDependencyContext<'a> {
    /// The directory lockfile paths are relative to.
    pub project_root: &'a Path,
    pub package_extensions: &'a [PackageExtension],
    /// Override selectors in effect. A dependency one of them targets is not compared, since the
    /// lockfile records the replacement; a changed override is drift of its own.
    pub overrides: &'a BTreeMap<String, String>,
    pub ignored_optional: &'a BTreeSet<String>,
    /// Workspace member names, which a plain range may link instead of resolving.
    pub workspace_packages: &'a BTreeSet<String>,
    /// A `--frozen-lockfile` comparison, where an optional dependency the lockfile lacks is
    /// accepted: one that failed to resolve is never recorded.
    pub frozen: bool,
}

/// Why a local package's locked dependencies no longer match its manifest, if they don't.
pub fn local_dependency_drift(
    graph: &LockfileGraph,
    context: &LocalDependencyContext<'_>,
) -> Option<String> {
    let overridden: BTreeSet<String> = crate::override_rule::compile(context.overrides)
        .into_iter()
        .map(|rule| rule.target.name)
        .collect();
    graph.packages.values().find_map(|pkg| {
        let local = pkg.local_source.as_ref()?;
        // A `link:` package's dependencies are not recorded, so there is nothing to compare.
        if !matches!(
            local,
            LocalSource::Directory(_) | LocalSource::Tarball(_) | LocalSource::Portal(_)
        ) {
            return None;
        }
        // A missing or unreadable target fails the fetch with its own error.
        let manifest = read_local_manifest(local, context.project_root).ok()?;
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
    let LocalManifest {
        version,
        mut dependencies,
        mut optional_dependencies,
        peer_dependencies,
        peer_dependencies_meta,
        bundled_dependencies,
        ..
    } = manifest;
    apply_local_manifest_rules(
        &pkg.name,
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
    // Peers are resolved against the dependent, so only the declarations are compared.
    if let Some(peer) = peers
        .iter()
        .find(|peer| !pkg.peer_dependencies.contains_key(**peer) && !overridden.contains(**peer))
    {
        return Some(format!("peer dependency {peer} was added"));
    }
    if let Some(peer) = pkg
        .peer_dependencies
        .keys()
        .find(|peer| !peers.contains(peer) && !overridden.contains(*peer))
    {
        return Some(format!("peer dependency {peer} was removed"));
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
        match locked {
            Some(locked)
                if locks_spec(spec, locked)
                    && !directory.as_deref().is_some_and(|directory| {
                        path_moved(graph, name, spec, locked, directory, context.project_root)
                    }) => {}
            Some(locked) => {
                return Some(format!(
                    "{name}: manifest says {spec}, lockfile says {locked}"
                ));
            }
            None if spec.starts_with("workspace:")
                || context.workspace_packages.contains(name)
                || *name == pkg.name
                || (context.frozen && optional_dependencies.contains_key(name)) => {}
            None => return Some(format!("manifest adds {name}@{spec}")),
        }
    }

    pkg.dependencies
        .keys()
        .chain(pkg.optional_dependencies.keys())
        .find(|name| {
            !dependencies.contains_key(*name)
                && !optional_dependencies.contains_key(*name)
                && !peers.contains(name)
                && !overridden.contains(*name)
                && !context.ignored_optional.contains(*name)
        })
        .map(|name| format!("manifest removes {name}"))
}

/// Whether a `file:` dependency now points somewhere other than the locked entry. `link:`
/// paths are not compared: the pnpm reader does not rebase a child `link:` the way it was
/// written.
fn path_moved(
    graph: &LockfileGraph,
    name: &str,
    spec: &str,
    locked: &str,
    directory: &Path,
    project_root: &Path,
) -> bool {
    let locked_path = graph
        .packages
        .get(&format!("{name}@{locked}"))
        .and_then(|pkg| pkg.local_source.as_ref())
        .and_then(LocalSource::path);
    if !spec.starts_with("file:") {
        return false;
    }
    let declared = LocalSource::parse(spec, directory)
        .map(|declared| rebase_local(&declared, directory, project_root));
    match (declared.as_ref().and_then(LocalSource::path), locked_path) {
        (Some(declared), Some(locked)) => normalize_lexical(declared) != normalize_lexical(locked),
        _ => false,
    }
}

/// Whether the locked value of a dependency edge still answers `spec`.
fn locks_spec(spec: &str, locked: &str) -> bool {
    // `1.2.3(react@18.0.0)` carries its peer context, and an alias `name@1.2.3` its real name.
    let locked = locked.split('(').next().unwrap_or(locked);
    let locked = match locked.rfind('@') {
        Some(at) if at > 0 => &locked[at + 1..],
        _ => locked,
    };
    let locked_is_version = node_semver::Version::parse(locked).is_ok();
    if ["file:", "link:", "portal:"]
        .iter()
        .any(|protocol| spec.starts_with(protocol))
    {
        return !locked_is_version;
    }
    let range = strip_alias_prefix(spec);
    // `*` also takes a prerelease here, as a package with no stable release resolves to one.
    !locked_is_version
        || matches!(range.trim(), "" | "*" | "latest")
        || !is_semver_range(range)
        || version_satisfies(locked, range)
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
        let overrides = overrides
            .iter()
            .map(|(name, value)| (name.to_string(), value.to_string()))
            .collect();
        let context = LocalDependencyContext {
            project_root: &root,
            package_extensions: &[],
            overrides: &overrides,
            ignored_optional: &BTreeSet::new(),
            workspace_packages: &BTreeSet::new(),
            frozen: false,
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
    }
}
