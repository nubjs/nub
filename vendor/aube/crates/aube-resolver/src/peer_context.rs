//! Peer-dependency post-processing over an already-resolved graph.
//!
//! The user-visible passes that live here:
//!
//! * [`hoist_auto_installed_peers`] — temporarily promotes peers declared
//!   by direct dependencies up to importer direct deps so the passes that
//!   walk importer scopes (peer-context resolution, reachability-based
//!   graph filtering) see them the way pnpm's `auto-install-peers=true`
//!   resolution does. The additions are scaffolding, not output: callers
//!   strip them again with [`remove_auto_installed_peers`] once those
//!   passes have run, because pnpm never serializes auto-installed peers
//!   into the lockfile's `importers:` section or links them into the
//!   project's top-level `node_modules/`. Idempotent on graphs that
//!   already ship with those hoists (npm v7+ output).
//! * [`hoist_missing_peers`] — the same for peers any of an importer's packages
//!   miss, from the versions the graph already holds.
//! * [`take_own_peers`] — takes out the peers that a package's own dependency stands
//!   for, until [`restore_own_peers`] puts them back.
//! * [`bind_database_peers`] — wires an embedder database's optional peers as
//!   plain optional edges, after the passes they must not reach.
//! * [`apply_peer_contexts`] — gives a package one copy per set of peers its
//!   subtree binds ([`bind`]) and names each with pnpm's `(peer@ver)` suffixes
//!   ([`name`]). Drives the sibling-symlink wiring in `aube-linker` so each subtree
//!   that pins different peer versions gets its own virtual-store entry.
//!
//! [`detect_unmet_peers`] reports what the passes above couldn't wire
//! up, so the CLI can surface warnings.
//!
//! Call order from `Resolver::resolve`: `hoist_auto_installed_peers`
//! (fresh resolves only) → `take_own_peers` → `database_peer_targets` →
//! `hoist_missing_peers` → `apply_peer_contexts` → `remove_auto_installed_peers` →
//! `restore_own_peers` → `bind_database_peers` → `detect_unmet_peers`.

mod bind;
mod name;
mod own;

use crate::package_ext::database_peers_by_package;
use crate::satisfies_peer;
use crate::{FxHashMap, FxHashSet, PackageExtension};
use aube_lockfile::{
    DepType, DirectDep, LocalSource, LockedPackage, LockfileGraph, LockfileKind, PeerDepMeta,
};
use aube_util::PeerHoisting;
use bind::{Binding, Reached};
use own::OwnDependency;
pub(crate) use own::{restore_own_peers, take_own_peers};
use std::collections::{BTreeMap, BTreeSet};

/// A peer dependency whose declared range doesn't match the version the
/// tree actually ends up providing. Emitted as a warning by `aube install`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnmetPeer {
    /// dep_path of the package that declared the peer.
    pub from_dep_path: String,
    /// Human-friendly package name (pre-context) for display.
    pub from_name: String,
    /// Name of the peer being declared (e.g. `"react"`).
    pub peer_name: String,
    /// The declared peer range from the package's packument
    /// (e.g. `"^16.8.0 || ^17.0.0 || ^18.0.0"`).
    pub declared: String,
    /// What the tree actually provides, if anything. `None` means the
    /// peer is completely missing — rare in practice because the BFS
    /// auto-install path usually drags *some* version in, but it can
    /// happen for corner cases.
    pub found: Option<String>,
}

/// Scan the resolved graph and return every declared required peer whose
/// resolved version doesn't satisfy its declared range. Optional peers
/// (`peerDependenciesMeta.optional = true`) are skipped — pnpm treats
/// those as "warn suppressed" with `auto-install-peers=true`. The result
/// is purely informational; aube never fails an install on unmet peers,
/// matching pnpm.
///
/// The "found" version for each package comes from its own
/// `dependencies` map — the peer-context pass writes the resolved peer
/// tail there, so we don't have to re-walk ancestors.
pub fn detect_unmet_peers(graph: &LockfileGraph) -> Vec<UnmetPeer> {
    let mut unmet = Vec::new();
    for pkg in graph.packages.values() {
        for (peer_name, declared_range) in &pkg.peer_dependencies {
            let optional = pkg
                .peer_dependencies_meta
                .get(peer_name)
                .map(|m| m.optional)
                .unwrap_or(false);
            if optional {
                continue;
            }

            let found_version = pkg.dependencies.get(peer_name).map(|tail| {
                match graph.edge_target(peer_name, tail) {
                    Some(key) => graph.packages[&key].version.clone(),
                    None => canonical_tail(tail).to_string(),
                }
            });

            let satisfied = match &found_version {
                Some(v) => satisfies_peer(v, declared_range),
                None => false,
            };
            if satisfied {
                continue;
            }

            unmet.push(UnmetPeer {
                from_dep_path: pkg.dep_path.clone(),
                from_name: pkg.name.clone(),
                peer_name: peer_name.clone(),
                declared: declared_range.clone(),
                found: found_version,
            });
        }
    }
    // Stable order for deterministic test output and readable warnings.
    unmet.sort_by(|a, b| {
        (a.from_dep_path.as_str(), a.peer_name.as_str())
            .cmp(&(b.from_dep_path.as_str(), b.peer_name.as_str()))
    });
    unmet
}

/// Per-importer names of the peers [`hoist_auto_installed_peers`]
/// synthesized into that importer's direct deps. Key: importer path.
/// Feed back into [`remove_auto_installed_peers`] after the passes
/// that needed the hoisted entries have run.
pub type AutoInstalledPeers = BTreeMap<String, BTreeSet<String>>;

