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
//! * [`apply_peer_contexts`] — gives a package one copy per set of peers its
//!   subtree binds ([`bind`]) and names each with pnpm's `(peer@ver)` suffixes
//!   ([`name`]). Drives the sibling-symlink wiring in `aube-linker` so each subtree
//!   that pins different peer versions gets its own virtual-store entry.
//! * [`DatabasePeers`] — links an embedder database's optional peers, in the graph an
//!   install links and in no other.
//!
//! [`detect_unmet_peers`] reports what the passes above couldn't wire
//! up, so the CLI can surface warnings.
//!
//! Call order from `Resolver::resolve`: `hoist_auto_installed_peers`
//! (fresh resolves only) → `take_own_peers` → `hoist_missing_peers` →
//! `apply_peer_contexts` → `remove_auto_installed_peers` → `restore_own_peers` →
//! `detect_unmet_peers`.

mod bind;
mod copies;
mod database;
mod name;
mod own;
mod recorded;
mod root_path;

pub(crate) use copies::ProjectCopies;

use crate::local_source::dep_path_for;
use crate::satisfies_peer;
use crate::semver_util::{
    peer_version_range, ranges_intersect, satisfies_peer_or_its_release, version_satisfies,
};
use crate::{FxHashMap, FxHashSet, PackageExtension};
use aube_lockfile::{DepType, DirectDep, LocalSource, LockedPackage, LockfileGraph, LockfileKind};
use aube_util::{CandidatePeers, PeerHoisting, RootPathPeers};
use bind::{Binding, Reached};
pub use database::DatabasePeers;
use own::{OwnDependency, OwnPeers};
pub(crate) use own::{peers_in_scope, restore_own_peers, take_own_peers};
pub(crate) use recorded::{PeerVersions, RecordedPeers, keeps_provider};
pub use root_path::lends_own_paths;
pub(crate) use root_path::{OwnPath, names_a_path};
use root_path::{is_shared, own_path_of, own_paths};
use std::borrow::Cow;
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

/// Project → peer → the version that the resolve has already picked for it.
pub(crate) type PickedPeers = BTreeMap<String, BTreeMap<String, String>>;

/// What was `picked`, by the keys that its packages have after the `renames`.
pub(crate) fn follow_renames(
    picked: &PickedPeers,
    renames: &BTreeMap<String, String>,
) -> PickedPeers {
    let mut picked = picked.clone();
    for (name, version) in picked.values_mut().flatten() {
        if let Some(key) = renames.get(&dep_path_for(name, version)) {
            let tail = key.strip_prefix(&dep_path_for(name, ""));
            *version = tail.unwrap_or(version).to_string();
        }
    }
    picked
}

/// As [`hoist_auto_installed_peers`], for those in `picked`.
pub(crate) fn hoist_picked_peers(
    graph: &mut LockfileGraph,
    picked: &PickedPeers,
) -> AutoInstalledPeers {
    let mut hoisted = AutoInstalledPeers::new();
    for (project, peers) in picked {
        let Some(deps) = graph.importers.get_mut(project) else {
            continue;
        };
        for (name, version) in peers {
            let dep_path = dep_path_for(name, version);
            if graph.packages.contains_key(&dep_path) {
                deps.push(DirectDep {
                    name: name.clone(),
                    dep_path,
                    dep_type: DepType::Optional,
                    specifier: None,
                });
                let names = hoisted.entry(project.clone()).or_default();
                names.insert(name.clone());
            }
        }
        deps.sort_by(|a, b| a.name.cmp(&b.name));
    }
    hoisted
}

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
    graph: LockfileGraph,
    options: &PeerContextOptions,
) -> (LockfileGraph, AutoInstalledPeers) {
    hoist_required_peers(graph, AutoInstalledPeers::new(), options)
}

