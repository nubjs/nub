use crate::peer_context::{highest_version, peer_candidates};
use crate::semver_util::{normalize_range, satisfies_peer, version_satisfies};
use crate::{FxHashMap, PackageExtension};
use aube_lockfile::{LockedPackage, LockfileGraph};
use aube_util::PeerHoisting;
use std::collections::BTreeMap;

pub(crate) fn apply_package_extensions(
    pkg: &mut aube_registry::VersionMetadata,
    extensions: &[PackageExtension],
) {
    for extension in extensions {
        if !package_selector_matches(&extension.selector, &pkg.name, &pkg.version) {
            continue;
        }
        extend_missing(&mut pkg.dependencies, &extension.dependencies);
        extend_missing(
            &mut pkg.optional_dependencies,
            &extension.optional_dependencies,
        );
        extend_missing(&mut pkg.peer_dependencies, &extension.peer_dependencies);
        extend_missing(
            &mut pkg.peer_dependencies_meta,
            &extension.peer_dependencies_meta,
        );
    }
}

/// Apply `packageExtensions` to a non-registry (git / remote-tarball /
/// directory) package's flat `name -> range` dependency map.
///
/// The registry resolve path applies extensions to the picked
/// [`aube_registry::VersionMetadata`] via [`apply_package_extensions`],
/// but git/tarball/directory packages resolve through a separate path
/// whose only dependency surface is a flat map (the package's own
/// `dependencies`). Without this, a `packageExtensions` entry targeting
/// a git dependency — e.g. injecting a connector a package `require()`s
/// dynamically at runtime so it lands as a sibling in the global virtual
/// store — is silently dropped, never resolved, and never linked.
///
/// Only `dependencies` are merged: the non-registry resolve path models
/// a package's transitive surface as `dependencies` alone (it does not
/// enqueue a git package's own `optionalDependencies`/`peerDependencies`),
/// so injecting the other maps here would resolve them under stricter
/// semantics than the package's own deps. `extend_missing` keeps the
/// package's declared deps authoritative.
pub(crate) fn apply_package_extensions_to_deps(
    name: &str,
    version: &str,
    deps: &mut BTreeMap<String, String>,
    extensions: &[PackageExtension],
) {
    for extension in extensions {
        if !package_selector_matches(&extension.selector, name, version) {
            continue;
        }
        extend_missing(deps, &extension.dependencies);
    }
}

/// Give a package read from a lockfile the peers a resolve gives it: those
/// [`apply_package_extensions`] adds, and a `*` for each peer named only in
/// `peerDependenciesMeta`. Both an install from a lockfile and a resolve that
/// reuses its entries go through here. npm, bun and yarn record what the
/// manifest declares, so the peers read are kept as the manifest's when this
/// changes them; a lockfile that already records the repairs (pnpm's) gains
/// nothing. Only peers: they bind to what the graph holds
/// ([`bind_repaired_peers`]), where an added dependency would need resolving.
pub(crate) fn repair_locked_peers<'e>(
    pkg: &mut LockedPackage,
    extensions: impl IntoIterator<Item = &'e PackageExtension>,
) {
    let recorded = aube_lockfile::ManifestPeers {
        peer_dependencies: pkg.peer_dependencies.clone(),
        peer_dependencies_meta: pkg.peer_dependencies_meta.clone(),
    };
    // A non-registry package takes no extension but `dependencies`, as on the
    // resolve path.
    if pkg.local_source.is_none() {
        for extension in extensions {
            if !package_selector_matches(&extension.selector, pkg.registry_name(), &pkg.version) {
                continue;
            }
            extend_missing(&mut pkg.peer_dependencies, &extension.peer_dependencies);
            for (name, meta) in &extension.peer_dependencies_meta {
                pkg.peer_dependencies_meta.entry(name.clone()).or_insert(
                    aube_lockfile::PeerDepMeta {
                        optional: meta.optional,
                    },
                );
            }
        }
    }
    for name in pkg.peer_dependencies_meta.keys() {
        if !pkg.peer_dependencies.contains_key(name) {
            pkg.peer_dependencies.insert(name.clone(), "*".to_string());
            pkg.meta_only_peers.insert(name.clone());
        }
    }
    if pkg.manifest_peers.is_none() {
        pkg.manifest_peers =
            recorded.unless_same(&pkg.peer_dependencies, &pkg.peer_dependencies_meta);
    }
}

/// Bind each package's [`LockedPackage::repaired_peers`] to the newest copy
/// in `graph` its range admits, as the npm reader binds a declared peer to
/// the copy npm placed for it. A lockfile records the copy a resolve
/// auto-installed for the repair but no edge to it, so without one the
/// install's filter drops the copy unless an importer depends on the
/// consumer directly. The peer pass still prefers an ancestor's copy.
pub(crate) fn bind_repaired_peers(graph: &mut LockfileGraph, hoisting: PeerHoisting) {
    let candidates = peer_candidates(graph.packages.values(), hoisting);
    let edges: Vec<(String, String, String)> = graph
        .packages
        .iter()
        .flat_map(|(key, pkg)| {
            let candidates = &candidates;
            pkg.repaired_peers()
                .filter(|(peer, _)| !pkg.dependencies.contains_key(*peer))
                .filter_map(move |(peer, range)| {
                    let found = candidates.get(peer.as_str())?.iter().copied();
                    let copy = highest_version(found, |copy| satisfies_peer(&copy.version, range))?;
                    let tail = copy.dep_path.strip_prefix(&format!("{peer}@"))?;
                    Some((key.clone(), peer.clone(), tail.to_string()))
                })
        })
        .collect();
    for (key, peer, tail) in edges {
        if let Some(pkg) = graph.packages.get_mut(&key) {
            pkg.dependencies.insert(peer, tail);
        }
    }
}