/// Temporarily promote direct dependencies' unmet peers to importer
/// direct deps, returning the graph plus a record of what was added.
///
/// Walks each importer's direct dependencies and hoists any peer they
/// declare that isn't already a direct dep of the importer into a synthetic
/// importer entry — mirroring how pnpm's `auto-install-peers=true`
/// resolution treats a missing REQUIRED peer as if the root had requested
/// it. An optional peer (`peerDependenciesMeta.optional`) is
/// [`hoist_missing_peers`]'s to promote; the synthetic entry inherits the
/// requiring package's dependency kind so section-filtered installs retain
/// it only when they retain the package that needs it.
///
/// The hoisted entries exist so that [`apply_peer_contexts`] can resolve
/// peers from the importer scope and so reachability-based passes
/// (`platform::filter_graph`'s GC) keep peer-only packages alive. They are
/// *not* part of the final graph: pnpm never records auto-installed peers
/// as importer specifiers in `pnpm-lock.yaml` (a lockfile that carries
/// them fails `pnpm install --frozen-lockfile` with
/// `ERR_PNPM_OUTDATED_LOCKFILE`) and never links them into the project's
/// top-level `node_modules/`, so callers must strip the additions with
/// [`remove_auto_installed_peers`] once the peer-context pass has run.
/// Peers declared by transitive dependencies stay in the resolved graph
/// for peer-context sibling wiring and are never hoisted at all.
///
/// Public so lockfile-driven installs that need to re-derive peer
/// wiring (npm/bun formats, which don't record peer contexts)
/// can run this before [`apply_peer_contexts`] to match fresh-resolve
/// behavior. Idempotent in the npm case: npm v7+ already hoists
/// auto-installed peers into root's `dependencies`, so they arrive
/// pre-`satisfied` and no additions are emitted.
///
/// Algorithm:
///   1. For each importer, collect the set of names already in its
///      direct deps. Those are "satisfied" and need no hoist.
///   2. Visit only those direct dependency packages and examine their
///      `peer_dependencies` declarations. For each declared peer not
///      already satisfied by the importer, find a resolved version somewhere
///      in the graph and synthesize one `DirectDep` entry. If another direct
///      dependency needs the same peer, promote the synthetic entry to the
///      strongest section classification required by either package.
///   3. Stable: we walk in-order and take the first declared peer range
///      encountered per name as the specifier.
///
/// Leaves everything else about the graph untouched — no packages are
/// added or removed, only importer entries grow.
pub fn hoist_auto_installed_peers(
    mut graph: LockfileGraph,
    options: &PeerContextOptions,
) -> (LockfileGraph, AutoInstalledPeers) {
    let hoisting = options.hoisting;
    let mut hoisted_names: AutoInstalledPeers = BTreeMap::new();
    let root_deps: Vec<DirectDep> = graph
        .importers
        .get(".")
        .filter(|_| options.resolve_from_workspace_root)
        .cloned()
        .unwrap_or_default();
    let importer_paths: Vec<String> = graph.importers.keys().cloned().collect();
    let candidates = peer_candidates(graph.packages.values(), hoisting);
    for importer_path in importer_paths {
        let Some(direct_deps) = graph.importers.get(&importer_path) else {
            continue;
        };
        let satisfied: FxHashSet<String> = direct_deps.iter().map(|d| d.name.clone()).collect();

        // Additions are gathered into a separate vec so we don't mutate
        // the importer's direct-dep list while still borrowing from it.
        let mut additions: Vec<DirectDep> = Vec::new();
        let mut additions_by_name: FxHashMap<String, usize> =
            FxHashMap::with_capacity_and_hasher(direct_deps.len(), Default::default());

        for direct_dep in direct_deps {
            let Some(pkg) = graph.packages.get(&direct_dep.dep_path) else {
                continue;
            };

            // Collect unmet peer declarations from this package.
            for (peer_name, peer_range) in &pkg.peer_dependencies {
                let has_own = || {
                    let own = options.own_dependency(pkg, peer_name);
                    pkg.is_own_dependency(peer_name)
                        && matches!(own, OwnDependency::Stays | OwnDependency::ReplacedByParent)
                };
                if satisfied.contains(peer_name) || has_own() {
                    continue;
                }
                // Optional peers (`peerDependenciesMeta.optional = true`)
                // are opt-in integrations — pnpm's `auto-install-peers`
                // only installs *required* peers, and an optional one is
                // promoted only by `hoist_missing_peers`, from what the
                // graph already holds. Mirrors the enqueue-side skip in
                // `resolve/driver.rs`. Skipped before the dep_type
                // reconciliation below so an optional declaration can't
                // reclassify an entry hoisted for a required peer.
                let optional = pkg
                    .peer_dependencies_meta
                    .get(peer_name)
                    .map(|m| m.optional)
                    .unwrap_or(false);
                if optional {
                    continue;
                }
                if let Some(&idx) = additions_by_name.get(peer_name) {
                    let current = additions[idx].dep_type;
                    // A peer needed by roots from different sections cannot
                    // safely inherit either narrower classification: the
                    // other section's filter could then drop it while keeping
                    // a requirer. Normalize mixed classifications to
                    // Production, which survives both --production and
                    // --no-optional. Matching classifications stay unchanged.
                    additions[idx].dep_type = match (current, direct_dep.dep_type) {
                        (left, right) if left == right => left,
                        _ => DepType::Production,
                    };
                    continue;
                }
                let ranges: Vec<&String> = direct_deps
                    .iter()
                    .filter_map(|dep| graph.packages.get(&dep.dep_path))
                    .filter_map(|p| p.peer_dependencies.get(peer_name))
                    .collect();
                // The workspace root's own dependency comes first where the rules
                // say so (`workspaceRootDeps` in pnpm's `hoistPeers`). Next comes
                // the version the package already wired via its own dependencies map
                // (the BFS auto-install result, or the copy a lockfile placed), then
                // the one in the graph that most of the ranges declared here accept,
                // the highest of those, or outside pnpm 11 the highest of all. If
                // nothing matches, we quietly drop the peer — that's the only path
                // where aube stays stricter than pnpm today; a future PR will emit
                // an unmet warning.
                let from_root = root_deps
                    .iter()
                    .filter(|dep| dep.name == *peer_name && hoisting != PeerHoisting::Placed)
                    .find_map(|dep| graph.packages.get(&dep.dep_path))
                    .filter(|p| {
                        let in_range = ranges.iter().all(|r| satisfies_peer(&p.version, r));
                        hoisting.takes_root_first(false, in_range)
                    });
                let resolved_version = from_root
                    .map(|p| {
                        // What follows the name in the key: a version, or the source
                        // of a git or tarball package.
                        let tail = p.dep_path.strip_prefix(&format!("{peer_name}@"));
                        tail.unwrap_or(&p.version).to_string()
                    })
                    .or_else(|| pkg.dependencies.get(peer_name).cloned())
                    .or_else(|| {
                        // Filter to parseable semver versions *before* the
                        // max_by — returning `Equal` on parse failure makes
                        // the comparator non-transitive, so an unparseable
                        // entry sitting between two valid ones would cause
                        // `max_by` to pick an iteration-order-dependent
                        // result instead of the true maximum.
                        candidates
                            .get(peer_name.as_str())
                            .into_iter()
                            .flatten()
                            .filter_map(|p| {
                                let accepted = ranges
                                    .iter()
                                    .filter(|range| {
                                        hoisting == PeerHoisting::Pnpm11
                                            && satisfies_peer(&p.version, range)
                                    })
                                    .count();
                                node_semver::Version::parse(&p.version)
                                    .ok()
                                    .map(|v| (accepted, v, p))
                            })
                            .max_by(|a, b| (a.0, &a.1).cmp(&(b.0, &b.1)))
                            .map(|(_, _, p)| p.version_in_key().into_owned())
                    });
                let Some(version) = resolved_version else {
                    continue;
                };
                let canonical_version = canonical_tail(&version).to_string();
                let synth_dep_path = format!("{peer_name}@{canonical_version}");
                if !graph.packages.contains_key(&synth_dep_path) {
                    // The peer version the package wired didn't match an
                    // actual package entry — bail out for this peer
                    // rather than writing a dangling DirectDep.
                    continue;
                }
                additions_by_name.insert(peer_name.clone(), additions.len());
                additions.push(DirectDep {
                    name: peer_name.clone(),
                    dep_path: synth_dep_path,
                    dep_type: direct_dep.dep_type,
                    specifier: Some(peer_range.clone()),
                });
            }
        }

        if !additions.is_empty() {
            tracing::debug!(
                "hoisted {} auto-installed peer(s) into importer {}",
                additions.len(),
                importer_path
            );
            hoisted_names.insert(
                importer_path.clone(),
                additions.iter().map(|d| d.name.clone()).collect(),
            );
            if let Some(deps) = graph.importers.get_mut(&importer_path) {
                deps.extend(additions);
                deps.sort_by(|a, b| a.name.cmp(&b.name));
            }
        }
    }
    (graph, hoisted_names)
}

/// What each package's `database_peers` point at: `package key -> peer -> target
/// key`, all canonical. See [`database_peer_targets`].
pub(crate) type DatabasePeerTargets = BTreeMap<String, BTreeMap<String, String>>;