/// [`hoist_auto_installed_peers`] beside those that were `hoisted` before.
pub(crate) fn hoist_required_peers(
    mut graph: LockfileGraph,
    mut hoisted: AutoInstalledPeers,
    options: &PeerContextOptions,
) -> (LockfileGraph, AutoInstalledPeers) {
    let hoisting = options.hoisting;
    let root_deps = options.offered_by_root(&graph, &hoisted);
    let importer_paths: Vec<String> = graph.importers.keys().cloned().collect();
    let packages = graph.packages.values();
    let packages = packages.filter(|pkg| is_shared(options.root_path_peers, &graph, pkg));
    let candidates = peer_candidates(packages, hoisting);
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
                let in_range = |version: &str| ranges.iter().all(|r| satisfies_peer(version, r));
                // Unless what the package has is in the root's range as well.
                let suits_root = || {
                    let held = pkg.dependencies.get(peer_name);
                    let held =
                        held.filter(|_| hoisting.is_pnpm() && !pkg.is_own_dependency(peer_name));
                    let held = held.and_then(|tail| graph.edge_target(peer_name, tail));
                    let held = held.and_then(|key| graph.packages.get(&key));
                    held.is_some_and(|held| {
                        in_range(&held.version)
                            && root_admits(
                                &graph,
                                options.root_path_peers,
                                peer_name,
                                &held.version,
                            )
                    })
                };
                let from_root = root_deps
                    .iter()
                    .filter(|dep| dep.name == *peer_name && hoisting != PeerHoisting::Placed)
                    .find_map(|dep| graph.packages.get(&dep.dep_path))
                    .filter(|root| {
                        hoisting.takes_root_first(false, in_range(&root.version)) && !suits_root()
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
                                        hoisting.is_pnpm_11() && satisfies_peer(&p.version, range)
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
            let names = hoisted.entry(importer_path.clone()).or_default();
            names.extend(additions.iter().map(|d| d.name.clone()));
            if let Some(deps) = graph.importers.get_mut(&importer_path) {
                deps.extend(additions);
                deps.sort_by(|a, b| a.name.cmp(&b.name));
            }
        }
    }
    (graph, hoisted)
}

/// The packages that can stand in for a missing peer, by the name they are installed under.
/// Behind an alias is another package than that name says. npm and Bun take it anyway, and
/// pnpm never does. In a tree that Yarn laid out a package loads whatever has the name, so
/// an alias counts there as long as nothing else does.
pub(crate) fn peer_candidates<'g>(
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
pub(crate) fn highest_version<'g>(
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

/// The range in which the workspace root asks for `name`, that of the catalog entry if it
/// names one. A folder of its own stands for the version that is there. pnpm hoists a peer in
/// that range, not only at the root's version (`getRootRange`).
fn root_range<'g>(
    graph: &'g LockfileGraph,
    rule: RootPathPeers,
    name: &str,
) -> Option<Cow<'g, str>> {
    let mut deps = graph.importers.get(".")?.iter();
    let dep = deps.find(|dep| dep.name == name)?;
    if let Some(own) = own_path_of(rule, graph, dep) {
        return own.range().map(|version| version.to_string().into());
    }
    let asked = dep.specifier.as_deref()?;
    let asked = match aube_util::pkg::catalog_name(asked) {
        Some(catalog) => &graph.catalogs.get(catalog)?.get(name)?.specifier,
        None => asked,
    };
    Some(peer_version_range(asked))
}

/// Whether the workspace root asks for `name` in a range that admits `version`.
fn root_admits(graph: &LockfileGraph, rule: RootPathPeers, name: &str, version: &str) -> bool {
    root_range(graph, rule, name).is_some_and(|range| version_satisfies(version, &range))
}