/// `extensions` by the package name each selects, each name's in the order
/// given, so that matching a whole graph tries only those that name a package.
pub(crate) fn extensions_by_name<'e>(
    extensions: impl IntoIterator<Item = &'e PackageExtension>,
) -> FxHashMap<&'e str, Vec<&'e PackageExtension>> {
    let mut by_name: FxHashMap<&str, Vec<&PackageExtension>> = FxHashMap::default();
    for extension in extensions {
        let selector = extension.selector.trim();
        let name = split_package_selector(selector).map_or(selector, |(name, _)| name);
        by_name.entry(name).or_default().push(extension);
    }
    by_name
}

/// The `database_peers` each package in `graph` takes, by key: `peer -> range`.
///
/// A peer the package's manifest or a curated catalog already declares stays a
/// real peer, and non-registry packages take no extensions but `dependencies`,
/// as on the resolve path. The first matching entry wins per peer, as in
/// [`extend_missing`].
pub(crate) fn database_peers_by_package(
    graph: &LockfileGraph,
    extensions: &[PackageExtension],
) -> BTreeMap<String, BTreeMap<String, String>> {
    let by_name = extensions_by_name(extensions.iter().filter(|e| !e.database_peers.is_empty()));
    let mut result = BTreeMap::new();
    if by_name.is_empty() {
        return result;
    }
    for (key, pkg) in &graph.packages {
        if pkg.local_source.is_some() {
            continue;
        }
        let Some(candidates) = by_name.get(pkg.registry_name()) else {
            continue;
        };
        let mut peers: BTreeMap<String, String> = BTreeMap::new();
        for extension in candidates {
            if !package_selector_matches(&extension.selector, pkg.registry_name(), &pkg.version) {
                continue;
            }
            for (peer, range) in &extension.database_peers {
                if *peer != pkg.name
                    && !pkg.dependencies.contains_key(peer)
                    && !pkg.peer_dependencies.contains_key(peer)
                    && !pkg.bundled_dependencies.contains(peer)
                {
                    peers.entry(peer.clone()).or_insert_with(|| range.clone());
                }
            }
        }
        if !peers.is_empty() {
            result.insert(key.clone(), peers);
        }
    }
    result
}

/// Whether a database entry names `dep_name` for this package, so a lockfile's
/// optional edge to it may be that repair rather than a declared dependency.
pub(crate) fn is_database_peer(
    extensions: &[PackageExtension],
    name: &str,
    version: &str,
    dep_name: &str,
) -> bool {
    extensions.iter().any(|extension| {
        extension.database_peers.contains_key(dep_name)
            && package_selector_matches(&extension.selector, name, version)
    })
}

/// The selector of the first of `extensions` that adds something to a locked package
/// whose entry doesn't have it. This is how a changed extension shows in a lockfile
/// that records no checksum of them.
pub fn unapplied_extension<'a>(
    graph: &LockfileGraph,
    extensions: &'a [PackageExtension],
) -> Option<&'a str> {
    let unapplied = |extension: &&PackageExtension| {
        graph.packages.values().any(|pkg| {
            let declares = |name: &String| {
                pkg.declared_dependencies.contains_key(name) || pkg.dependencies.contains_key(name)
            };
            package_selector_matches(&extension.selector, pkg.registry_name(), &pkg.version)
                && !(extension.dependencies.keys().all(declares)
                    && extension.optional_dependencies.keys().all(declares)
                    && (pkg.local_source.is_some()
                        || extension
                            .peer_dependencies
                            .keys()
                            .all(|peer| pkg.peer_dependencies.contains_key(peer))))
        })
    };
    extensions
        .iter()
        .find(unapplied)
        .map(|extension| extension.selector.as_str())
}

fn extend_missing<K, V>(target: &mut BTreeMap<K, V>, additions: &BTreeMap<K, V>)
where
    K: Ord + Clone,
    V: Clone,
{
    for (key, value) in additions {
        target.entry(key.clone()).or_insert_with(|| value.clone());
    }
}

pub(crate) fn package_selector_matches(selector: &str, name: &str, version: &str) -> bool {
    let selector = selector.trim();
    // Each package is matched against every extension, nearly all of which
    // name another, so those cost no more than the comparison.
    if !selector.starts_with(name) {
        return false;
    }
    if selector == name {
        return true;
    }
    let Some((selector_name, range)) = split_package_selector(selector) else {
        return false;
    };
    if selector_name != name {
        return false;
    }
    // A `*` (or empty) range means "any version" and must hold even when
    // `version` isn't parseable semver — git/tarball packages can carry
    // odd version strings. `version_satisfies` returns false for an
    // unparseable version, so short-circuit `*` to keep `name@*`
    // extensions matching non-registry packages. Registry packages
    // always have valid semver, so this never changes their outcome.
    let range = normalize_range(range);
    if range == "*" {
        return true;
    }
    version_satisfies(version, range)
}

fn split_package_selector(selector: &str) -> Option<(&str, &str)> {
    let at = selector.rfind('@')?;
    if at == 0 {
        return None;
    }
    if selector.starts_with('@') {
        let slash = selector.find('/')?;
        if at <= slash {
            return None;
        }
    }
    let (name, range) = selector.split_at(at);
    let range = &range[1..];
    (!name.is_empty() && !range.is_empty()).then_some((name, range))
}

/// Honor `allowedDeprecatedVersions`: does the pinned range (keyed by
/// package name) mute the deprecation warning for this specific version?
/// Used by the resolver's fresh-resolve path and by `aube deprecations`.
pub fn is_deprecation_allowed(
    name: &str,
    version: &str,
    allowed: &BTreeMap<String, String>,
) -> bool {
    allowed
        .get(name)
        .is_some_and(|range| version_satisfies(version, range))
}