/// The highest version of each `database_peers` target any context of the package
/// holds on its path. A context is what the peer-context pass visits, so this
/// finds what an optional peer would, from the same places: a target nothing on
/// the path provides stays unbound, and the package's phantom eject still decides
/// how its import resolves.
///
/// One target per package, whatever its consumers depend on, is what keeps a
/// database entry from splitting the package. As a peer it gives two workspace
/// members on different versions of the target two copies where pnpm, which has
/// no such entry, installs one. pnpm's answer to the same import is likewise one
/// copy resolving one hoisted target.
///
/// `link_members` stands in the workspace members importers chose, which the graph
/// holds no package for yet, so a target can be one of them.
pub(crate) fn database_peer_targets(
    graph: &LockfileGraph,
    auto_installed: &AutoInstalledPeers,
    extensions: &[PackageExtension],
    options: &PeerContextOptions,
    link_members: impl FnOnce(&mut LockfileGraph),
) -> DatabasePeerTargets {
    let declared = database_peers_by_package(graph, extensions);
    if declared.is_empty() {
        return DatabasePeerTargets::new();
    }
    let mut linked = LockfileGraph {
        importers: graph.importers.clone(),
        packages: graph.packages.clone(),
        ..Default::default()
    };
    link_members(&mut linked);
    for (key, peers) in &declared {
        let Some(pkg) = linked.packages.get_mut(key) else {
            continue;
        };
        for (peer, range) in peers {
            pkg.peer_dependencies.insert(peer.clone(), range.clone());
            pkg.peer_dependencies_meta
                .insert(peer.clone(), PeerDepMeta { optional: true });
        }
    }

    let binding = Binding::new(&linked, auto_installed, &options.rules());
    let mut candidates: BTreeMap<(&str, &str), Vec<&LockedPackage>> = BTreeMap::new();
    for copy in binding.reached().flat_map(|(_, copies)| copies) {
        let Some((key, peers)) = declared.get_key_value(copy.key()) else {
            continue;
        };
        for peer in peers.keys() {
            if let Some(Some(target)) = copy.provider(peer) {
                candidates
                    .entry((key.as_str(), peer.as_str()))
                    .or_default()
                    .push(target);
            }
        }
    }
    let mut targets = DatabasePeerTargets::new();
    for ((key, peer), bucket) in candidates {
        if let Some(target) = highest_version(bucket.into_iter(), |_| true) {
            targets
                .entry(key.to_string())
                .or_default()
                .insert(peer.to_string(), target.dep_path.clone());
        }
    }
    targets
}

/// Wire each package's [`database_peer_targets`] as an optional edge, once the
/// peer-context pass is over. An edge in that pass would be a path pnpm does not
/// have, carrying the package's dependencies into its target's subtree as peer
/// providers and the target's peers back into the package's own key.
///
/// A target with several variants offers its largest, ties going to the greater
/// key, the variant `dedupe-peer-dependents` would keep.
pub(crate) fn bind_database_peers(graph: &mut LockfileGraph, targets: &DatabasePeerTargets) {
    if targets.is_empty() {
        return;
    }
    let mut largest: BTreeMap<&str, &LockedPackage> = BTreeMap::new();
    for (key, pkg) in &graph.packages {
        // Ascending key order makes the later of two equal sizes the greater key.
        let canonical = canonical_tail(key);
        if largest
            .get(canonical)
            .is_none_or(|other| pkg.dependencies.len() >= other.dependencies.len())
        {
            largest.insert(canonical, pkg);
        }
    }
    let mut edges: Vec<(String, String, String)> = Vec::new();
    for key in graph.packages.keys() {
        let Some(peers) = targets.get(canonical_tail(key)) else {
            continue;
        };
        for (peer, target) in peers {
            if let Some(variant) = largest.get(target.as_str()) {
                let tail = variant
                    .dep_path
                    .strip_prefix(&format!("{peer}@"))
                    .unwrap_or(&variant.version);
                edges.push((key.clone(), peer.clone(), tail.to_string()));
            }
        }
    }
    for (key, peer, tail) in edges {
        if let Some(pkg) = graph.packages.get_mut(&key) {
            pkg.optional_dependencies.insert(peer.clone(), tail.clone());
            pkg.dependencies.insert(peer, tail);
        }
    }
}

/// The packages that can stand in for a missing peer, by the name they are installed under.
/// Behind an alias is another package than that name says. npm and Bun take it anyway, and
/// pnpm never does. In a tree that Yarn laid out a package loads whatever has the name, so
/// an alias counts there as long as nothing else does.
fn peer_candidates<'g>(
    packages: impl Iterator<Item = &'g LockedPackage>,
    hoisting: PeerHoisting,
) -> FxHashMap<&'g str, Vec<&'g LockedPackage>> {
    let mut candidates: FxHashMap<&str, Vec<&LockedPackage>> = FxHashMap::default();
    for pkg in packages {
        candidates.entry(pkg.name.as_str()).or_default().push(pkg);
    }
    if !matches!(hoisting, PeerHoisting::Npm | PeerHoisting::Bun) {
        let is_alias = |pkg: &&LockedPackage| pkg.alias_of.is_some();
        candidates.retain(|_, packages| {
            let only_aliases = packages.iter().all(is_alias);
            if !only_aliases {
                packages.retain(|pkg| !is_alias(pkg));
            }
            !only_aliases || hoisting == PeerHoisting::Placed
        });
    }
    candidates
}

/// The highest semver version among `packages` that `qualifies`. An unparseable
/// version never wins.
fn highest_version<'g>(
    packages: impl Iterator<Item = &'g LockedPackage>,
    qualifies: impl Fn(&LockedPackage) -> bool,
) -> Option<&'g LockedPackage> {
    packages
        .filter(|p| qualifies(p))
        .filter_map(|p| {
            node_semver::Version::parse(&p.version)
                .ok()
                .map(|version| (version, p))
        })
        .max_by(|a, b| a.0.cmp(&b.0))
        .map(|(_, p)| p)
}

/// Temporarily promote the peers an importer's packages miss to the importer's
/// direct deps, from the versions the graph already holds. pnpm's `hoistPeers`,
/// `addResolvedPeerProviders` and `getHoistableOptionalPeers`, in pnpm's order:
/// required peers until none can be hoisted, then the providers of peers that
/// packages bound from a parent, then one round of optional ones.
///
/// This is why pnpm installs `my-bad@0.2.11(vite@7.3.7)` once where a provider on
/// only some paths would otherwise leave a bare copy beside the bound one: a
/// package that misses the peer binds it here too. The order decides the version:
/// with `@babel/core` 8 in the graph through `@angular/compiler-cli`, `styled-jsx`'s
/// optional `@babel/core` takes 7 if a package elsewhere requires `^7` with nothing
/// providing it, or binds 7 from a parent. Otherwise it takes the highest version
/// its range accepts. Nothing new is installed, since a peer with no version in the
/// graph stays missing.
///
/// A peer is missing when the peer-context pass finds no provider on the package's
/// path, so that pass decides it. Each round can expose more: a hoisted provider's
/// own peers are visited for the first time from the importer. Every round hoists a
/// new name or ends the loop, so it ends.
///
/// An optional candidate whose own peers the importer provides at versions outside
/// their ranges is passed over (pnpm's `peersAcceptProvidedVersions`): hoisting it
/// would create a peer conflict the importer never asked for. A workspace root's
/// own dependency needs no bound, since the pass already resolves a missing peer
/// from the root (`resolve_from_workspace_root`). Additions are recorded in
/// `hoisted` for [`remove_auto_installed_peers`].
pub fn hoist_missing_peers(
    mut graph: LockfileGraph,
    hoisted: &mut AutoInstalledPeers,
    options: &PeerContextOptions,
) -> LockfileGraph {
    // Where the root's version doesn't always win, it is left out of the probes and
    // weighed in `hoistable_peers`: one out of range is what an optional peer falls
    // back to when nothing can be hoisted.
    let probe = bind::Rules {
        resolve_from_workspace_root: options.resolve_from_workspace_root
            && options.hoisting.takes_root_first(true, false),
        ..options.rules()
    };
    let path_probe = bind::Rules {
        path_only: true,
        ..probe
    };
    loop {
        let path_only = Binding::new(&graph, hoisted, &path_probe);
        let mut additions = hoistable_peers(&graph, &path_only, false, options);
        if additions.is_empty() && options.auto_install_peers {
            additions = parent_provided_peers(&graph, &path_only, options);
        }
        if additions.is_empty() {
            let bound = Binding::new(&graph, hoisted, &probe);
            additions = hoistable_peers(&graph, &bound, true, options);
        }
        if additions.is_empty() {
            return graph;
        }
        for (importer_path, deps) in additions {
            let names = hoisted.entry(importer_path.clone()).or_default();
            names.extend(deps.iter().map(|d| d.name.clone()));
            if let Some(direct_deps) = graph.importers.get_mut(&importer_path) {
                direct_deps.extend(deps);
                direct_deps.sort_by(|a, b| a.name.cmp(&b.name));
            }
        }
    }
}