/// Temporarily promote the peers an importer's packages miss to the importer's
/// direct deps, from the versions the graph already holds. pnpm's `hoistPeers`,
/// `addResolvedPeerProviders` and `getHoistableOptionalPeers`, in pnpm's order:
/// required peers until none can be hoisted, then the providers of peers that
/// packages bound from a parent, then one round of optional ones. Every project sees what the
/// workspace root got.
///
/// This is why pnpm installs `my-bad@0.2.11(vite@7.3.7)` once where a provider on
/// only some paths would otherwise leave a bare copy beside the bound one: a
/// package that misses the peer binds it here too. The order decides the version:
/// with `@babel/core` 8 in the graph through `@angular/compiler-cli`, `styled-jsx`'s
/// optional `@babel/core` takes 7 if a package elsewhere requires `^7` with nothing
/// providing it, or binds 7 from a parent. Otherwise it takes the highest version
/// its range accepts. Nothing new is installed, since a peer with no version in the
/// graph stays missing. A version that is `recorded` for an optional peer of the same
/// project goes ahead of a higher one.
///
/// A peer is missing when the peer-context pass finds no provider on the package's
/// path, so that pass decides it. Each round can expose more: a hoisted provider's
/// own peers are visited for the first time from the importer. Every round hoists a
/// new name or ends the loop, so it ends.
///
/// An optional candidate whose own peers the importer provides at versions outside
/// their ranges is passed over (pnpm's `peersAcceptProvidedVersions`): hoisting it
/// would create a peer conflict the importer never asked for. [`CandidatePeers`] says
/// which peers count, `own_peers` among them. Where the workspace root depends on the peer
/// itself, its range bounds the candidates too, since pnpm 11.18. Additions are recorded
/// in `hoisted` for [`remove_auto_installed_peers`].
pub(crate) fn hoist_missing_peers(
    mut graph: LockfileGraph,
    hoisted: &mut AutoInstalledPeers,
    own_peers: &OwnPeers,
    recorded: Option<&RecordedPeers<'_>>,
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
    // The optional peers that each importer can hoist. It needn't as long as the lockfile has
    // one for whatever asks. pnpm gives a peer its version in the round that first misses it,
    // so a package that is hoisted later, or that the lockfile leads to, has no say in it.
    // Where [`PeerContextOptions::hoisted_ask_alone`], so is what a hoisted package
    // asks for.
    let mut found = FoundPeers::new();
    loop {
        let path = Binding::new(&graph, hoisted, &path_probe, None);
        let round = HoistingRound {
            graph: &graph,
            hoisted,
            own_peers,
            recorded,
            options,
        };
        let hoistable = |missing: MissingPeers, left_out: &FxHashSet<&str>, optional| {
            hoistable_peers(&round, missing, left_out, optional)
        };
        let missing = missing_peers(&path, false, options);
        let mut additions = found_before(&graph, &found, &missing);
        if additions.is_empty() {
            additions = hoistable(missing, &path.left_out(), false);
        }
        if additions.is_empty() && options.auto_install_peers {
            additions = parent_provided_peers(&graph, &path, options);
        }
        if additions.is_empty() {
            let bound = Binding::new(&graph, hoisted, &probe, None);
            let left_out = bound.left_out();
            let missing = missing_peers(&bound, true, options);
            if options.hoisting.is_pnpm() {
                let mut asked = missing_peers(&path, true, options);
                while !asked.is_empty() {
                    let mut hoisted = hoistable(asked, &left_out, true);
                    hoisted.retain(|importer, deps| {
                        let found = found.entry(importer.clone()).or_default();
                        deps.retain(|dep| !found.contains_key(&dep.name));
                        found.extend(deps.iter().map(|dep| (dep.name.clone(), dep.clone())));
                        !deps.is_empty()
                    });
                    if !options.hoisted_ask_alone {
                        break;
                    }
                    asked = asked_by(&graph, &hoisted, &found, options);
                }
                additions = found_before(&graph, &found, &missing);
            }
            let lent = lent_by_root(&graph, &found, &missing, options);
            if additions.is_empty() {
                additions = hoistable(missing, &left_out, true);
            }
            if additions.is_empty() {
                additions.extend(lent);
            }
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

/// Per importer and peer, what an earlier round of [`hoist_missing_peers`] can hoist.
type FoundPeers = BTreeMap<String, BTreeMap<String, DirectDep>>;

/// The optional peers that the `hoisted` packages of each importer and what is below them
/// ask for, unless a package above provides it or it is `found` already.
fn asked_by<'g>(
    graph: &'g LockfileGraph,
    hoisted: &BTreeMap<String, Vec<DirectDep>>,
    found: &FoundPeers,
    options: &PeerContextOptions,
) -> MissingPeers<'g> {
    let mut asked = MissingPeers::new();
    for (importer, deps) in hoisted {
        let Some((importer, direct)) = graph.importers.get_key_value(importer) else {
            continue;
        };
        // The packages there, without those that are only below one with the `provided` peer.
        let packages = |provided: Option<&str>| {
            let mut packages: Vec<&LockedPackage> = Vec::new();
            let mut seen: FxHashSet<String> = FxHashSet::default();
            let mut stack: Vec<String> = deps.iter().map(|dep| dep.dep_path.clone()).collect();
            while let Some(key) = stack.pop() {
                let Some(pkg) = graph.packages.get(&key) else {
                    continue;
                };
                if !seen.insert(key) {
                    continue;
                }
                packages.push(pkg);
                if provided.is_none_or(|peer| !pkg.is_own_dependency(peer)) {
                    let own = pkg.dependencies.iter();
                    let own = own.filter(|(name, _)| pkg.is_own_dependency(name));
                    stack.extend(own.filter_map(|(name, tail)| graph.edge_target(name, tail)));
                }
            }
            packages
        };
        let all = packages(None);
        let provided = all.iter().flat_map(|pkg| {
            let names = pkg.dependencies.keys().map(String::as_str);
            names.filter(move |name| pkg.is_own_dependency(name))
        });
        let provided: FxHashSet<&str> = provided.collect();
        let range_of = |pkg: &LockedPackage, peer: &str| {
            let meta = pkg.peer_dependencies_meta.get(peer);
            let is_asked = meta.is_some_and(|meta| meta.optional) && counts(pkg, peer, options);
            pkg.peer_dependencies
                .get(peer)
                .filter(|_| is_asked)
                .cloned()
        };
        let mut missing: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        let peers: BTreeSet<&String> = all
            .iter()
            .flat_map(|pkg| pkg.peer_dependencies.keys())
            .collect();
        for peer in peers {
            if direct.iter().any(|dep| dep.name == *peer) || found[importer].contains_key(peer) {
                continue;
            }
            let beside = provided
                .contains(peer.as_str())
                .then(|| packages(Some(peer)));
            let askers = beside.as_ref().unwrap_or(&all).iter();
            let ranges: BTreeSet<String> = askers.filter_map(|pkg| range_of(pkg, peer)).collect();
            if !ranges.is_empty() {
                missing.insert(peer.clone(), ranges);
            }
        }
        if !missing.is_empty() {
            asked.insert(importer, missing);
        }
    }
    asked
}

/// Those of `found` that are `missing` now, unless the importer has the peer already.
fn found_before(
    graph: &LockfileGraph,
    found: &FoundPeers,
    missing: &MissingPeers,
) -> BTreeMap<String, Vec<DirectDep>> {
    let mut additions = BTreeMap::new();
    for (importer, found) in found {
        let has = |peer: &str| graph.importers[importer].iter().any(|dep| dep.name == peer);
        let missing = &missing[importer.as_str()];
        let deps = found.values();
        let deps = deps.filter(|dep| missing.contains_key(&dep.name) && !has(&dep.name));
        let deps: Vec<_> = deps.cloned().collect();
        if !deps.is_empty() {
            additions.insert(importer.clone(), deps);
        }
    }
    additions
}

/// Those of the root's `found` that any project is `missing` now, unless the root has the peer
/// already. In pnpm every project sees what the root got for its own packages.
fn lent_by_root(
    graph: &LockfileGraph,
    found: &FoundPeers,
    missing: &MissingPeers,
    options: &PeerContextOptions,
) -> Option<(String, Vec<DirectDep>)> {
    let root = graph.importers.get(".");
    let root = root.filter(|_| options.resolve_from_workspace_root)?;
    let lent = found.get(".")?.values().filter(|dep| {
        missing
            .values()
            .any(|missing| missing.contains_key(&dep.name))
            && !root.iter().any(|it| it.name == dep.name)
    });
    let lent: Vec<_> = lent.cloned().collect();
    (!lent.is_empty()).then(|| (".".to_string(), lent))
}

struct HoistingRound<'a, 'g> {
    graph: &'a LockfileGraph,
    /// What the rounds before gave the importers.
    hoisted: &'a AutoInstalledPeers,
    own_peers: &'a OwnPeers,
    recorded: Option<&'a RecordedPeers<'g>>,
    options: &'a PeerContextOptions,
}

/// One round of [`hoist_missing_peers`]: what each importer can hoist of its `missing`
/// peers, which are `optional` or else required, from the packages of `graph` that aren't
/// [`left_out`](Binding::left_out).
fn hoistable_peers(
    round: &HoistingRound<'_, '_>,
    missing: MissingPeers,
    left_out: &FxHashSet<&str>,
    optional: bool,
) -> BTreeMap<String, Vec<DirectDep>> {
    let HoistingRound {
        graph,
        hoisted,
        own_peers,
        recorded,
        options,
    } = *round;
    let kept = graph
        .packages
        .iter()
        .filter(|(key, _)| !left_out.contains(key.as_str()));
    let kept = kept.map(|(_, pkg)| pkg);
    let kept = kept.filter(|pkg| is_shared(options.root_path_peers, graph, pkg));
    let providers = peer_candidates(kept, options.hoisting);
    let version_of = |d: &DirectDep| {
        let pkg = graph.packages.get(&d.dep_path)?;
        Some((d.name.clone(), pkg.version.clone()))
    };
    // For a candidate's own peers, what the root got for its packages counts as well.
    let of_root = graph.importers.get(".").into_iter().flatten();
    let root_versions: FxHashMap<String, String> = of_root.filter_map(version_of).collect();
    let root_deps = options.offered_by_root(graph, hoisted);
    let root_paths = own_paths(options.root_path_peers, graph);
    let root_paths: FxHashSet<&str> = root_paths
        .filter(|_| options.resolve_from_workspace_root)
        .collect();

    let mut additions: BTreeMap<String, Vec<DirectDep>> = BTreeMap::new();
    for (importer_path, missing) in missing {
        let direct_deps = graph.importers.get(importer_path);
        let mut provided = root_versions.clone();
        provided.extend(direct_deps.into_iter().flatten().filter_map(version_of));
        let recorded = recorded.filter(|it| optional && it.come_first() && !missing.is_empty());
        let recorded = recorded.map(|it| it.of_project_in(graph, importer_path));
        for (peer, ranges) in missing {
            let is_direct = || direct_deps.is_some_and(|deps| deps.iter().any(|d| d.name == peer));
            if ranges.is_empty() || is_direct() {
                continue;
            }
            let in_range = |version: &str| ranges.iter().all(|r| satisfies_peer(version, r));
            // The root's own copy of a git, tarball or folder dependency has no other version.
            let root = root_deps
                .iter()
                .find(|dep| dep.name == peer)
                .and_then(|dep| graph.packages.get(&dep.dep_path));
            let has_range = root.is_some_and(|root| root.local_source.is_none())
                || root_paths.contains(peer.as_str());
            let root_range = has_range.then(|| root_range(graph, options.root_path_peers, &peer));
            let root_range = root_range.flatten();
            let limit = root_range.as_deref().filter(|range| {
                optional
                    && options.hoisting == PeerHoisting::Pnpm11
                    && ranges.iter().all(|r| ranges_intersect(range, r))
            });
            let fits = |(name, range): (&String, &String)| {
                let version = provided.get(name);
                version.is_none_or(|version| satisfies_peer(version, range))
            };
            let accepted = |candidate: &LockedPackage| {
                let own = own_peers.get(&candidate.dep_path).into_iter().flatten();
                let mut own = own.map(|(name, (range, _))| (name, range));
                let mut needed = candidate.peer_dependencies.iter();
                in_range(&candidate.version)
                    && limit.is_none_or(|range| version_satisfies(&candidate.version, range))
                    && (!optional
                        || match options.candidate_peers {
                            CandidatePeers::Unchecked => true,
                            CandidatePeers::Needed => needed.all(fits),
                            CandidatePeers::Declared => needed.all(fits) && own.all(fits),
                        })
            };
            // The root's version is hoisted into the member like any other, so that it
            // is also what provides the member's optional peers of that name.
            let from_root = root.filter(|root| {
                let in_range = in_range(&root.version);
                limit.is_none() && options.hoisting.takes_root_first(optional, in_range)
            });
            // Of the rest, a copy that some package takes from git or a tarball is that
            // package's own, so it comes last.
            let bucket = providers.get(peer.as_str()).into_iter().flatten().copied();
            let highest = |suits: &dyn Fn(&LockedPackage) -> bool| {
                highest_version(bucket.clone(), |candidate| {
                    accepted(candidate) && suits(candidate)
                })
            };
            let recorded = recorded.as_ref().and_then(|it| it.get(peer.as_str()));
            let keeps = |candidate: &LockedPackage| {
                recorded.is_some_and(|it| it.contains(&*candidate.version_in_key()))
            };
            let provider = from_root
                .or_else(|| highest(&keeps))
                .or_else(|| highest(&|candidate| !is_fetched_by_url(candidate)))
                .or_else(|| highest(&|_| true));
            // pnpm hoists a version, not a copy, and one from the registry.
            let fetched =
                provider.filter(|it| options.hoisting.is_pnpm() && it.local_source.is_some());
            let fetched = fetched.and_then(|local| {
                highest(&|it| it.local_source.is_none() && it.version == local.version)
            });
            if let Some(provider) = fetched.or(provider) {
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
/// `path_only`, in their range, where nothing but the path provides a required peer. A package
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
            let pkg = copy.package();
            let peers = pkg.peer_dependencies.iter();
            for (peer, range) in peers.filter(|(peer, _)| counts(pkg, peer, options)) {
                let in_range =
                    |it: &&LockedPackage| satisfies_peer_or_its_release(&it.version, range);
                if let Some(provider) = copy.provider(peer).flatten().filter(in_range) {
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

/// The peers that the packages of each importer have no provider for, with the ranges
/// declared for each.
type MissingPeers<'g> = BTreeMap<&'g str, BTreeMap<String, BTreeSet<String>>>;

/// The `optional` or else required ones of the peers that nothing provides in `bound`. One
/// that doesn't [count](counts) has no range: its package takes what is hoisted for another.
fn missing_peers<'g>(
    bound: &Binding<'g>,
    optional: bool,
    options: &PeerContextOptions,
) -> MissingPeers<'g> {
    let of_importer = |copies: Vec<Reached>| {
        let mut missing: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        for copy in &copies {
            let pkg = copy.package();
            for (peer, range) in &pkg.peer_dependencies {
                let is_optional = pkg
                    .peer_dependencies_meta
                    .get(peer)
                    .is_some_and(|meta| meta.optional);
                if is_optional == optional && copy.provider(peer).is_none() {
                    let ranges = missing.entry(peer.clone()).or_default();
                    ranges.extend(counts(pkg, peer, options).then(|| range.clone()));
                }
            }
        }
        missing
    };
    let reached = bound.reached();
    reached
        .map(|(importer, copies)| (importer, of_importer(copies)))
        .collect()
}

/// Whether hoisting weighs the `peer` of `pkg`. One named only in `peerDependenciesMeta`
/// doesn't count under [`PeerHoisting::Pnpm10`].
fn counts(pkg: &LockedPackage, peer: &str, options: &PeerContextOptions) -> bool {
    options.hoisting != PeerHoisting::Pnpm10 || !pkg.meta_only_peers.contains(peer)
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
    /// What a path that the workspace's root depends on is to the other projects.
    pub root_path_peers: RootPathPeers,
    /// Whether a required peer that nothing provides is installed (`auto-install-peers`).
    pub auto_install_peers: bool,
    /// Whether an optional peer replaces the package's own dependency of that name even
    /// where nothing in scope provides it. See [`own::OwnDependency`].
    pub optional_peer_replaces_dependency: bool,
    /// Whether only the parent of a package replaces a dependency of its own by
    /// providing the peer, as with Yarn 2 and later.
    pub parent_replaces_dependency: bool,
    pub candidate_peers: CandidatePeers,
    /// Whether what a package that is hoisted for an optional peer asks for in turn is hoisted
    /// by its range alone, whatever the packages before it need.
    pub hoisted_ask_alone: bool,
}

impl Default for PeerContextOptions {
    fn default() -> Self {
        Self {
            dedupe_peer_dependents: true,
            dedupe_peers: false,
            resolve_from_workspace_root: true,
            peers_suffix_max_length: 1000,
            hoisting: PeerHoisting::Pnpm11,
            root_path_peers: RootPathPeers::Copy,
            auto_install_peers: true,
            optional_peer_replaces_dependency: false,
            parent_replaces_dependency: false,
            candidate_peers: CandidatePeers::default(),
            hoisted_ask_alone: false,
        }
    }
}

impl PeerContextOptions {
    fn rules(&self) -> bind::Rules {
        bind::Rules {
            resolve_from_workspace_root: self.resolve_from_workspace_root,
            path_only: false,
            hoisting: self.hoisting,
            root_path_peers: self.root_path_peers,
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
    apply_hoisted_peer_contexts(graph, &AutoInstalledPeers::new(), None, options, None)
}

/// [`apply_peer_contexts`] over a graph whose importers also hold `auto_installed`. What a
/// package has `recorded` for a peer can come before those ([`recorded::Pins`]). With
/// `copies`, a copy of a project gives way to a link where that comes to the same.
pub(crate) fn apply_hoisted_peer_contexts(
    mut canonical: LockfileGraph,
    auto_installed: &AutoInstalledPeers,
    recorded: Option<&RecordedPeers<'_>>,
    options: &PeerContextOptions,
    copies: Option<&ProjectCopies<'_>>,
) -> LockfileGraph {
    let pins = recorded.and_then(RecordedPeers::pins);
    let mut binding = Binding::new(&canonical, auto_installed, &options.rules(), pins);
    // npm's tree can have a version that no edge leads to. The graph keeps one copy's edges
    // per version, where another copy finds a dependency from where it sits, and a peer can
    // be bound to another version here than the one that npm installed for it.
    if !canonical.npm_tree.is_empty() || !canonical.kept_npm_copies.is_empty() {
        let unplaced = binding.unplaced();
        if !unplaced.is_empty() {
            let reached = canonical.reached_keys();
            binding.place_alone(unplaced.into_iter().filter(|key| reached.contains(*key)));
        }
    }
    let named = name::contextualize(binding.distinct(), &canonical, options, copies);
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
/// * For the same reason no `packageExtensions` repair is made, so the
///   written lockfile holds only the repairs its source recorded.
/// * Nothing is fetched. A peer that pnpm would take from the registry because only the
///   root has it, from a path ([`RootPathPeers`]), is left out of the lockfile.
/// * npm and Bun give a package its own dependency where Yarn 2 and later give it the parent's.
pub fn peer_pass_for_import(
    mut graph: LockfileGraph,
    kind: LockfileKind,
    target: LockfileKind,
    project_dir: &std::path::Path,
    lockfile_per_project: bool,
) -> LockfileGraph {
    if kind.records_peer_contexts() {
        return graph;
    }
    // npm links every project at the root, and what a project depends on is recorded below
    // its link too. There the root would provide the peers, for copies that nobody loads.
    for pkg in graph.packages.values_mut() {
        if let Some(LocalSource::Link(path)) = &pkg.local_source
            && path
                .to_str()
                .is_some_and(|path| graph.importers.contains_key(path))
        {
            pkg.dependencies.clear();
            pkg.optional_dependencies.clear();
        }
    }
    // No other format has npm's tree, so nothing is kept for it alone.
    graph.npm_tree.clear();
    graph.kept_npm_copies.clear();
    let options = PeerContextOptions {
        parent_replaces_dependency: kind == LockfileKind::YarnBerry
            && target.records_peer_contexts(),
        root_path_peers: aube_util::engine_context().root_path_peers,
        ..PeerContextOptions::default()
    };
    resolve_lockfile_peers(
        graph,
        project_dir,
        &options,
        lockfile_per_project,
        &[],
        |_| {},
    )
}

/// Give the packages of a graph read from npm's, Yarn's or Bun's lockfile the peers a
/// resolve gives them. Such a lockfile records each package as its manifest declares it,
/// so the peers `extensions` add on a resolve are added again here.
pub fn repair_lockfile_peers(graph: &mut LockfileGraph, extensions: &[PackageExtension]) {
    let by_name = crate::package_ext::extensions_by_name(extensions);
    for pkg in graph.packages.values_mut() {
        let extensions = by_name.get(pkg.registry_name()).into_iter().flatten();
        crate::package_ext::repair_locked_peers(pkg, extensions.copied());
    }
}

/// Resolve the peers of a graph read from a lockfile that records no peer
/// contexts, the way a fresh resolve does on its way out. `filter` drops what
/// isn't wanted: after the hoist, because bun keeps a peer nothing else depends
/// on reachable only through it, and before the rest, so that nothing dropped
/// can be what a peer resolves to.
///
/// With `lockfile_per_project` each project is alone in it: a package finds a peer
/// among those of its project, never in another one.
///
/// Its packages get their peers back first ([`repair_lockfile_peers`]).
pub fn resolve_lockfile_peers(
    mut graph: LockfileGraph,
    project_dir: &std::path::Path,
    options: &PeerContextOptions,
    lockfile_per_project: bool,
    extensions: &[PackageExtension],
    mut filter: impl FnMut(&mut LockfileGraph),
) -> LockfileGraph {
    repair_lockfile_peers(&mut graph, extensions);
    root_path::unlink_own_paths(options.root_path_peers, &mut graph);
    let options = &PeerContextOptions {
        hoisting: PeerHoisting::Placed,
        candidate_peers: CandidatePeers::Needed,
        ..*options
    };
    crate::package_ext::bind_repaired_peers(&mut graph, options.hoisting);
    let importer_member_links =
        crate::resolve::lockfile_member_links(&graph, project_dir, |_| true);
    let mut member_links = BTreeMap::new();
    let mut bind_peers = |mut graph: LockfileGraph| {
        let own_peers = take_own_peers(&mut graph, &AutoInstalledPeers::new(), options);
        let (mut graph, mut auto_installed) = hoist_auto_installed_peers(graph, options);
        filter(&mut graph);
        let mut graph = hoist_missing_peers(graph, &mut auto_installed, &own_peers, None, options);
        let links = crate::resolve::link_workspace_members(&mut graph, &importer_member_links);
        member_links.extend(links);
        let mut graph = apply_hoisted_peer_contexts(graph, &auto_installed, None, options, None);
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
    use aube_lockfile::PeerDepMeta;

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
                let out = resolve_lockfile_peers(graph, dir, &options, false, &[], |_| {});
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