/// One round of [`hoist_missing_peers`]: what each importer can hoist of the peers
/// that are `optional` or else required, given `bound`, the copies of `graph`.
fn hoistable_peers(
    graph: &LockfileGraph,
    bound: &Binding,
    optional: bool,
    options: &PeerContextOptions,
) -> BTreeMap<String, Vec<DirectDep>> {
    let left_out = bound.left_out();
    let kept = graph
        .packages
        .iter()
        .filter(|(key, _)| !left_out.contains(key.as_str()));
    let providers = peer_candidates(kept.map(|(_, pkg)| pkg), options.hoisting);
    let direct_versions = |deps: &[DirectDep]| -> FxHashMap<String, String> {
        deps.iter()
            .filter_map(|d| {
                let pkg = graph.packages.get(&d.dep_path)?;
                Some((d.name.clone(), pkg.version.clone()))
            })
            .collect()
    };
    let root_versions = graph
        .importers
        .get(".")
        .map(|deps| direct_versions(deps))
        .unwrap_or_default();
    let root_deps: &[DirectDep] = graph
        .importers
        .get(".")
        .filter(|_| options.resolve_from_workspace_root)
        .map_or(&[], Vec::as_slice);

    let mut additions: BTreeMap<String, Vec<DirectDep>> = BTreeMap::new();
    for (importer_path, copies) in bound.reached() {
        let direct_deps = graph.importers.get(importer_path);
        let mut provided = root_versions.clone();
        provided.extend(direct_versions(
            direct_deps.map(Vec::as_slice).unwrap_or_default(),
        ));
        for (peer, ranges) in missing_peers(&copies, optional, options) {
            if direct_deps.is_some_and(|deps| deps.iter().any(|d| d.name == peer)) {
                continue;
            }
            let in_range = |version: &str| ranges.iter().all(|r| satisfies_peer(version, r));
            let accepted = |candidate: &LockedPackage| {
                in_range(&candidate.version)
                    && (!optional
                        || candidate.peer_dependencies.iter().all(|(name, range)| {
                            provided
                                .get(name)
                                .is_none_or(|version| satisfies_peer(version, range))
                        }))
            };
            // The root's version is hoisted into the member like any other, so that it
            // is also what provides the member's optional peers of that name.
            let from_root = root_deps
                .iter()
                .find(|dep| dep.name == peer)
                .and_then(|dep| graph.packages.get(&dep.dep_path))
                .filter(|p| {
                    options
                        .hoisting
                        .takes_root_first(optional, in_range(&p.version))
                });
            // Of the rest, a copy that some package takes from git or a tarball is that
            // package's own, so it comes last.
            let provider = from_root.or_else(|| {
                let bucket = providers.get(peer.as_str())?;
                highest_version(bucket.iter().copied(), |candidate| {
                    !is_fetched_by_url(candidate) && accepted(candidate)
                })
                .or_else(|| highest_version(bucket.iter().copied(), accepted))
            });
            if let Some(provider) = provider {
                additions
                    .entry(importer_path.to_string())
                    .or_default()
                    .push(DirectDep {
                        name: peer,
                        dep_path: provider.dep_path.clone(),
                        dep_type: DepType::Optional,
                        specifier: None,
                    });
            }
        }
    }
    additions
}

/// What each importer can hoist of the peers its packages bound from a parent in
/// `path_only`, where nothing but the path provides a required peer. A package
/// elsewhere under the importer that misses one takes that version ahead of the
/// highest in the graph. pnpm keeps whichever parent it reached last, which depends
/// on its traversal; several versions here give the highest.
fn parent_provided_peers(
    graph: &LockfileGraph,
    path_only: &Binding,
    options: &PeerContextOptions,
) -> BTreeMap<String, Vec<DirectDep>> {
    let mut additions: BTreeMap<String, Vec<DirectDep>> = BTreeMap::new();
    for (importer_path, copies) in path_only.reached() {
        let mut bound: BTreeMap<&str, Vec<&LockedPackage>> = BTreeMap::new();
        for copy in copies {
            for (peer, _) in counted_peers(copy.package(), options) {
                if let Some(Some(provider)) = copy.provider(peer) {
                    bound.entry(peer).or_default().push(provider);
                }
            }
        }
        for (peer, bucket) in bound {
            if graph.importers[importer_path]
                .iter()
                .any(|d| d.name == peer)
            {
                continue;
            }
            if let Some(provider) = highest_version(bucket.into_iter(), |_| true) {
                additions
                    .entry(importer_path.to_string())
                    .or_default()
                    .push(DirectDep {
                        name: peer.to_string(),
                        dep_path: provider.dep_path.clone(),
                        dep_type: DepType::Optional,
                        specifier: None,
                    });
            }
        }
    }
    additions
}

/// The `optional` or else required peers that `copies` have no provider for, with
/// the ranges declared for each.
fn missing_peers(
    copies: &[Reached],
    optional: bool,
    options: &PeerContextOptions,
) -> BTreeMap<String, BTreeSet<String>> {
    let mut missing: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for copy in copies {
        let pkg = copy.package();
        for (peer, range) in counted_peers(pkg, options) {
            let is_optional = pkg
                .peer_dependencies_meta
                .get(peer)
                .is_some_and(|meta| meta.optional);
            if is_optional == optional && copy.provider(peer).is_none() {
                missing
                    .entry(peer.to_string())
                    .or_default()
                    .insert(range.to_string());
            }
        }
    }
    missing
}

/// The peers of `pkg` that hoisting weighs, with their ranges. One named only in
/// `peerDependenciesMeta` doesn't count under [`PeerHoisting::Pnpm10`].
fn counted_peers<'p>(
    pkg: &'p LockedPackage,
    options: &PeerContextOptions,
) -> impl Iterator<Item = (&'p str, &'p str)> + use<'p> {
    let skip_meta_only = options.hoisting == PeerHoisting::Pnpm10;
    pkg.peer_dependencies
        .iter()
        .filter(move |(peer, _)| !(skip_meta_only && pkg.meta_only_peers.contains(*peer)))
        .map(|(peer, range)| (peer.as_str(), range.as_str()))
}

/// Strip the importer entries [`hoist_auto_installed_peers`] synthesized,
/// once the peer-context and graph-filter passes that needed them have
/// run.
///
/// This is what keeps the final graph's `importers` a faithful mirror of
/// the manifests: auto-installed peers stay resolved in `packages` (and
/// in each consumer's peer-suffixed snapshot), but they never serialize
/// as importer specifiers and never get a top-level `node_modules/<peer>`
/// link — matching pnpm 10. Removing by name is safe because the hoist
/// only adds names the importer didn't already have.
pub fn remove_auto_installed_peers(graph: &mut LockfileGraph, hoisted: &AutoInstalledPeers) {
    for (importer_path, names) in hoisted {
        if let Some(deps) = graph.importers.get_mut(importer_path) {
            deps.retain(|d| !names.contains(&d.name));
        }
    }
    // A hoisted provider was also visited from the importer, and its peers may
    // bind differently there than under the packages that use it. Nothing
    // reaches that variant once the importer entry is gone.
    if !hoisted.is_empty() {
        graph.retain_reached();
    }
}

/// Knobs controlling the peer-context pass. Plumbed from four
/// pnpm-compatible settings (`dedupe-peer-dependents`, `dedupe-peers`,
/// `resolve-peers-from-workspace-root`, `peers-suffix-max-length`)
/// through the `Resolver`'s `with_*` setters.
#[derive(Debug, Clone, Copy)]
pub struct PeerContextOptions {
    /// When true, a copy of a package gives way to a larger one that has all its
    /// dependencies and peers. Matches pnpm's default.
    pub dedupe_peer_dependents: bool,
    /// When true, a suffix names each peer as `name@version`, without the
    /// peers that peer resolved: `(react-dom@18.2.0)(react@18.2.0)` instead of
    /// `(react-dom@18.2.0(react@18.2.0))(react@18.2.0)`. Copies that differ
    /// in nothing else are one.
    pub dedupe_peers: bool,
    /// When true, unresolved peers can be satisfied by a dep declared
    /// at the root importer (`"."`) even if no ancestor scope carries
    /// the peer. `Binding::provider` has the order.
    pub resolve_from_workspace_root: bool,
    /// Byte cap on the peer-ID suffix body after which the entire
    /// suffix is replaced by a parenthesized short hash `(<short-hash>)`
    /// (pnpm's `createPeerDepGraphHash`). pnpm's default is 1000.
    pub peers_suffix_max_length: usize,
    /// Whose rules supply a peer with no provider on its package's path.
    pub hoisting: PeerHoisting,
    /// Whether a required peer that nothing provides is installed (`auto-install-peers`).
    pub auto_install_peers: bool,
    /// Whether an optional peer replaces the package's own dependency of that name even
    /// where nothing in scope provides it. See [`own::OwnDependency`].
    pub optional_peer_replaces_dependency: bool,
    /// Whether only the parent of a package replaces a dependency of its own by
    /// providing the peer, as with Yarn 2 and later.
    pub parent_replaces_dependency: bool,
}

impl Default for PeerContextOptions {
    fn default() -> Self {
        Self {
            dedupe_peer_dependents: true,
            dedupe_peers: false,
            resolve_from_workspace_root: true,
            peers_suffix_max_length: 1000,
            hoisting: PeerHoisting::Pnpm11,
            auto_install_peers: true,
            optional_peer_replaces_dependency: false,
            parent_replaces_dependency: false,
        }
    }
}

impl PeerContextOptions {
    fn rules(&self) -> bind::Rules {
        bind::Rules {
            resolve_from_workspace_root: self.resolve_from_workspace_root,
            path_only: false,
            hoisting: self.hoisting,
            auto_install_peers: self.auto_install_peers,
            parent_replaces_dependency: self.parent_replaces_dependency,
        }
    }
}

/// Compute peer-context suffixes over an already-resolved graph.
///
/// Takes a *canonical* graph — one `LockedPackage` per `(name,
/// version)` with `peer_dependencies` populated — and produces a
/// *contextualized* graph whose keys and transitive references carry
/// `(peer@ver)` suffixes when packages resolve peers differently in
/// different subtrees. Drives the sibling-symlink wiring in
/// `aube-linker` for peers, so every fetch/materialize site sees a
/// per-context identity for any package whose peers disambiguate.
///
/// Public so lockfile-driven installs can run the pass over graphs
/// parsed from npm/yarn/bun lockfiles (which emit canonical form —
/// no peer suffixes — and would otherwise leave peer-dependent
/// packages without their peers as `.aube/<pkg>/node_modules/<peer>`
/// siblings). Fresh resolves call it internally from
/// `Resolver::resolve`.
pub fn apply_peer_contexts(graph: LockfileGraph, options: &PeerContextOptions) -> LockfileGraph {
    apply_hoisted_peer_contexts(graph, &AutoInstalledPeers::new(), options)
}

/// [`apply_peer_contexts`] over a graph whose importers also hold `auto_installed`.
pub(crate) fn apply_hoisted_peer_contexts(
    mut canonical: LockfileGraph,
    auto_installed: &AutoInstalledPeers,
    options: &PeerContextOptions,
) -> LockfileGraph {
    let bound = Binding::new(&canonical, auto_installed, &options.rules()).distinct();
    let named = name::contextualize(bound, &canonical, options);
    (canonical.importers, canonical.packages) = named;
    canonical
}

/// The peer pass every *import* path runs after parsing a foreign lockfile,
/// before writing the converted one. A no-op for source formats that already
/// carry peer context.
///
/// npm, yarn and bun lockfiles serialize a flat, pre-hoisted tree with no peer-context
/// suffixes and no mirrored peer edges — while install deliberately SKIPS its
/// own peer pass for pnpm/aube incumbents, on the assumption that such a
/// lockfile is already peer-resolved. An import that writes a suffix-less
/// target therefore breaks that invariant: under the isolated store layout a
/// peer-dependent package lands with no sibling peer link and dies at runtime
/// with `Cannot find package` (#453).
///
/// Deliberately narrower than install's equivalent sequence:
///
/// * [`platform::filter_graph`](crate::platform::filter_graph) is NOT run — an
///   imported lockfile stays cross-platform, so no host pruning.
/// * A yarn v1 graph has to have its `peerDependencies` filled in first (the
///   format records none), or the pass has nothing to resolve.
/// * The options are [`PeerContextOptions::default()`]'s, because import threads
///   no settings context. Those defaults match aube's own settings defaults, so a
///   project with no peer-knob overrides gets install-identical suffixes; one
///   that DOES override a knob (e.g. `dedupe-peers`) won't see it reflected —
///   a fidelity gap, never a runtime break, since a later install reads the
///   written lockfile as an already-resolved incumbent and consumes the
///   suffixes as-is.
pub fn peer_pass_for_import(
    graph: LockfileGraph,
    kind: LockfileKind,
    project_dir: &std::path::Path,
    lockfile_per_project: bool,
) -> LockfileGraph {
    if kind.records_peer_contexts() {
        return graph;
    }
    let options = PeerContextOptions {
        parent_replaces_dependency: kind == LockfileKind::YarnBerry,
        ..PeerContextOptions::default()
    };
    resolve_lockfile_peers(graph, project_dir, &options, lockfile_per_project, |_| {})
}

/// Resolve the peers of a graph read from a lockfile that records no peer
/// contexts, the way a fresh resolve does on its way out. `filter` drops what
/// isn't wanted: after the hoist, because bun keeps a peer nothing else depends
/// on reachable only through it, and before the rest, so that nothing dropped
/// can be what a peer resolves to.
///
/// With `lockfile_per_project` each project is alone in it: a package finds a peer
/// among those of its project, never in another one.
pub fn resolve_lockfile_peers(
    mut graph: LockfileGraph,
    project_dir: &std::path::Path,
    options: &PeerContextOptions,
    lockfile_per_project: bool,
    mut filter: impl FnMut(&mut LockfileGraph),
) -> LockfileGraph {
    for pkg in graph.packages.values_mut() {
        pkg.peer_dependencies = pkg.peer_dependencies_with_meta_defaults();
    }
    let options = &PeerContextOptions {
        hoisting: PeerHoisting::Placed,
        ..*options
    };
    let importer_member_links = crate::resolve::lockfile_member_links(&graph, project_dir);
    let mut member_links = BTreeMap::new();
    let mut bind_peers = |mut graph: LockfileGraph| {
        let own_peers = take_own_peers(&mut graph, &AutoInstalledPeers::new(), options);
        let (mut graph, mut auto_installed) = hoist_auto_installed_peers(graph, options);
        filter(&mut graph);
        let mut graph = hoist_missing_peers(graph, &mut auto_installed, options);
        let links = crate::resolve::link_workspace_members(&mut graph, &importer_member_links);
        member_links.extend(links);
        let mut graph = apply_hoisted_peer_contexts(graph, &auto_installed, options);
        // The hoisted importer entries were scaffolding for the passes above; pnpm
        // never surfaces auto-installed peers as importer deps.
        remove_auto_installed_peers(&mut graph, &auto_installed);
        restore_own_peers(&mut graph, &own_peers);
        graph
    };
    let mut graph = if lockfile_per_project {
        graph.map_projects(bind_peers)
    } else {
        bind_peers(graph)
    };
    crate::resolve::unlink_workspace_members(&mut graph, &member_links);
    graph
}

/// Everything before the first `(`: a dep path, or the tail of an edge, without its
/// peer suffix.
fn canonical_tail(s: &str) -> &str {
    s.split('(').next().unwrap_or(s)
}

/// Whether the package comes from git or a tarball, not from the registry or a
/// directory.
fn is_fetched_by_url(pkg: &LockedPackage) -> bool {
    pkg.local_source.as_ref().is_some_and(|source| {
        !matches!(
            source,
            LocalSource::Directory(_) | LocalSource::Link(_) | LocalSource::Portal(_)
        )
    })
}

/// pnpm's `linkPathToPeerVersion`: the peer id of a `link:` provider is its
/// path relative to the lockfile directory, made filename-safe the way
/// filenamify v4 did it, so pnpm 10 and 12 write the same suffix. Leading
/// dots are dropped and every run of `/`, `\`, `+`, a reserved filename
/// character or a control character becomes one `+`: `packages/react` is
/// `(react@packages+react)`. Lossy by pnpm's own choice (pnpm/pnpm#11272).
fn link_path_to_peer_version(rel_path: &str) -> String {
    let replaced = |c: char| (c as u32) < 32 || "\"*+/:<>?\\|".contains(c);
    let mut out = String::with_capacity(rel_path.len());
    let mut last_was_plus = true;
    for c in rel_path.trim_start_matches('.').chars() {
        if !replaced(c) {
            out.push(c);
            last_was_plus = false;
        } else if !last_was_plus {
            out.push('+');
            last_was_plus = true;
        }
    }
    let trimmed = out.trim_end_matches(['+', '.']);
    if !trimmed.is_empty() {
        trimmed.to_string()
    } else if rel_path.is_empty() {
        String::new()
    } else {
        "+".to_string()
    }
}

/// pnpm's `createShortHash`: the lowercase SHA-256 hex digest of
/// `input`, truncated to its first 32 characters (16 bytes).
fn short_peer_hash(input: &str) -> String {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(input.as_bytes());
    let mut out = String::with_capacity(32);
    for byte in digest.iter().take(16) {
        use std::fmt::Write;
        let _ = write!(out, "{byte:02x}");
    }
    out
}

/// Concatenate `(name@version…)` segments into a peer suffix, in the order
/// pnpm's `createPeerDepGraphHash` sorts its peer ids: by the whole
/// `name@version(…)` string, so `(react-dom@19.2.0(react@19.2.0))` comes
/// before `(react@19.2.0)`. Every segment opens with `(` and names differ,
/// so sorting the wrapped segments gives the same order.
fn join_peer_segments(segments: impl Iterator<Item = String>) -> String {
    let mut segments: Vec<String> = segments.collect();
    segments.sort_unstable();
    segments.concat()
}

/// Final peer-context tail for an already-built `(name@version)…`
/// `suffix`, mirroring pnpm's `createPeerDepGraphHash`. pnpm derives
/// `dirName` by joining the sorted peer ids with `)(` — i.e. the suffix
/// without its outer parens — hashes it with `createShortHash` when it
/// exceeds `peersSuffixMaxLength`, and always re-wraps the result in a
/// single `(...)`. Keeping that shape means a capped suffix aube writes
/// into `pnpm-lock.yaml` is `(<short-hash>)` — byte-compatible with
/// pnpm — never a bare `_<hex>` marker.
pub(crate) fn effective_peer_suffix(suffix: &str, max_length: usize) -> String {
    // `dir_name` == pnpm's `dirName`: the suffix without the outer `(`
    // and `)` that wrap the first and last peer segment. `suffix` is
    // always a concatenation of `(…)` groups here, so stripping one
    // byte off each end is safe; an empty suffix degrades to empty.
    let dir_name = suffix
        .strip_prefix('(')
        .and_then(|s| s.strip_suffix(')'))
        .unwrap_or(suffix);
    if dir_name.len() > max_length {
        format!("({})", short_peer_hash(dir_name))
    } else {
        suffix.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn locked(name: &str, deps: &[(&str, &str)]) -> LockedPackage {
        LockedPackage {
            name: name.to_string(),
            version: "1.0.0".to_string(),
            dep_path: format!("{name}@1.0.0"),
            dependencies: deps
                .iter()
                .map(|(n, v)| ((*n).to_string(), (*v).to_string()))
                .collect(),
            ..Default::default()
        }
    }

    /// `root -> app -> {plugin, sibling}` and `sibling -> theme`. `theme`
    /// is only ever a *cousin* of `plugin` (never an ancestor, the root,
    /// or one of plugin's own deps), so the single way to reach it from
    /// plugin's peer is the graph-wide scan.
    fn graph_with_cousin_peer() -> LockfileGraph {
        let mut g = LockfileGraph::default();
        g.importers.insert(
            ".".to_string(),
            vec![DirectDep {
                name: "app".to_string(),
                dep_path: "app@1.0.0".to_string(),
                dep_type: DepType::Production,
                specifier: Some("1.0.0".to_string()),
            }],
        );
        for p in [
            locked("app", &[("plugin", "1.0.0"), ("sibling", "1.0.0")]),
            locked("plugin", &[]),
            locked("sibling", &[("theme", "1.0.0")]),
            locked("theme", &[]),
        ] {
            g.packages.insert(p.dep_path.clone(), p);
        }
        g
    }

    #[test]
    fn optional_peer_is_not_bound_via_graph_scan() {
        let mut g = graph_with_cousin_peer();
        let plugin = g.packages.get_mut("plugin@1.0.0").expect("plugin present");
        plugin
            .peer_dependencies
            .insert("theme".to_string(), "*".to_string());
        plugin
            .peer_dependencies_meta
            .insert("theme".to_string(), PeerDepMeta { optional: true });

        let out = apply_peer_contexts(g, &PeerContextOptions::default());

        assert!(
            out.packages.contains_key("plugin@1.0.0"),
            "plugin keeps bare key"
        );
        assert!(
            !out.packages.contains_key("plugin@1.0.0(theme@1.0.0)"),
            "an optional peer reachable only via the graph scan must stay \
             unresolved so it surfaces under transitivePeerDependencies"
        );
    }

    #[test]
    fn required_peer_still_binds_via_graph_scan() {
        // Same shape, but `theme` is a *required* peer (no meta entry):
        // the graph-wide scan still binds it, proving the narrowing above
        // is specific to optional peers and not a regression.
        let mut g = graph_with_cousin_peer();
        let plugin = g.packages.get_mut("plugin@1.0.0").expect("plugin present");
        plugin
            .peer_dependencies
            .insert("theme".to_string(), "*".to_string());

        let out = apply_peer_contexts(g, &PeerContextOptions::default());

        assert!(
            out.packages.contains_key("plugin@1.0.0(theme@1.0.0)"),
            "a required peer should still resolve through the graph-wide scan"
        );
    }

    fn optional_peer(pkg: &mut LockedPackage, name: &str, range: &str) {
        pkg.peer_dependencies
            .insert(name.to_string(), range.to_string());
        pkg.peer_dependencies_meta
            .insert(name.to_string(), PeerDepMeta { optional: true });
    }

    fn importer(g: &mut LockfileGraph, deps: &[&str]) {
        g.importers.insert(
            ".".to_string(),
            deps.iter()
                .map(|name| DirectDep {
                    name: (*name).to_string(),
                    dep_path: format!("{name}@1.0.0"),
                    dep_type: DepType::Production,
                    specifier: Some("1.0.0".to_string()),
                })
                .collect(),
        );
    }

    /// The `@sentry/node` shape: `node -> node-core -> otel`, where
    /// `node-core` peers on `core` optionally and `otel` requires it, so
    /// `core` is auto-installed into `otel`'s own deps. `core` bubbles up
    /// onto `node-core`'s key, and `node-core` must link it too.
    #[test]
    fn optional_peer_named_in_key_by_a_descendant_is_linked() {
        let mut g = LockfileGraph::default();
        importer(&mut g, &["node"]);
        let mut node_core = locked("node-core", &[("otel", "1.0.0")]);
        optional_peer(&mut node_core, "core", "^1.0.0");
        let mut otel = locked("otel", &[("core", "1.0.0")]);
        otel.peer_dependencies
            .insert("core".to_string(), "^1.0.0".to_string());
        for p in [
            locked("node", &[("node-core", "1.0.0")]),
            node_core,
            otel,
            locked("core", &[]),
        ] {
            g.packages.insert(p.dep_path.clone(), p);
        }

        let out = apply_peer_contexts(g, &PeerContextOptions::default());

        let node_core = out
            .packages
            .get("node-core@1.0.0(core@1.0.0)")
            .expect("node-core carries the core peer in its key");
        assert_eq!(
            node_core.dependencies.get("core").map(String::as_str),
            Some("1.0.0"),
            "a peer the key claims must also be an edge, or the linker never \
             places it next to node-core"
        );
        assert!(
            node_core.optional_dependencies.contains_key("core"),
            "the edge for an optional peer is an optional edge"
        );
    }

    /// pnpm binds an optional peer to the provider on the path even when
    /// its version is outside the declared range, and only warns.
    #[test]
    fn optional_peer_binds_an_out_of_range_provider_on_the_path() {
        let mut g = LockfileGraph::default();
        importer(&mut g, &["plugin", "oxc"]);
        let mut plugin = locked("plugin", &[]);
        optional_peer(&mut plugin, "oxc", "^0.5.0");
        g.packages.insert(plugin.dep_path.clone(), plugin);
        let oxc = locked("oxc", &[]);
        g.packages.insert(oxc.dep_path.clone(), oxc);

        let out = apply_peer_contexts(g, &PeerContextOptions::default());

        let plugin = out
            .packages
            .get("plugin@1.0.0(oxc@1.0.0)")
            .expect("the importer's out-of-range oxc resolves the optional peer");
        assert_eq!(
            plugin.dependencies.get("oxc").map(String::as_str),
            Some("1.0.0")
        );
    }

    #[test]
    fn linked_workspace_root_peer_uses_manifest_version_and_local_target() {
        let mut g = LockfileGraph::default();
        g.importers.insert(
            ".".to_string(),
            vec![DirectDep {
                name: "theme".to_string(),
                dep_path: "theme@link+0123456789abcdef".to_string(),
                dep_type: DepType::Production,
                specifier: Some("link:theme".to_string()),
            }],
        );
        g.importers.insert(
            "packages/app".to_string(),
            vec![DirectDep {
                name: "plugin".to_string(),
                dep_path: "plugin@1.0.0".to_string(),
                dep_type: DepType::Production,
                specifier: Some("1.0.0".to_string()),
            }],
        );
        g.packages.insert(
            "theme@link+0123456789abcdef".to_string(),
            LockedPackage {
                name: "theme".to_string(),
                version: "4.10.0".to_string(),
                dep_path: "theme@link+0123456789abcdef".to_string(),
                local_source: Some(LocalSource::Link("theme".into())),
                ..Default::default()
            },
        );
        let mut plugin = locked("plugin", &[]);
        plugin
            .peer_dependencies
            .insert("theme".to_string(), "^4.0.0".to_string());
        plugin
            .peer_dependencies_meta
            .insert("theme".to_string(), PeerDepMeta { optional: true });
        g.packages.insert(plugin.dep_path.clone(), plugin);

        let out = apply_peer_contexts(g, &PeerContextOptions::default());

        // pnpm 10 and 12 write `plugin@1.0.0(theme@theme)`: the range is checked
        // against the manifest version, and the suffix names the link path.
        let plugin = out
            .packages
            .get("plugin@1.0.0(theme@theme)")
            .expect("linked root dependency should satisfy the peer at its manifest version");
        assert_eq!(
            plugin.dependencies.get("theme").map(String::as_str),
            Some("link+0123456789abcdef"),
            "the linker keeps the local target"
        );
    }

    /// `(key, dependencies as keys, peers)`. A peer accepts any version, and is
    /// optional when it ends in `?`.
    type Pkg<'a> = (&'a str, &'a [&'a str], &'a [&'a str]);

    fn split_key(key: &str) -> (&str, &str) {
        key.rsplit_once('@').expect("a `name@version` key")
    }

    fn graph(importers: &[(&str, &[&str])], packages: &[Pkg]) -> LockfileGraph {
        let mut g = LockfileGraph::default();
        for (path, deps) in importers {
            let deps = deps.iter().map(|key| DirectDep {
                name: split_key(key).0.to_string(),
                dep_path: (*key).to_string(),
                dep_type: DepType::Production,
                specifier: None,
            });
            g.importers.insert((*path).to_string(), deps.collect());
        }
        for (key, deps, peers) in packages {
            let (name, version) = split_key(key);
            let deps: Vec<_> = deps.iter().map(|dep| split_key(dep)).collect();
            let mut pkg = locked(name, &deps);
            pkg.version = version.to_string();
            pkg.dep_path = (*key).to_string();
            for peer in *peers {
                match peer.strip_suffix('?') {
                    Some(peer) => optional_peer(&mut pkg, peer, "*"),
                    None => {
                        pkg.peer_dependencies
                            .insert((*peer).to_string(), "*".to_string());
                    }
                }
            }
            g.packages.insert(pkg.dep_path.clone(), pkg);
        }
        g
    }

    /// The key of the package an importer reaches along `path`.
    fn reach(graph: &LockfileGraph, importer: &str, path: &[&str]) -> String {
        let (first, rest) = path.split_first().expect("a path");
        let mut key = graph.importers[importer]
            .iter()
            .find(|dep| dep.name == *first)
            .unwrap_or_else(|| panic!("{importer} has no {first}"))
            .dep_path
            .clone();
        for name in rest {
            let tail = graph.packages[&key]
                .dependencies
                .get(*name)
                .unwrap_or_else(|| panic!("{key} has no {name}"));
            key = format!("{name}@{tail}");
        }
        key
    }

    /// `wrap` declares no peers, but its `lib` takes `peer` from whoever installs
    /// `wrap`.
    const WRAPPED: [Pkg; 4] = [
        ("wrap@1.0.0", &["lib@1.0.0"], &[]),
        ("lib@1.0.0", &[], &["peer"]),
        ("peer@1.0.0", &[], &[]),
        ("peer@2.0.0", &[], &[]),
    ];
    const TWO_MEMBERS: [(&str, &[&str]); 2] = [
        ("a", &["peer@1.0.0", "wrap@1.0.0"]),
        ("b", &["peer@2.0.0", "wrap@1.0.0"]),
    ];

    #[test]
    fn a_package_that_only_passes_a_peer_on_has_a_copy_for_each_provider() {
        let members = graph(&TWO_MEMBERS, &WRAPPED);
        let mut packages = WRAPPED.to_vec();
        packages.push(("one@1.0.0", &["peer@1.0.0", "wrap@1.0.0"], &[]));
        packages.push(("two@1.0.0", &["peer@2.0.0", "wrap@1.0.0"], &[]));
        let one_project = graph(&[(".", &["one@1.0.0", "two@1.0.0"])], &packages);

        let options = PeerContextOptions::default();
        let members = apply_peer_contexts(members, &options);
        let one_project = apply_peer_contexts(one_project, &options);

        for (graph, importer, path) in [
            (&members, "a", &["wrap"][..]),
            (&one_project, ".", &["one", "wrap"][..]),
        ] {
            assert_eq!(reach(graph, importer, path), "wrap@1.0.0(peer@1.0.0)");
            let lib = [path, &["lib"]].concat();
            assert_eq!(reach(graph, importer, &lib), "lib@1.0.0(peer@1.0.0)");
        }
        for (graph, importer, path) in [
            (&members, "b", &["wrap"][..]),
            (&one_project, ".", &["two", "wrap"][..]),
        ] {
            assert_eq!(reach(graph, importer, path), "wrap@1.0.0(peer@2.0.0)");
            let peer = [path, &["lib", "peer"]].concat();
            assert_eq!(reach(graph, importer, &peer), "peer@2.0.0");
        }
    }

    /// npm and Bun put one `wrap` at the top of the project for both members.
    #[test]
    fn a_placed_lockfile_keeps_one_copy_of_a_package_that_only_passes_a_peer_on() {
        let out = apply_peer_contexts(
            graph(&TWO_MEMBERS, &WRAPPED),
            &PeerContextOptions {
                hoisting: PeerHoisting::Placed,
                ..Default::default()
            },
        );

        for member in ["a", "b"] {
            let peer = reach(&out, member, &["wrap", "lib", "peer"]);
            assert_eq!(peer, "peer@1.0.0", "in {member}");
        }
    }

    /// `holder` has `other` as `peer`. Yarn moves that folder up like any other, so a
    /// package that misses its peer finds it, unless the real `peer` is there.
    #[test]
    fn an_alias_provides_a_missing_peer_in_a_yarn_tree_that_has_no_other() {
        let packages: [Pkg; 6] = [
            ("holder@1.0.0", &["peer@2.0.0"], &[]),
            ("lib@1.0.0", &[], &["peer"]),
            ("peer@2.0.0", &[], &[]),
            ("wrap@1.0.0", &["lib@1.0.0"], &[]),
            ("needs@1.0.0", &["peer@1.0.0"], &[]),
            ("peer@1.0.0", &[], &[]),
        ];
        for (packages, direct, expected) in [
            (&packages[..4], &["holder@1.0.0"][..], "peer@2.0.0"),
            (&packages, &["holder@1.0.0", "needs@1.0.0"], "peer@1.0.0"),
        ] {
            for path in [&["lib", "peer"][..], &["wrap", "lib", "peer"]] {
                let package = format!("{}@1.0.0", path[0]);
                let mut graph = graph(&[(".", &[direct, &[&package]].concat())], packages);
                let alias = graph.packages.get_mut("peer@2.0.0").unwrap();
                alias.alias_of = Some("other".to_string());
                let options = PeerContextOptions::default();
                let dir = std::path::Path::new(".");
                let out = resolve_lockfile_peers(graph, dir, &options, false, |_| {});
                assert_eq!(
                    reach(&out, ".", path),
                    expected,
                    "{path:?} beside {direct:?}"
                );
            }
        }
    }

    /// `left` and `right` depend on each other, and each brings a peer that the
    /// other's plugin takes, so every turn around the cycle has a new provider.
    #[test]
    fn a_dependency_cycle_that_provides_its_own_peers_ends() {
        let out = apply_peer_contexts(
            graph(
                &[(".", &["left@1.0.0"])],
                &[
                    ("left@1.0.0", &["one@1.0.0", "right@1.0.0"], &[]),
                    ("right@1.0.0", &["left@1.0.0", "two@1.0.0"], &[]),
                    ("one@1.0.0", &[], &["two"]),
                    ("two@1.0.0", &[], &["one"]),
                ],
            ),
            &PeerContextOptions::default(),
        );

        let two = reach(&out, ".", &["left", "right", "left", "one", "two"]);
        assert!(two.starts_with("two@1.0.0"), "{two}");
    }

    /// pnpm names every copy before `dedupePeerDependents` merges any, so `tool` keeps
    /// the name its own `debug` gave it.
    #[test]
    fn a_package_keeps_its_name_when_its_dependency_gives_way_to_a_larger_copy() {
        let graph = || {
            graph(
                &[
                    ("a", &["tool@1.0.0"]),
                    ("b", &["color@1.0.0", "debug@1.0.0"]),
                ],
                &[
                    ("tool@1.0.0", &["debug@1.0.0"], &[]),
                    ("debug@1.0.0", &[], &["color?"]),
                    ("color@1.0.0", &[], &[]),
                ],
            )
        };
        for (dedupe_peer_dependents, debug) in
            [(true, "debug@1.0.0(color@1.0.0)"), (false, "debug@1.0.0")]
        {
            let options = PeerContextOptions {
                dedupe_peer_dependents,
                ..Default::default()
            };
            let out = apply_peer_contexts(graph(), &options);

            assert_eq!(reach(&out, "a", &["tool"]), "tool@1.0.0");
            assert_eq!(reach(&out, "a", &["tool", "debug"]), debug);
            assert_eq!(reach(&out, "b", &["debug"]), "debug@1.0.0(color@1.0.0)");
        }
    }

    #[test]
    fn a_link_path_becomes_the_peer_id_pnpm_writes() {
        for (path, id) in [
            ("packages/react", "packages+react"),
            ("./packages/b", "packages+b"),
            ("../packages/b", "packages+b"),
            (".hidden/pkg", "hidden+pkg"),
            ("react-local", "react-local"),
            ("a//b+c/", "a+b+c"),
            ("..", "+"),
            ("", ""),
        ] {
            assert_eq!(link_path_to_peer_version(path), id, "{path}");
        }
    }
}
