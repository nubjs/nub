//! Hoisted (`node-linker=hoisted`) layout.
//!
//! Unlike the isolated layout — which materializes every package under
//! a per-project `.aube/<dep_path>/` virtual store and builds Node's
//! module graph out of symlinks — the hoisted layout writes real
//! package directories straight into `node_modules/`, nesting
//! conflicting versions under the parent that requires them. This
//! matches npm / yarn-classic's flat tree and is what certain legacy
//! toolchains (React Native's Metro, some Jest plugins) require.
//!
//! Placement algorithm (npm-style, per importer):
//!
//! 1. Start with a `TreeNode` for the importer — its `node_modules`
//!    directory and an empty child map.
//! 2. BFS from the importer's direct deps. For each `(requester, name,
//!    dep_path)` pair, walk up from the requester looking for the
//!    shallowest ancestor whose `children[name]` is either absent or
//!    points at the same `dep_path`. That ancestor becomes the
//!    placement site.
//! 3. If a matching entry already exists at that ancestor, reuse it
//!    (dedupe). Otherwise create a new child node and enqueue every
//!    transitive dep of the placed package with the new node as
//!    requester.
//! 4. Conflicting versions naturally nest: when walking up from the
//!    requester we stop as soon as we find a different `dep_path`
//!    under the same name, so the conflict forces the new entry to
//!    live below the blocker (typically inside the requester's own
//!    `node_modules/`).
//! 5. A placement must also not step BETWEEN an already-resolved
//!    consumer and the copy it resolves to, which the `children` check
//!    alone cannot see: when a package is deduped onto an ancestor, no
//!    entry is written at the nodes in between, so a later placement of
//!    a rival version there would silently shadow it. Every node on the
//!    path from a requester up to its provider therefore records
//!    `resolved_above[name] = dep_path`, and that record blocks a
//!    different version from landing on the node (yarn's hoister calls
//!    the same set `usedDependencies`).
//!
//! The planner operates purely on dep_path strings — the same keys
//! aube-lockfile uses — so peer-context dep_paths like
//! `react-router@6(react@18)` are treated as distinct and won't
//! collapse onto a plain `react-router@6` placement. The side effect
//! is that peer-variant conflicts nest deeper in hoisted mode than in
//! isolated mode, which is the correct-but-slightly-inefficient
//! fallback.
//!
//! The planner output (`PlacementPlan`) is consumed by the
//! materializer in `link_hoisted_importer` and also surfaced to the
//! install driver via `HoistedPlacements` so bin linking and
//! dependency lifecycle scripts can locate a package's on-disk
//! directory without recomputing the tree.

use crate::pool::with_link_pool;
use crate::{Error, HoistingLimits, LinkStats, Linker};
use aube_lockfile::{DirectDep, LocalSource, LockedPackage, LockfileGraph};
use aube_store::PackageIndex;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::{Path, PathBuf};

/// Map from lockfile `dep_path` to the absolute on-disk directories
/// where that package ended up. Most entries have exactly one path;
/// packages whose name conflicts with a shallower version end up
/// duplicated across multiple parent `node_modules/` directories so
/// each gets its own on-disk copy.
#[derive(Debug, Default, Clone)]
pub struct HoistedPlacements {
    by_dep_path: BTreeMap<String, Vec<PathBuf>>,
}

impl HoistedPlacements {
    /// Restore an exact placement map recorded when the tree was linked.
    /// This avoids replaying the planner against a graph whose filtering or
    /// iteration order may differ from the materialized install.
    pub fn from_package_dirs(by_dep_path: BTreeMap<String, Vec<PathBuf>>) -> Self {
        Self { by_dep_path }
    }

    /// Recompute hoisted placement paths for an already-linked graph
    /// without touching disk. Used by commands like `aube rebuild`
    /// that need to find package directories after install, but must
    /// not relink node_modules. `modules_dir_name` must match the
    /// `modulesDir` setting the install used, or the computed paths
    /// won't match what's on disk.
    pub fn from_graph(
        root_dir: &Path,
        graph: &LockfileGraph,
        modules_dir_name: &str,
        hoisting_limits: HoistingLimits,
    ) -> Result<Self, Error> {
        let mut placements = Self::default();
        // Same seeds the installer derives, so the recomputed paths match
        // what `link_workspace_hoisted` put on disk (see
        // `workspace_importer_seeds`).
        let seeds = workspace_importer_seeds(root_dir, graph, modules_dir_name);

        let record = |plan: &PlacementPlan, placements: &mut Self| {
            for node in &plan.nodes {
                let Some(pkg_dir) = &node.pkg_dir else {
                    continue;
                };
                if pkg_dir.exists() {
                    for dep_path in node.dep_path.iter().chain(&node.more_dep_paths) {
                        placements.record(dep_path, pkg_dir.clone());
                    }
                }
            }
        };

        let importers: Vec<&str> = graph
            .importers
            .keys()
            .filter(|path| crate::is_physical_importer(path))
            .map(String::as_str)
            .collect();
        if let Some(plan) = plan_npm_tree(
            root_dir,
            modules_dir_name,
            hoisting_limits,
            graph,
            &importers,
        ) {
            record(&plan, &mut placements);
            return Ok(placements);
        }

        // Mirror the installer's dispatch: the default (`None`) hoists a
        // multi-importer workspace into ONE shared tree; every other case
        // plans per importer. Recomputing with the wrong planner would
        // return paths that don't exist on disk. No projects either: a tree
        // whose placements nothing recorded got its links to them after the plan.
        let projects = BTreeMap::new();
        if matches!(hoisting_limits, HoistingLimits::None) && seeds.len() > 1 {
            let plan = plan_workspace(&seeds, graph, &projects)?;
            record(&plan, &mut placements);
        } else {
            for (nm, deps) in &seeds {
                let plan = plan_importer(nm, deps, graph, hoisting_limits, &projects)?;
                record(&plan, &mut placements);
            }
        }
        Ok(placements)
    }

    /// Shallowest placement for `dep_path`, or `None` if the dep is
    /// not in the hoisted tree (e.g. filtered by `--prod` /
    /// `--no-optional`). Used by the install driver as the canonical
    /// location for bin linking and lifecycle-script cwds.
    pub fn package_dir(&self, dep_path: &str) -> Option<&Path> {
        self.by_dep_path
            .get(dep_path)
            .and_then(|v| v.first())
            .map(|p| p.as_path())
    }

    /// Every placement site for `dep_path`. When a name conflicts
    /// with a shallower version the same dep_path may appear at
    /// multiple depths; lifecycle scripts run once per site so each
    /// copy has its native-build artifacts in place.
    pub fn all_package_dirs(&self, dep_path: &str) -> &[PathBuf] {
        self.by_dep_path
            .get(dep_path)
            .map(|v| v.as_slice())
            .unwrap_or(&[])
    }

    /// Iterate `(dep_path, placement_path)` pairs in BTree order.
    /// Primarily used by the top-level installer when it wants to
    /// walk every placed copy (e.g. the stale-directory sweep or the
    /// lifecycle-script dispatcher).
    pub fn iter(&self) -> impl Iterator<Item = (&str, &Path)> {
        self.by_dep_path
            .iter()
            .flat_map(|(k, v)| v.iter().map(move |p| (k.as_str(), p.as_path())))
    }

    pub(crate) fn record(&mut self, dep_path: &str, path: PathBuf) {
        self.by_dep_path
            .entry(dep_path.to_string())
            .or_default()
            .push(path);
    }
}

/// The placements of a previous hoisted link that a new one may leave alone.
#[derive(Debug, Default, Clone)]
pub struct ReusableHoisted {
    /// The packages whose contents haven't changed since.
    unchanged: std::collections::HashSet<String>,
    /// Everything it placed, by directory.
    placed: BTreeMap<PathBuf, String>,
}

impl ReusableHoisted {
    pub fn new(
        unchanged: std::collections::HashSet<String>,
        placements: &HoistedPlacements,
    ) -> Self {
        let placed = placements
            .iter()
            .map(|(dep_path, dir)| (dir.to_path_buf(), dep_path.to_string()))
            .collect();
        Self { unchanged, placed }
    }

    fn contains(&self, dep_path: &str, pkg_dir: &Path) -> bool {
        self.unchanged.contains(dep_path)
            && self.placed.get(pkg_dir).is_some_and(|at| at == dep_path)
    }

    /// The names of the packages placed in `pkg_dir`'s own `node_modules`.
    fn children_of(&self, pkg_dir: &Path) -> impl Iterator<Item = String> {
        let nm = pkg_dir.join("node_modules");
        self.placed
            .range(nm.clone()..)
            .map(|(dir, _)| dir)
            .take_while({
                let nm = nm.clone();
                move |dir| dir.starts_with(&nm)
            })
            .filter_map(move |dir| {
                let name = dir.strip_prefix(&nm).ok()?.to_str()?.replace('\\', "/");
                let direct = match name.strip_prefix('@') {
                    Some(scoped) => scoped.matches('/').count() == 1,
                    None => !name.contains('/'),
                };
                direct.then_some(name)
            })
    }
}

/// One node in the placement tree. A node is either the importer
/// root (`pkg_dir == None`) or a placed package. `nm_dir` is the
/// `node_modules/` directory underneath this node where its children
/// live — for the importer that's `<importer>/node_modules`, for a
/// placed package it's `<parent.nm_dir>/<name>/node_modules`.
struct TreeNode {
    pkg_dir: Option<PathBuf>,
    nm_dir: PathBuf,
    parent: Option<usize>,
    children: BTreeMap<String, usize>,
    dep_path: Option<String>,
    /// The node above that holds this very package, for one that is a link to it.
    /// Two versions that depend on each other in turn (`a@1` on `b@1`, that on
    /// `a@2`, on `b@2`, on `a@1`) would nest forever; npm ends that the same way.
    copy_of: Option<usize>,
    /// Names this node — or something below it — resolves through an
    /// ANCESTOR's `node_modules/`, mapped to the `dep_path` they land on.
    /// Node's resolver walks up from the consumer, so a different version
    /// of such a name placed here would intercept that walk; `place`
    /// treats an entry as a hard blocker exactly like an occupied
    /// `children` slot. Nothing is recorded when the provider is the node
    /// itself: `children` already blocks that case.
    resolved_above: BTreeMap<String, String>,
    /// More packages the node serves besides `dep_path`, which share its
    /// directory: peer-context variants of one package npm's tree holds once
    /// ([`plan_npm_tree`]).
    more_dep_paths: Vec<String>,
    /// A link to this directory, where npm's tree holds one or an importer
    /// depends on a project: the node is a symlink at `pkg_dir` and places
    /// nothing below it.
    link: Option<PathBuf>,
}

/// Arena-backed placement tree.
///
/// A single plan can span a whole workspace: the arena root is the
/// workspace-root `node_modules`, and each additional physical importer
/// (a workspace member) is an *importer node* — a child of the root with
/// its own physical `nm_dir` (`<member>/node_modules`) and no `pkg_dir`
/// (it is an existing directory, never materialized). `importer_nodes`
/// lists the root plus every member node; the materializer sweeps and
/// tallies each importer's own `node_modules` from that list.
pub(crate) struct PlacementPlan {
    nodes: Vec<TreeNode>,
    root_idx: usize,
    importer_nodes: Vec<usize>,
}

struct PlaceOutcome {
    node_idx: usize,
    created: bool,
}

impl PlacementPlan {
    fn new(importer_nm: PathBuf) -> Self {
        let root = TreeNode {
            pkg_dir: None,
            nm_dir: importer_nm,
            parent: None,
            children: BTreeMap::new(),
            dep_path: None,
            copy_of: None,
            resolved_above: BTreeMap::new(),
            more_dep_paths: Vec::new(),
            link: None,
        };
        Self {
            nodes: vec![root],
            root_idx: 0,
            importer_nodes: vec![0],
        }
    }

    /// Add a workspace-member importer node whose `node_modules` is
    /// `nm_dir`. When `parent` is the root the node hangs off it, so a
    /// member dep's ancestor walk reaches root (and can hoist there); it is
    /// deliberately NOT inserted into `root.children`, being a synthetic
    /// node rather than a package placement, so it must not shadow a
    /// same-named package at root nor appear in the root's stale-entry
    /// sweep set. `parent: None` models an importer Node's ancestor lookup
    /// cannot reach the root from — a parent-relative member outside the
    /// workspace directory — which must therefore keep its own local tree.
    fn add_importer_node(&mut self, nm_dir: PathBuf, parent: Option<usize>) -> usize {
        let idx = self.nodes.len();
        self.nodes.push(TreeNode {
            pkg_dir: None,
            nm_dir,
            parent,
            children: BTreeMap::new(),
            dep_path: None,
            copy_of: None,
            resolved_above: BTreeMap::new(),
            more_dep_paths: Vec::new(),
            link: None,
        });
        self.importer_nodes.push(idx);
        idx
    }

    /// Give importer node `importer` a link to each of the `projects` it
    /// depends on that has no package in `graph`. Runs ahead of every
    /// placement, so a package with a project's name goes below what needs it,
    /// as it does where the lockfile has a `link:` package for the project.
    fn link_projects(
        &mut self,
        importer: usize,
        deps: &[DirectDep],
        graph: &LockfileGraph,
        projects: &BTreeMap<String, PathBuf>,
    ) -> Result<(), Error> {
        for dep in deps {
            let Some(project) = projects.get(&dep.name) else {
                continue;
            };
            if graph.packages.contains_key(&dep.dep_path) || self.has_link(importer, &dep.name) {
                continue;
            }
            crate::validate_package_link_name(&dep.name)?;
            let pkg_dir = self.nodes[importer].nm_dir.join(&dep.name);
            let idx = self.nodes.len();
            self.nodes.push(TreeNode {
                nm_dir: pkg_dir.join("node_modules"),
                pkg_dir: Some(pkg_dir),
                parent: Some(importer),
                children: BTreeMap::new(),
                dep_path: None,
                more_dep_paths: Vec::new(),
                copy_of: None,
                resolved_above: BTreeMap::new(),
                link: Some(project.clone()),
            });
            self.nodes[importer].children.insert(dep.name.clone(), idx);
        }
        Ok(())
    }

    /// Whether `name` is a link in the `node_modules` of node `idx`.
    fn has_link(&self, idx: usize, name: &str) -> bool {
        let child = self.nodes[idx].children.get(name);
        child.is_some_and(|&child| self.nodes[child].link.is_some())
    }

    /// Package names placed directly in importer node `idx`'s
    /// `node_modules/`. Drives the per-importer stale-entry sweep in
    /// `materialize_plan`.
    pub(crate) fn child_names_of(&self, idx: usize) -> impl Iterator<Item = &str> {
        self.nodes[idx].children.keys().map(|s| s.as_str())
    }

    /// Place `(name, dep_path)` under the ancestor chain rooted at
    /// `requester`. Returns the resulting node index and whether a
    /// fresh entry was created (so the caller knows whether to
    /// enqueue transitive deps).
    fn place(
        &mut self,
        requester: usize,
        floor: usize,
        name: &str,
        dep_path: &str,
    ) -> Result<PlaceOutcome, Error> {
        crate::validate_package_link_name(name)?;
        debug_assert!(is_ancestor_or_self(&self.nodes, floor, requester));
        // Reuse a matching package anywhere already visible through
        // Node's ancestor lookup, even if the hoist limit would
        // prevent placing a new package that high.
        let mut cursor = requester;
        loop {
            if let Some(&existing) = self.nodes[cursor].children.get(name) {
                if self.nodes[existing].dep_path.as_deref() == Some(dep_path) {
                    self.reserve_resolution_path(requester, cursor, name, dep_path);
                    return Ok(PlaceOutcome {
                        node_idx: existing,
                        created: false,
                    });
                }
                // A nearer same-name package blocks Node from
                // resolving to any matching package above it.
                break;
            }
            match self.nodes[cursor].parent {
                Some(p) => cursor = p,
                None => break,
            }
        }

        // Walk up from the requester looking for the shallowest
        // allowed ancestor that doesn't already host a different
        // version of `name`.
        let mut cursor = requester;
        let mut candidate = requester;
        loop {
            if self.nodes[cursor].children.contains_key(name)
                || self.nodes[cursor]
                    .resolved_above
                    .get(name)
                    .is_some_and(|resolved| resolved != dep_path)
            {
                // Conflict: must stay at or below `candidate`. The
                // `resolved_above` half covers the dedupe case that leaves no
                // `children` entry behind — a consumer at or below `cursor`
                // already resolves `name` past it to a shallower copy, so
                // seating a rival version here would shadow that copy.
                break;
            }
            candidate = cursor;
            if cursor == floor {
                break;
            }
            match self.nodes[cursor].parent {
                Some(p) => cursor = p,
                None => break,
            }
        }
        self.reserve_resolution_path(requester, candidate, name, dep_path);

        let parent_nm = self.nodes[candidate].nm_dir.clone();
        // Never displace an existing occupant of `candidate`'s slot: the
        // placement walk stops at the shallowest ancestor NOT already
        // hosting `name`, so `candidate.children[name]` must be vacant. A
        // violation means a different version was pre-seated in a slot the
        // requester also claims and can't nest below (the root importer's
        // own direct dep vs a preplaced member version) — a correctness bug,
        // not something to silently overwrite. `preferred_root_versions`
        // prevents it by giving the root importer's direct deps priority.
        debug_assert!(
            !self.nodes[candidate].children.contains_key(name),
            "place() would overwrite an occupied slot for {name} at node {candidate}"
        );
        let pkg_dir = parent_nm.join(name);
        let nm_dir = pkg_dir.join("node_modules");
        let new_idx = self.nodes.len();
        let copy_of = std::iter::successors(Some(candidate), |&idx| self.nodes[idx].parent)
            .find(|&idx| self.nodes[idx].dep_path.as_deref() == Some(dep_path));
        self.nodes.push(TreeNode {
            pkg_dir: Some(pkg_dir),
            nm_dir,
            parent: Some(candidate),
            children: BTreeMap::new(),
            dep_path: Some(dep_path.to_string()),
            copy_of,
            resolved_above: BTreeMap::new(),
            more_dep_paths: Vec::new(),
            link: None,
        });
        self.nodes[candidate]
            .children
            .insert(name.to_string(), new_idx);
        Ok(PlaceOutcome {
            node_idx: new_idx,
            // What it depends on is placed around the copy it leads to.
            created: copy_of.is_none(),
        })
    }

    /// Record, on every node from `requester` up to but excluding
    /// `provider`, that `name` resolves past it to `dep_path`. Those nodes
    /// hold no `children` entry for `name`, so this is the only trace of the
    /// resolution and the only thing that stops a later `place` from seating
    /// a rival version in the middle of the walk. No-op when the provider is
    /// the requester itself.
    fn reserve_resolution_path(
        &mut self,
        requester: usize,
        provider: usize,
        name: &str,
        dep_path: &str,
    ) {
        let mut cursor = requester;
        while cursor != provider {
            self.nodes[cursor]
                .resolved_above
                .insert(name.to_string(), dep_path.to_string());
            match self.nodes[cursor].parent {
                Some(p) => cursor = p,
                None => break,
            }
        }
    }

    /// Pre-claim the root `node_modules/` slot for `name` with `dep_path`,
    /// returning the node index, or `None` where the root has a link to a
    /// project of that name. Seats the most-referenced version of a
    /// multi-version name at root before the BFS so it wins the slot
    /// deterministically instead of by arrival order.
    fn preplace_root_child(&mut self, name: &str, dep_path: &str) -> Option<usize> {
        if self.nodes[self.root_idx].children.contains_key(name) {
            return None;
        }
        let parent_nm = self.nodes[self.root_idx].nm_dir.clone();
        let pkg_dir = parent_nm.join(name);
        let nm_dir = pkg_dir.join("node_modules");
        let new_idx = self.nodes.len();
        self.nodes.push(TreeNode {
            pkg_dir: Some(pkg_dir),
            nm_dir,
            parent: Some(self.root_idx),
            children: BTreeMap::new(),
            dep_path: Some(dep_path.to_string()),
            copy_of: None,
            resolved_above: BTreeMap::new(),
            more_dep_paths: Vec::new(),
            link: None,
        });
        self.nodes[self.root_idx]
            .children
            .insert(name.to_string(), new_idx);
        Some(new_idx)
    }
}

fn is_ancestor_or_self(nodes: &[TreeNode], ancestor: usize, mut node: usize) -> bool {
    loop {
        if node == ancestor {
            return true;
        }
        let Some(parent) = nodes[node].parent else {
            return false;
        };
        node = parent;
    }
}

/// In full-hoist mode (`HoistingLimits::None`/`Workspaces`), the root slot
/// for a package name is claimed by whichever version the BFS reaches first.
/// When a name has multiple versions in the graph, an arbitrary arrival-order
/// winner forces every other version to nest under each of ITS consumers — so
/// a low-use version winning root duplicates the widely-used version across
/// dozens of `node_modules/` (the legacy npm-v1-lock blowup: babel-runtime@6.26.0
/// — used once — takes root, and babel-runtime@6.23.0, used by ~40 packages,
/// nests 40 times, each copy dragging its own transitive closure). npm /
/// yarn-classic avoid this by hoisting the MOST-REFERENCED version. Return,
/// for each name with MORE THAN ONE version reachable from the importer, the
/// dep_path with the most consumer edges (direct deps weighted so they always
/// own their name's slot; ties broken by dep_path for determinism).
/// Single-version names are omitted — the plain BFS already hoists them right.
///
/// Two priority tiers of direct edge:
/// - `root_direct` — the ROOT importer's own direct deps. The root package
///   resolves these from the top-level `node_modules`, so its declared
///   version MUST own the root slot; a member's differing version of the
///   same name nests under the member (npm/pnpm/yarn-nm guarantee). These
///   outrank everything.
/// - `other_direct` — every non-root importer's direct deps. They own a
///   name's root slot only when root does not itself declare that name; a
///   plurality/lexical contest picks the winner among them.
///
/// For a single importer, all its direct deps are `root_direct` and
/// `other_direct` is empty.
fn preferred_root_versions<'a>(
    root_direct: &[DirectDep],
    other_direct: impl IntoIterator<Item = &'a DirectDep>,
    graph: &LockfileGraph,
) -> Vec<(String, String)> {
    // name -> dep_path -> consumer-edge count over the reachable graph.
    let mut counts: BTreeMap<String, BTreeMap<String, u64>> = BTreeMap::new();
    let mut seen: BTreeSet<String> = BTreeSet::new();
    let mut queue: VecDeque<String> = VecDeque::new();

    // Weight tiers so the argmax respects priority: a ROOT direct edge beats
    // any number of member direct edges, which beat any number of transitive
    // consumers. `1<<60` dominates `member_count * (1<<40)` for any realistic
    // workspace (>1e6 members before it could be caught), and neither tier
    // can overflow u64 when summed.
    const ROOT_DIRECT_WEIGHT: u64 = 1 << 60;
    const DIRECT_WEIGHT: u64 = 1 << 40;
    let seed_direct = |dep: &DirectDep,
                       weight: u64,
                       counts: &mut BTreeMap<String, BTreeMap<String, u64>>,
                       seen: &mut BTreeSet<String>,
                       queue: &mut VecDeque<String>| {
        if !graph.packages.contains_key(&dep.dep_path) {
            return;
        }
        *counts
            .entry(dep.name.clone())
            .or_default()
            .entry(dep.dep_path.clone())
            .or_default() += weight;
        if seen.insert(dep.dep_path.clone()) {
            queue.push_back(dep.dep_path.clone());
        }
    };
    for dep in root_direct {
        seed_direct(dep, ROOT_DIRECT_WEIGHT, &mut counts, &mut seen, &mut queue);
    }
    for dep in other_direct {
        seed_direct(dep, DIRECT_WEIGHT, &mut counts, &mut seen, &mut queue);
    }
    while let Some(dep_path) = queue.pop_front() {
        let Some(pkg) = graph.packages.get(&dep_path) else {
            continue;
        };
        // `link:` targets own their own node_modules; their edges don't
        // materialize into this importer's hoisted tree.
        if matches!(pkg.local_source.as_ref(), Some(LocalSource::Link(_))) {
            continue;
        }
        for (dep_name, dep_tail) in &pkg.dependencies {
            // Resolve the edge to its graph key across ALL reader conventions:
            // the yarn readers store the VALUE as the full dep_path
            // (`is-plain-obj@4.1.0`), npm/pnpm as the tail, git/tarball as the
            // resolved URL. The former inline `name@tail` guess doubled the name
            // for the yarn convention (`is-plain-obj@is-plain-obj@4.1.0`) and
            // silently dropped the whole subtree — cal.com's missing execa
            // closure. `resolve_dep_edge` is the shared 3-convention resolver the
            // resolver/install walkers already use.
            let Some(child) = aube_lockfile::resolve_dep_edge(dep_name, dep_tail, |k| {
                graph.packages.contains_key(k)
            }) else {
                continue;
            };
            *counts
                .entry(dep_name.clone())
                .or_default()
                .entry(child.clone())
                .or_default() += 1;
            if seen.insert(child.clone()) {
                queue.push_back(child);
            }
        }
    }

    counts
        .into_iter()
        .filter(|(_, versions)| versions.len() > 1)
        .filter_map(|(name, versions)| {
            versions
                .into_iter()
                .max_by(|a, b| a.1.cmp(&b.1).then_with(|| a.0.cmp(&b.0)))
                .map(|(dep_path, _)| (name, dep_path))
        })
        .collect()
}

/// Enqueue every registry-resolvable transitive edge of `pkg` for
/// placement under `node_idx` with `child_floor`. `link:` packages own
/// their own `node_modules` (Node resolves through the live target), so
/// their edges are skipped rather than materialized into the tree.
fn enqueue_transitives(
    queue: &mut VecDeque<(usize, usize, String, String)>,
    node_idx: usize,
    child_floor: usize,
    pkg: &LockedPackage,
    graph: &LockfileGraph,
) {
    if matches!(pkg.local_source.as_ref(), Some(LocalSource::Link(_))) {
        return;
    }
    for (dep_name, dep_tail) in &pkg.dependencies {
        // 3-convention edge resolution: the yarn readers store the VALUE as
        // the full dep_path (`is-plain-obj@4.1.0`), npm/pnpm the bare tail,
        // git/tarball the resolved URL. A convention mismatch here silently
        // drops the dep's whole subtree, so route through the shared resolver.
        let Some(child_dep_path) =
            aube_lockfile::resolve_dep_edge(dep_name, dep_tail, |k| graph.packages.contains_key(k))
        else {
            continue;
        };
        queue.push_back((node_idx, child_floor, dep_name.clone(), child_dep_path));
    }
}

/// Seat the most-referenced version of every multi-version name at the
/// plan root up front and enqueue its transitives, so the majority
/// version wins the slot and only minority versions nest. Without this
/// the BFS arrival-order winner can be a low-use version, exploding the
/// widely-used one into dozens of nested copies (see
/// `preferred_root_versions`). No-op when nothing conflicts. `root_direct`
/// and `other_direct` carry the two priority tiers documented on
/// `preferred_root_versions`.
fn preplace_root_winners<'a>(
    plan: &mut PlacementPlan,
    queue: &mut VecDeque<(usize, usize, String, String)>,
    root_direct: &[DirectDep],
    other_direct: impl IntoIterator<Item = &'a DirectDep>,
    graph: &LockfileGraph,
) {
    let root_idx = plan.root_idx;
    for (name, dep_path) in preferred_root_versions(root_direct, other_direct, graph) {
        let Some(node_idx) = plan.preplace_root_child(&name, &dep_path) else {
            continue;
        };
        let Some(pkg) = graph.packages.get(&dep_path) else {
            continue;
        };
        enqueue_transitives(queue, node_idx, root_idx, pkg, graph);
    }
}

/// Build a placement plan for a single importer. `projects` are the
/// workspace's, by name.
pub(crate) fn plan_importer(
    importer_nm: &Path,
    root_deps: &[DirectDep],
    graph: &LockfileGraph,
    hoisting_limits: HoistingLimits,
    projects: &BTreeMap<String, PathBuf>,
) -> Result<PlacementPlan, Error> {
    let mut plan = PlacementPlan::new(importer_nm.to_path_buf());
    let mut queue: VecDeque<(usize, usize, String, String)> = VecDeque::new();
    plan.link_projects(plan.root_idx, root_deps, graph, projects)?;

    if matches!(
        hoisting_limits,
        HoistingLimits::None | HoistingLimits::Workspaces
    ) {
        // Single importer: all its direct deps own their own root slot.
        preplace_root_winners(&mut plan, &mut queue, root_deps, std::iter::empty(), graph);
    }

    // Seed the queue with the importer's direct deps in declaration
    // order. BFS makes shallower deps win placement ties over
    // deeper ones, which matches npm's first-writer-wins policy.
    for dep in root_deps {
        if !graph.packages.contains_key(&dep.dep_path) || plan.has_link(plan.root_idx, &dep.name) {
            continue;
        }
        queue.push_back((
            plan.root_idx,
            plan.root_idx,
            dep.name.clone(),
            dep.dep_path.clone(),
        ));
    }

    while let Some((requester, floor, name, dep_path)) = queue.pop_front() {
        let outcome = plan.place(requester, floor, &name, &dep_path)?;
        if !outcome.created {
            continue;
        }
        let Some(pkg) = graph.packages.get(&dep_path) else {
            continue;
        };
        let child_floor = match hoisting_limits {
            HoistingLimits::None | HoistingLimits::Workspaces => plan.root_idx,
            HoistingLimits::Dependencies => outcome.node_idx,
        };
        enqueue_transitives(&mut queue, outcome.node_idx, child_floor, pkg, graph);
    }

    Ok(plan)
}

/// Build ONE placement plan spanning an entire workspace, matching real
/// pnpm's `nodeLinker=hoisted` default (`hoistingLimits=none`): every
/// importer's dependencies compete for a single shared tree rooted at the
/// workspace-root `node_modules`, so a dependency shared across members
/// materializes ONCE at the root and only version conflicts nest under
/// the importer that needs them.
///
/// `importers` is `(node_modules_dir, direct_deps)` per physical
/// importer, ROOT FIRST. The root becomes the arena root; each member
/// becomes an importer node (see [`PlacementPlan::add_importer_node`])
/// whose deps are seeded with `floor = root`, so they hoist to the root
/// unless blocked by a nearer different-version placement. A dep that
/// resolves to one of the `projects`, by name, can have no package in
/// `graph.packages`: it is a link in the importer's own `node_modules`.
pub(crate) fn plan_workspace(
    importers: &[(PathBuf, Vec<DirectDep>)],
    graph: &LockfileGraph,
    projects: &BTreeMap<String, PathBuf>,
) -> Result<PlacementPlan, Error> {
    let (root_nm, root_deps) = importers
        .first()
        .expect("plan_workspace requires at least the root importer");
    let mut plan = PlacementPlan::new(root_nm.clone());
    let mut queue: VecDeque<(usize, usize, String, String)> = VecDeque::new();

    // A member whose directory does not sit under the workspace root is
    // outside Node's ancestor walk from its own `node_modules`, so nothing
    // hoisted to the shared root is resolvable from it. `pnpm-workspace.yaml`
    // reaches those through a `../**` pattern. Such a member gets no root
    // parent and keeps a local tree; it also may not vote on, or claim, a
    // root slot it cannot read.
    let workspace_root = root_nm.parent().unwrap_or(root_nm);
    let root_reachable = |nm_dir: &Path| {
        nm_dir
            .parent()
            .is_some_and(|importer_dir| importer_dir.starts_with(workspace_root))
    };

    // (importer node index, its direct deps, root-reachable) — root plus
    // every member.
    let mut seeds: Vec<(usize, &[DirectDep], bool)> = Vec::with_capacity(importers.len());
    seeds.push((plan.root_idx, root_deps.as_slice(), true));
    for (nm_dir, deps) in &importers[1..] {
        let reachable = root_reachable(nm_dir);
        let idx = plan.add_importer_node(nm_dir.clone(), reachable.then_some(plan.root_idx));
        seeds.push((idx, deps.as_slice(), reachable));
    }
    for (importer_idx, deps, _) in &seeds {
        plan.link_projects(*importer_idx, deps, graph, projects)?;
    }

    // Deterministic root winner. The root importer's OWN direct deps own
    // their root slot unconditionally (a member's differing version nests
    // under the member); members' direct deps only win a name root doesn't
    // declare. Then seed each importer's direct deps under its own node with
    // `floor = root` so shared deps hoist to the single shared root.
    let member_direct = seeds
        .iter()
        .skip(1)
        .filter(|(_, _, reachable)| *reachable)
        .flat_map(|(_, deps, _)| deps.iter());
    preplace_root_winners(&mut plan, &mut queue, root_deps, member_direct, graph);

    for (importer_idx, deps, reachable) in &seeds {
        for dep in *deps {
            let Some(pkg) = graph.packages.get(&dep.dep_path) else {
                continue;
            };
            if plan.has_link(*importer_idx, &dep.name) {
                continue;
            }
            // A `link:` workspace sibling stays in the requiring member's
            // own `node_modules` (its target owns its deps; Node resolves
            // through the live symlink), matching pnpm's layout — do NOT hoist
            // it to the shared root. A registry dep gets `floor = root` so it
            // hoists workspace-wide.
            let floor =
                if !*reachable || matches!(pkg.local_source.as_ref(), Some(LocalSource::Link(_))) {
                    *importer_idx
                } else {
                    plan.root_idx
                };
            queue.push_back((*importer_idx, floor, dep.name.clone(), dep.dep_path.clone()));
        }
    }

    while let Some((requester, floor, name, dep_path)) = queue.pop_front() {
        let outcome = plan.place(requester, floor, &name, &dep_path)?;
        if !outcome.created {
            continue;
        }
        let Some(pkg) = graph.packages.get(&dep_path) else {
            continue;
        };
        // Propagate the floor rather than pinning it to the root: for every
        // root-reachable seed it already IS the root, and for a member outside
        // the workspace directory it keeps the whole subtree inside that
        // member's local tree (its nodes have no ancestor path to the root).
        enqueue_transitives(&mut queue, outcome.node_idx, floor, pkg, graph);
    }

    Ok(plan)
}

/// The plan that installs npm's tree for an npm project, in place of the
/// planners above: every package and link where npm's lockfile, or the
/// writer's placement on a fresh resolve, puts it
/// ([`aube_lockfile::npm::install_tree`]). Node resolves each import from
/// where the importer sits, so a layout planned apart from npm's can serve a
/// consumer a nearer copy than the one its edge names; one placement for
/// packages and links alike cannot. `importers` are the importer paths being
/// installed (`.` for the root).
///
/// `None` leaves the caller to plan: a graph with no npm tree, a hoisting
/// limit npm has no counterpart for, a modules directory npm's paths do not
/// name, or a tree whose entries do not nest under the importers installed.
pub(crate) fn plan_npm_tree(
    root_dir: &Path,
    modules_dir_name: &str,
    hoisting_limits: HoistingLimits,
    graph: &LockfileGraph,
    importers: &[&str],
) -> Option<PlacementPlan> {
    if !matches!(hoisting_limits, HoistingLimits::None) || modules_dir_name != "node_modules" {
        return None;
    }
    let slots = aube_lockfile::npm::install_tree(graph, importers.iter().copied())?;
    let mut plan = PlacementPlan::new(root_dir.join(modules_dir_name));
    // Each importer and each entry placed so far, by npm's path for it.
    let mut at: BTreeMap<String, usize> = BTreeMap::new();
    at.insert(String::new(), plan.root_idx);
    for importer in importers.iter().filter(|importer| **importer != ".") {
        let dir = aube_util::path::normalize_lexical(&root_dir.join(importer));
        let idx = plan.add_importer_node(dir.join(modules_dir_name), Some(plan.root_idx));
        at.insert((*importer).to_string(), idx);
    }
    // Shallowest first, which puts a directory before what it holds and
    // makes the first placement recorded for a package its shallowest.
    let mut slots: Vec<_> = slots.into_iter().collect();
    slots.sort_by_cached_key(|(path, _)| (path.matches("node_modules/").count(), path.clone()));
    for (path, slot) in slots {
        let (parent, name) = match path.rsplit_once("/node_modules/") {
            Some(split) => split,
            None => ("", path.strip_prefix("node_modules/")?),
        };
        let parent = *at.get(parent)?;
        if plan.nodes[parent].link.is_some() || crate::validate_package_link_name(name).is_err() {
            return None;
        }
        let pkg_dir = plan.nodes[parent].nm_dir.join(name);
        let mut dep_paths = slot.dep_paths.into_iter();
        let idx = plan.nodes.len();
        plan.nodes.push(TreeNode {
            nm_dir: pkg_dir.join("node_modules"),
            pkg_dir: Some(pkg_dir),
            parent: Some(parent),
            children: BTreeMap::new(),
            dep_path: dep_paths.next(),
            copy_of: None,
            resolved_above: BTreeMap::new(),
            more_dep_paths: dep_paths.collect(),
            link: slot
                .link
                .map(|target| aube_util::path::normalize_lexical(&root_dir.join(target))),
        });
        plan.nodes[parent].children.insert(name.to_string(), idx);
        at.insert(path, idx);
    }
    Some(plan)
}

/// Physical importers as `(node_modules_dir, direct_deps)` in the
/// canonical order [`plan_workspace`] expects — ROOT first, then the
/// remaining physical importers in `graph.importers` (BTreeMap) order.
///
/// Both the installer ([`link_hoisted_importer`]'s workspace caller) and
/// the on-disk recompute ([`HoistedPlacements::from_graph`]) derive the
/// workspace plan from THIS, so they agree on the tree deterministically.
/// Deps are passed raw: the planners place no package for one absent from
/// `graph.packages` (a workspace sibling, a dev-stripped dep), so no
/// pre-filter is needed here.
pub(crate) fn workspace_importer_seeds(
    root_dir: &Path,
    graph: &LockfileGraph,
    modules_dir_name: &str,
) -> Vec<(PathBuf, Vec<DirectDep>)> {
    let importer_nm = |importer_path: &str| -> PathBuf {
        if importer_path == "." {
            root_dir.join(modules_dir_name)
        } else {
            // Collapse `..` lexically so a parent-relative importer key
            // (`../sibling`, when `pnpm-workspace.yaml#packages` uses
            // `../**`) recomputes the same on-disk dir the linker writes.
            aube_util::path::normalize_lexical(&root_dir.join(importer_path).join(modules_dir_name))
        }
    };
    let physical: Vec<(&String, &Vec<DirectDep>)> = graph
        .importers
        .iter()
        .filter(|(p, _)| crate::is_physical_importer(p))
        .collect();
    // The workspace root (`.`) must be an importer: `plan_workspace` treats
    // the first seed as the arena root, so its absence would silently root
    // the whole shared tree under a member's node_modules. The root package
    // is always an importer in every install path today.
    debug_assert!(
        physical.iter().any(|(p, _)| p.as_str() == "."),
        "workspace_importer_seeds: no '.' importer to anchor the shared tree"
    );
    let mut seeds: Vec<(PathBuf, Vec<DirectDep>)> = Vec::with_capacity(physical.len());
    // Root first: it becomes the arena root in `plan_workspace`.
    if let Some((_, deps)) = physical.iter().find(|(p, _)| p.as_str() == ".") {
        seeds.push((importer_nm("."), (*deps).clone()));
    }
    for (path, deps) in &physical {
        if path.as_str() != "." {
            seeds.push((importer_nm(path), (*deps).clone()));
        }
    }
    seeds
}

/// Materialize a planned tree onto disk for a single importer.
///
/// Called by `Linker::link_all` and `Linker::link_workspace` when the
/// linker is configured with `NodeLinker::Hoisted`. The importer's
/// existing `node_modules/` is swept of any top-level entries the
/// plan doesn't claim (direct deps from a previous install may have
/// changed); placed packages are then materialized in two passes —
/// local (`file:`/`link:`) first, then registry packages via the
/// standard reflink/hardlink/copy file-linker.
///
/// Every placed package is recorded in `placements` so the install
/// driver can later resolve `dep_path -> on-disk dir` for bin
/// linking and lifecycle scripts without recomputing the plan.
pub(crate) struct HoistedImporterDirs<'a> {
    pub(crate) root: &'a Path,
    pub(crate) importer: &'a Path,
    /// The workspace's projects, by name.
    pub(crate) projects: &'a BTreeMap<String, PathBuf>,
}

/// What one placement node contributed to the importer-wide totals.
/// Returned by the parallel per-node materializer so the serial caller
/// can fold stats and placement sites in deterministic node order —
/// `placements` is a single `(dep_path, pkg_dir)` for a materialized or
/// `link:` node, empty only on the can't-happen skip paths.
struct NodeOutcome {
    stats: LinkStats,
    placement: Option<(String, PathBuf)>,
    /// Whether the directory was left alone rather than filled.
    reused: bool,
}

/// Materialize ONE placement node onto disk. Pure per-node work — it
/// writes only inside `pkg_dir` (or the symlink at `pkg_dir` for a
/// `link:` dep), so nodes at the same placement depth run concurrently
/// without touching each other's directories. Destructive ordering
/// across depths (a parent that ships a bundled `node_modules/<dep>` is
/// wiped + replaced by the deeper real placement) is the caller's
/// responsibility, enforced by a barrier between depth levels.
#[allow(clippy::too_many_arguments)]
fn materialize_hoisted_node(
    linker: &Linker,
    dep_path: &str,
    pkg_dir: PathBuf,
    children: &BTreeMap<String, usize>,
    copy_of: Option<&Path>,
    parent_reused: bool,
    pkg: &LockedPackage,
    package_indices: &BTreeMap<String, PackageIndex>,
    root_dir: &Path,
) -> Result<NodeOutcome, Error> {
    let mut stats = LinkStats::default();

    // `link:` dep: symlink the package dir straight at the target.
    // `link:` packages were excluded from the dependency plan (their
    // target owns its deps); `portal:` stays on the materialized path.
    // Counting toward `top_level_linked` is the caller's job (it adds
    // the root's child count once), so no stat bump here. A package that is
    // above already is a link to there.
    let abs_target = match (copy_of, pkg.local_source.as_ref()) {
        (Some(above), _) => Some(above.to_path_buf()),
        (None, Some(LocalSource::Link(rel))) => Some(root_dir.join(rel)),
        _ => None,
    };
    if let Some(abs_target) = abs_target {
        if let Some(parent) = pkg_dir.parent() {
            crate::mkdirp(parent)?;
        }
        crate::try_remove_entry(&pkg_dir);
        crate::sys::link_folder(&pkg.name, &abs_target, &pkg_dir)?;
        return Ok(NodeOutcome {
            stats,
            placement: Some((dep_path.to_string(), pkg_dir)),
            reused: true,
        });
    }

    // Reuse an intact placement instead of wiping and refilling it.
    //
    // The wipe below is unconditional today, so every relink destroys and
    // restores each package — including packages nothing touched. That is
    // what deletes postinstall build output (`build/Release/*.node`, a
    // downloaded binary), because the refill restores the published tarball
    // and nothing else. npm and pnpm — including pnpm's own hoisted layout —
    // leave an unchanged package directory alone, and this brings the hoisted
    // linker in line.
    //
    // `reusable` is the caller's vouch, and it is deliberately NOT derived
    // from what is on disk: the install driver only vouches for a package
    // whose content fingerprint is unchanged AND whose tree was left intact
    // by a link that ran to completion. Disk shape alone cannot tell a
    // complete directory from one an interrupted install abandoned halfway.
    //
    // It also has to be in the SAME place, under a parent left alone too: a
    // conflicting version can have held this slot, and a parent's refill puts
    // back the copy it bundles. And everything nested in it has to still
    // belong there, or it would shadow what this package resolves now. It is
    // never a link: older versions put one to a project of its name in its place.
    if parent_reused
        && linker.reusable_hoisted.contains(dep_path, &pkg_dir)
        && linker
            .reusable_hoisted
            .children_of(&pkg_dir)
            .all(|name| children.contains_key(&name))
        && !pkg_dir.is_symlink()
        && pkg_dir.join("package.json").is_file()
    {
        stats.packages_cached += 1;
        return Ok(NodeOutcome {
            stats,
            placement: Some((dep_path.to_string(), pkg_dir)),
            reused: true,
        });
    }

    // Registry (or `file:`) package — needs a PackageIndex to find the
    // store-backed file set. `package_indices` is sparse on warm
    // installs, so lazy-load from the store on miss. `registry_name()`
    // is the lookup key for npm-aliased packages, and integrity is part
    // of the cache key so a same-name dep from a different source can't
    // pick up a registry entry's file list.
    let owned_index;
    let index = match package_indices.get(dep_path) {
        Some(i) => i,
        None => {
            owned_index = linker
                .store
                .load_index(
                    pkg.registry_name(),
                    &pkg.version,
                    linker.index_read_key(pkg),
                )
                .ok_or_else(|| Error::MissingPackageIndex(dep_path.to_string()))?;
            &owned_index
        }
    };

    // Wipe any previous contents (a version change, or a bundled copy
    // a shallower package shipped at this path) so stale files don't
    // survive. Must precede the clone: `clonefile(2)` requires its
    // destination not pre-exist, and the per-file fallback wants a clean
    // dir too.
    crate::try_remove_entry(&pkg_dir);

    // Whole-dir `clonefile(2)` fast path (macOS+APFS, same volume) —
    // the identical primitive the isolated linker uses. The hoisted
    // per-file fill is bound by APFS serializing file creation, so
    // parallelizing it barely moves the needle on macOS; cloning the
    // package's extracted-tree tier in ONE syscall replaces the entire
    // per-file loop and is what makes this layout fast. The tree holds
    // exactly the package's own files (no transitive symlinks — hoisted
    // nests real dirs instead), so the clone reproduces the per-file
    // result byte-for-byte, +x bits included. Any miss (tier unbuilt,
    // non-APFS, cross-volume, non-macOS, or a clone error) returns false
    // and falls through to the unchanged per-file path below.
    let tree_coordinate = linker.virtual_store_subdir(dep_path);
    let pkg_nm_parent = pkg_dir.parent().unwrap_or(&pkg_dir).to_path_buf();
    let used_clonedir = linker.try_clonedir_fill(
        &pkg_dir,
        &pkg_nm_parent,
        &tree_coordinate,
        dep_path,
        pkg,
        index,
        &mut stats,
    )?;

    if !used_clonedir {
        // Per-file fallback: batch-create every intermediate parent
        // directory in one pass, then link each file.
        let mut parents: BTreeSet<PathBuf> = BTreeSet::new();
        parents.insert(pkg_dir.clone());
        let files_dir = aube_util::path::dir_for_files(&pkg_dir, index.keys());
        for rel_path in index.keys() {
            crate::validate_index_key(rel_path)?;
            let target = files_dir.join(rel_path);
            if let Some(parent) = target.parent() {
                parents.insert(parent.to_path_buf());
            }
        }
        for parent in &parents {
            crate::sweep::with_transient_retry(|| std::fs::create_dir_all(parent))
                .map_err(|e| Error::Io(parent.clone(), e))?;
        }

        // Match the isolated materializer's Linux fast path: resolve every
        // destination relative to one open package directory.
        #[cfg(target_os = "linux")]
        let pkg_dir_fd = std::fs::File::open(&pkg_dir).ok();
        #[cfg(not(target_os = "linux"))]
        let pkg_dir_fd: Option<std::fs::File> = None;

        for (rel_path, stored) in index {
            // Key already validated in the parent-collection loop above;
            // the index is immutable between the two.
            let target = files_dir.join(rel_path);
            if let Err(e) = linker.link_file_fresh(stored, rel_path, &target, pkg_dir_fd.as_ref()) {
                if let Error::MissingStoreFile { .. } = &e {
                    crate::invalidate_stale_index_for_package(
                        &linker.store,
                        pkg,
                        linker.index_read_key(pkg),
                    );
                }
                return Err(e);
            }
            stats.files_linked += 1;
            linker.note_files_linked(1);
            if stored.executable {
                #[cfg(unix)]
                xx::file::make_executable(&target).map_err(|e| Error::Xx(e.to_string()))?;
            }
        }
    }

    if let Some((package, patch)) = pkg.lookup_patch(&linker.patches) {
        let applied = patch.apply(&pkg_dir, &package);
        applied.map_err(|e| Error::Patch(package, e))?;
    }

    // Same seam as the isolated linker: after the last step that can
    // create a file under `pkg_dir`, and covering this layout's own
    // whole-dir `clonefile` branch, which skips the per-file loop.
    crate::quarantine::strip_from_native_binaries(&pkg_dir, index);

    stats.packages_linked += 1;
    Ok(NodeOutcome {
        stats,
        placement: Some((dep_path.to_string(), pkg_dir)),
        reused: false,
    })
}

pub(crate) fn link_hoisted_importer(
    linker: &Linker,
    dirs: HoistedImporterDirs<'_>,
    root_deps: &[DirectDep],
    graph: &LockfileGraph,
    package_indices: &BTreeMap<String, PackageIndex>,
    stats: &mut LinkStats,
    placements: &mut HoistedPlacements,
) -> Result<(), Error> {
    let nm = dirs.importer.join(linker.modules_dir_name());
    let limits = linker.hoisting_limits;
    let plan = plan_importer(&nm, root_deps, graph, limits, dirs.projects)?;
    materialize_plan(
        linker,
        dirs.root,
        &plan,
        graph,
        package_indices,
        stats,
        placements,
    )
}

/// Materialize a whole placement plan onto disk and record every placed
/// package in `placements`. The plan may span multiple physical importer
/// `node_modules` (a workspace-spanning `plan_workspace`) or a single one
/// (`plan_importer`); either way each importer node's `node_modules` is
/// created + swept of entries the plan no longer claims, then every
/// placed package is materialized depth level by depth level.
pub(crate) fn materialize_plan(
    linker: &Linker,
    root_dir: &Path,
    plan: &PlacementPlan,
    graph: &LockfileGraph,
    package_indices: &BTreeMap<String, PackageIndex>,
    stats: &mut LinkStats,
    placements: &mut HoistedPlacements,
) -> Result<(), Error> {
    // Per importer: ensure its `node_modules` exists and sweep any
    // top-level entries no longer claimed there. Dotfiles (`.aube`,
    // `.bin`, …) are preserved — `.aube` in particular may hold a
    // previous isolated tree; we leave it rather than wiping the other
    // layout's bytes. A member dep that hoisted to the root is no longer
    // claimed under the member, so this is exactly what converges an
    // old per-importer tree (react duplicated under every member) onto
    // the shared-root layout: the stale member copies are swept here.
    let shipped = crate::shipped_by_linked_directories(root_dir, graph, linker.modules_dir_name());
    for &imp_idx in &plan.importer_nodes {
        let nm = plan.nodes[imp_idx].nm_dir.clone();
        crate::mkdirp(&nm)?;
        let mut keep: std::collections::HashSet<&str> = plan.child_names_of(imp_idx).collect();
        keep.extend(shipped.get(&nm).into_iter().flatten().map(String::as_str));
        crate::sweep_stale_top_level_entries(&nm, &keep, None, &linker.unlisted);
    }

    // Materialize every placed node, parallelized across packages.
    //
    // Correctness hinges on ONE ordering rule: a package may ship a
    // bundled `node_modules/<dep>` inside its own tarball, and the real
    // deeper placement of `<dep>` then wipes + replaces it (child wins).
    // So a node must be fully materialized before any DESCENDANT's
    // destructive wipe + fill runs. We get that for free by processing
    // the placement tree one depth level at a time: BFS gives every
    // child a higher arena index than its parent, so `depth[idx]` folds
    // in a single forward pass, and within a level every node owns a
    // disjoint directory subtree (no two same-depth nodes are
    // ancestor/descendant, and importer nodes have disjoint `nm_dir`
    // subtrees), so their fills never collide. The `collect()` after each
    // level is the barrier between depths. Importer nodes (root + members)
    // carry no `pkg_dir`, so they are skipped below and never materialized.
    //
    // Placements are folded back in level-then-index order so
    // `package_dir()` returns the shallowest site for a dep duplicated
    // across nested `node_modules`.
    let mut depth = vec![0usize; plan.nodes.len()];
    let mut max_depth = 0usize;
    for idx in 0..plan.nodes.len() {
        if let Some(parent) = plan.nodes[idx].parent {
            depth[idx] = depth[parent] + 1;
            max_depth = max_depth.max(depth[idx]);
        }
    }

    // An importer's own directory is never refilled.
    let mut reused: Vec<bool> = plan.nodes.iter().map(|n| n.pkg_dir.is_none()).collect();
    let parallelism = linker.link_parallelism();
    for level in 1..=max_depth {
        // The links, serially: one symlink each.
        for idx in (0..plan.nodes.len()).filter(|&idx| depth[idx] == level) {
            let node = &plan.nodes[idx];
            let (Some(target), Some(pkg_dir)) = (&node.link, &node.pkg_dir) else {
                continue;
            };
            let parent = node.parent.unwrap_or(plan.root_idx);
            let name = pkg_dir.strip_prefix(&plan.nodes[parent].nm_dir);
            let name = name.unwrap_or(pkg_dir).to_string_lossy();
            crate::mkdirp(pkg_dir.parent().unwrap_or(pkg_dir))?;
            crate::try_remove_entry(pkg_dir);
            match crate::sys::link_folder(&name, target, pkg_dir) {
                // npm links each project of a workspace, whether anything uses it or not.
                Err(Error::NoFolderLinks { .. })
                    if !crate::sys::needed_links(graph).any(|(needed, _)| needed == name) =>
                {
                    continue;
                }
                made => made?,
            }
            for dep_path in node.dep_path.iter().chain(&node.more_dep_paths) {
                placements.record(dep_path, pkg_dir.clone());
            }
            reused[idx] = true;
        }

        // Serial prep: clone the (dep_path, pkg_dir) each node needs and
        // resolve its `LockedPackage`. Cheap; the expensive file I/O runs
        // in the par_iter below.
        let tasks: Vec<(usize, String, PathBuf, &LockedPackage)> = (0..plan.nodes.len())
            .filter(|&idx| depth[idx] == level && plan.nodes[idx].link.is_none())
            .filter_map(|idx| {
                let node = &plan.nodes[idx];
                let (Some(dep_path), Some(pkg_dir)) = (&node.dep_path, &node.pkg_dir) else {
                    return None;
                };
                let pkg = graph.packages.get(dep_path)?;
                Some((idx, dep_path.clone(), pkg_dir.clone(), pkg))
            })
            .collect();
        if tasks.is_empty() {
            continue;
        }

        let results: Vec<Result<NodeOutcome, Error>> = with_link_pool(parallelism, || {
            use rayon::prelude::*;
            tasks
                .par_iter()
                .map(|(idx, dep_path, pkg_dir, pkg)| {
                    let node = &plan.nodes[*idx];
                    materialize_hoisted_node(
                        linker,
                        dep_path,
                        pkg_dir.clone(),
                        &node.children,
                        node.copy_of
                            .and_then(|above| plan.nodes[above].pkg_dir.as_deref()),
                        node.parent.is_none_or(|parent| reused[parent]),
                        pkg,
                        package_indices,
                        root_dir,
                    )
                })
                .collect()
        });

        for ((idx, ..), result) in tasks.iter().zip(results) {
            let outcome = result?;
            reused[*idx] = outcome.reused;
            stats.files_linked += outcome.stats.files_linked;
            stats.packages_linked += outcome.stats.packages_linked;
            // Reused placements land here. Dropping this made a relink that
            // reused EVERY package report zero work of any kind, which trips
            // the driver's "no packages were linked" sanity check — a `remove`
            // that legitimately had nothing to materialize failed the install.
            stats.packages_cached += outcome.stats.packages_cached;
            if let Some((dep_path, pkg_dir)) = outcome.placement {
                for more in &plan.nodes[*idx].more_dep_paths {
                    if !outcome.reused {
                        stats.hoisted_refilled.insert(more.clone());
                    }
                    placements.record(more, pkg_dir.clone());
                }
                if !outcome.reused {
                    stats.hoisted_refilled.insert(dep_path.clone());
                }
                placements.record(&dep_path, pkg_dir);
            }
        }
    }

    for &imp_idx in &plan.importer_nodes {
        stats.top_level_linked += plan.nodes[imp_idx].children.len();
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use aube_lockfile::{DepType, LockedPackage};

    fn plan_workspace(
        importers: &[(PathBuf, Vec<DirectDep>)],
        graph: &LockfileGraph,
    ) -> Result<PlacementPlan, Error> {
        super::plan_workspace(importers, graph, &BTreeMap::new())
    }

    fn plan_importer(
        importer_nm: &Path,
        root_deps: &[DirectDep],
        graph: &LockfileGraph,
        limits: HoistingLimits,
    ) -> Result<PlacementPlan, Error> {
        super::plan_importer(importer_nm, root_deps, graph, limits, &BTreeMap::new())
    }

    fn dep(name: &str, dep_path: &str) -> DirectDep {
        DirectDep {
            name: name.to_string(),
            dep_path: dep_path.to_string(),
            dep_type: DepType::Production,
            specifier: None,
        }
    }

    fn pkg(name: &str, version: &str, deps: &[(&str, &str)]) -> LockedPackage {
        LockedPackage {
            name: name.to_string(),
            version: version.to_string(),
            dep_path: format!("{name}@{version}"),
            dependencies: deps
                .iter()
                .map(|(dep_name, tail)| ((*dep_name).to_string(), (*tail).to_string()))
                .collect(),
            ..Default::default()
        }
    }

    fn package_dir(plan: &PlacementPlan, dep_path: &str) -> PathBuf {
        plan.nodes
            .iter()
            .find(|node| node.dep_path.as_deref() == Some(dep_path))
            .and_then(|node| node.pkg_dir.clone())
            .unwrap_or_else(|| panic!("{dep_path} was not placed"))
    }

    /// Like `pkg`, but with an explicit `dep_path` so a single name can carry
    /// peer-context-suffixed variants (`router@6(react@18)` vs `…(react@17)`).
    fn pkg_dp(name: &str, dep_path: &str, deps: &[(&str, &str)]) -> LockedPackage {
        LockedPackage {
            name: name.to_string(),
            version: dep_path
                .rsplit_once('@')
                .map_or(dep_path, |(_, v)| v)
                .to_string(),
            dep_path: dep_path.to_string(),
            dependencies: deps
                .iter()
                .map(|(dep_name, tail)| ((*dep_name).to_string(), (*tail).to_string()))
                .collect(),
            ..Default::default()
        }
    }

    #[test]
    fn workspace_shared_dep_hoists_to_root_once() {
        // Two members both directly depend on is-odd@3.0.1. Real pnpm's
        // hoisted default (`hoistingLimits=none`) hoists it ONCE to the
        // workspace root; each member resolves it via Node's
        // parent-directory walk. The old per-importer planner duplicated
        // it under every member — issue #484: react duplicated across
        // members → two React module identities → invalid-hook errors.
        let root_nm = PathBuf::from("/ws/node_modules");
        let a_nm = PathBuf::from("/ws/packages/a/node_modules");
        let b_nm = PathBuf::from("/ws/packages/b/node_modules");
        let mut graph = LockfileGraph::default();
        graph
            .packages
            .insert("is-odd@3.0.1".into(), pkg("is-odd", "3.0.1", &[]));
        let seeds = vec![
            (root_nm.clone(), vec![]),
            (a_nm.clone(), vec![dep("is-odd", "is-odd@3.0.1")]),
            (b_nm, vec![dep("is-odd", "is-odd@3.0.1")]),
        ];

        let plan = plan_workspace(&seeds, &graph).unwrap();

        assert_eq!(package_dir(&plan, "is-odd@3.0.1"), root_nm.join("is-odd"));
        assert_eq!(
            plan.nodes
                .iter()
                .filter(|n| n.dep_path.as_deref() == Some("is-odd@3.0.1"))
                .count(),
            1,
            "a dep shared across members must materialize once at root, not per member"
        );
    }

    #[test]
    fn workspace_version_conflict_nests_under_requiring_member() {
        // root + member a want left-pad@1.3.0; member b wants @1.1.3. The
        // majority (1.3.0, two direct consumers) wins the shared root; the
        // minority nests under member b only — matching pnpm, which keeps
        // the shared version at root and nests the conflict.
        let root_nm = PathBuf::from("/ws/node_modules");
        let a_nm = PathBuf::from("/ws/packages/a/node_modules");
        let b_nm = PathBuf::from("/ws/packages/b/node_modules");
        let mut graph = LockfileGraph::default();
        graph
            .packages
            .insert("left-pad@1.3.0".into(), pkg("left-pad", "1.3.0", &[]));
        graph
            .packages
            .insert("left-pad@1.1.3".into(), pkg("left-pad", "1.1.3", &[]));
        let seeds = vec![
            (root_nm.clone(), vec![dep("left-pad", "left-pad@1.3.0")]),
            (a_nm, vec![dep("left-pad", "left-pad@1.3.0")]),
            (b_nm.clone(), vec![dep("left-pad", "left-pad@1.1.3")]),
        ];

        let plan = plan_workspace(&seeds, &graph).unwrap();

        assert_eq!(
            package_dir(&plan, "left-pad@1.3.0"),
            root_nm.join("left-pad")
        );
        assert_eq!(
            package_dir(&plan, "left-pad@1.1.3"),
            b_nm.join("left-pad"),
            "the conflicting minority version nests under the member that needs it"
        );
        assert_eq!(
            plan.nodes
                .iter()
                .filter(|n| n.dep_path.as_deref() == Some("left-pad@1.3.0"))
                .count(),
            1,
            "the shared majority version exists once, at root"
        );
    }

    #[test]
    fn nothing_goes_below_a_link_to_a_project() {
        // The root depends on the project `bar`, and two packages on two versions of the
        // registry's. Neither gets the root's place, nor what it needs one in the project.
        let nm = PathBuf::from("/ws/node_modules");
        let mut graph = LockfileGraph::default();
        for package in [
            pkg("foo", "1.0.0", &[("bar", "2.0.0")]),
            pkg("baz", "1.0.0", &[("bar", "3.0.0")]),
            pkg("bar", "2.0.0", &[("leaf", "1.0.0")]),
            pkg("bar", "3.0.0", &[("leaf", "1.0.0")]),
            pkg("leaf", "1.0.0", &[]),
            pkg("leaf", "9.0.0", &[]),
        ] {
            graph.packages.insert(package.dep_path.clone(), package);
        }
        let root = ["bar@99.0.0", "foo@1.0.0", "baz@1.0.0", "leaf@9.0.0"]
            .map(|dep_path| dep(dep_path.split_once('@').unwrap().0, dep_path));
        let seeds = [(nm.clone(), root.to_vec()), ("/ws/app".into(), vec![])];
        let projects = BTreeMap::from([("bar".to_string(), PathBuf::from("/ws/bar"))]);

        let plan = super::plan_workspace(&seeds, &graph, &projects).unwrap();

        let link = &plan.nodes[plan.nodes[plan.root_idx].children["bar"]];
        assert_eq!(link.link, Some("/ws/bar".into()));
        assert!(link.children.is_empty());
        let bars = ["bar@2.0.0", "bar@3.0.0"].map(|bar| package_dir(&plan, bar));
        let places = ["foo/node_modules/bar", "baz/node_modules/bar"];
        assert_eq!(bars, places.map(|place| nm.join(place)));
    }

    #[test]
    fn workspace_shared_transitive_hoists_to_root() {
        // member a → foo → shared; member b → bar → shared. `shared` is a
        // transitive of two different members at a single version, so it
        // hoists once to the shared root rather than duplicating under
        // each member's own tree.
        let root_nm = PathBuf::from("/ws/node_modules");
        let a_nm = PathBuf::from("/ws/packages/a/node_modules");
        let b_nm = PathBuf::from("/ws/packages/b/node_modules");
        let mut graph = LockfileGraph::default();
        graph.packages.insert(
            "foo@1.0.0".into(),
            pkg("foo", "1.0.0", &[("shared", "1.0.0")]),
        );
        graph.packages.insert(
            "bar@1.0.0".into(),
            pkg("bar", "1.0.0", &[("shared", "1.0.0")]),
        );
        graph
            .packages
            .insert("shared@1.0.0".into(), pkg("shared", "1.0.0", &[]));
        let seeds = vec![
            (root_nm.clone(), vec![]),
            (a_nm, vec![dep("foo", "foo@1.0.0")]),
            (b_nm, vec![dep("bar", "bar@1.0.0")]),
        ];

        let plan = plan_workspace(&seeds, &graph).unwrap();

        assert_eq!(package_dir(&plan, "foo@1.0.0"), root_nm.join("foo"));
        assert_eq!(package_dir(&plan, "bar@1.0.0"), root_nm.join("bar"));
        assert_eq!(package_dir(&plan, "shared@1.0.0"), root_nm.join("shared"));
        assert_eq!(
            plan.nodes
                .iter()
                .filter(|n| n.dep_path.as_deref() == Some("shared@1.0.0"))
                .count(),
            1,
        );
    }

    #[test]
    fn workspace_root_direct_dep_owns_root_slot_over_member_version() {
        // The root importer directly depends on left@1.0.0; a member depends
        // on left@2.0.0. The ROOT's declared version must own the shared root
        // slot (the root package resolves `left` from there) and the member's
        // version nests under the member. Regression guard: an earlier
        // revision gave every direct edge equal weight, so a member's version
        // could win the cross-importer contest (here 2.0.0 wins the lexical
        // tiebreak) and displace root's — producing a SECOND node writing
        // `root_nm/left`, i.e. a duplicate racing on one directory.
        let root_nm = PathBuf::from("/ws/node_modules");
        let a_nm = PathBuf::from("/ws/packages/a/node_modules");
        let mut graph = LockfileGraph::default();
        graph
            .packages
            .insert("left@1.0.0".into(), pkg("left", "1.0.0", &[]));
        graph
            .packages
            .insert("left@2.0.0".into(), pkg("left", "2.0.0", &[]));
        let seeds = vec![
            (root_nm.clone(), vec![dep("left", "left@1.0.0")]),
            (a_nm.clone(), vec![dep("left", "left@2.0.0")]),
        ];

        let plan = plan_workspace(&seeds, &graph).unwrap();

        // Exactly one node writes root_nm/left, and it is the root's 1.0.0.
        let root_left: Vec<&str> = plan
            .nodes
            .iter()
            .filter(|n| n.pkg_dir == Some(root_nm.join("left")))
            .filter_map(|n| n.dep_path.as_deref())
            .collect();
        assert_eq!(
            root_left,
            vec!["left@1.0.0"],
            "root's declared version owns the root slot, with no duplicate node"
        );
        // The member's conflicting version nests under the member.
        assert_eq!(package_dir(&plan, "left@2.0.0"), a_nm.join("left"));
    }

    #[test]
    fn workspace_link_sibling_stays_member_local() {
        // A `link:` workspace sibling must NOT hoist to the shared root: it
        // is symlinked into the requiring member's own `node_modules` (its
        // target owns its deps), matching pnpm's layout. A registry dep of
        // the same member still hoists to root.
        // Regression guard: an earlier revision hoisted `link:` siblings to
        // the workspace root, emptying the member's `node_modules` and
        // diverging from pnpm (issue #484 super-calendar: @super-calendar/*
        // landed at root instead of under packages/native).
        let root_nm = PathBuf::from("/ws/node_modules");
        let a_nm = PathBuf::from("/ws/packages/a/node_modules");
        let mut graph = LockfileGraph::default();
        let mut core = pkg("@scope/core", "0.0.0", &[]);
        core.dep_path = "@scope/core@0.0.0".into();
        core.local_source = Some(LocalSource::Link(PathBuf::from("packages/core")));
        graph.packages.insert("@scope/core@0.0.0".into(), core);
        graph
            .packages
            .insert("date-fns@4.0.0".into(), pkg("date-fns", "4.0.0", &[]));
        let seeds = vec![
            (root_nm.clone(), vec![]),
            (
                a_nm.clone(),
                vec![
                    dep("@scope/core", "@scope/core@0.0.0"),
                    dep("date-fns", "date-fns@4.0.0"),
                ],
            ),
        ];

        let plan = plan_workspace(&seeds, &graph).unwrap();

        // The link: sibling stays under the member; the registry dep hoists.
        assert_eq!(
            package_dir(&plan, "@scope/core@0.0.0"),
            a_nm.join("@scope/core"),
            "a link: sibling must stay in the requiring member's node_modules"
        );
        assert_eq!(
            package_dir(&plan, "date-fns@4.0.0"),
            root_nm.join("date-fns")
        );
        // Nothing named @scope/core at the workspace root.
        assert!(
            !plan.nodes.iter().any(|n| n.parent == Some(plan.root_idx)
                && n.dep_path.as_deref() == Some("@scope/core@0.0.0")),
            "the link: sibling must not be hoisted to the workspace root"
        );
    }

    #[test]
    fn an_npm_project_installs_npm_s_tree() {
        // Member a imports member `number` by version and `odd@2.0.0`, which
        // needs a registry `number@4.0.0`; the root has `odd@3.0.1`. npm's
        // tree links the member at the root and nests the registry copy under
        // `odd`: planned apart, the copy would land in a's own
        // `node_modules` and shadow the link for a.
        let root = PathBuf::from("/ws");
        let mut graph = LockfileGraph::default();
        // The root's row for each member, which npm's lockfile and a resolve
        // alike give it.
        let member =
            |name: &str, dir: &str| dep(name, &LocalSource::Link(dir.into()).dep_path(name));
        graph.importers.insert(
            ".".into(),
            vec![
                dep("odd", "odd@3.0.1"),
                member("a", "packages/a"),
                member("number", "packages/number"),
            ],
        );
        graph.importers.insert(
            "packages/a".into(),
            vec![dep("number", "number@99.0.0"), dep("odd", "odd@2.0.0")],
        );
        graph.importers.insert("packages/number".into(), vec![]);
        for pkg in [
            pkg("odd", "2.0.0", &[("number", "4.0.0")]),
            pkg("odd", "3.0.1", &[("number", "6.0.0")]),
            pkg("number", "4.0.0", &[]),
            pkg("number", "6.0.0", &[]),
        ] {
            graph.packages.insert(pkg.dep_path.clone(), pkg);
        }
        let package = |key: &str| aube_lockfile::NpmNode::Package(key.into());
        graph.npm_tree = [
            (
                "node_modules/a",
                aube_lockfile::NpmNode::Link("packages/a".into()),
            ),
            (
                "node_modules/number",
                aube_lockfile::NpmNode::Link("packages/number".into()),
            ),
            ("node_modules/odd", package("odd@3.0.1")),
            (
                "node_modules/odd/node_modules/number",
                package("number@6.0.0"),
            ),
            ("packages/a/node_modules/odd", package("odd@2.0.0")),
            (
                "packages/a/node_modules/odd/node_modules/number",
                package("number@4.0.0"),
            ),
        ]
        .into_iter()
        .map(|(at, node)| (at.to_string(), node))
        .collect();
        let importers = [".", "packages/a", "packages/number"];
        let plan = |limits| plan_npm_tree(&root, "node_modules", limits, &graph, &importers);

        let tree = plan(HoistingLimits::None).unwrap();
        assert_eq!(
            package_dir(&tree, "number@4.0.0"),
            root.join("packages/a/node_modules/odd/node_modules/number")
        );
        assert_eq!(
            package_dir(&tree, "number@6.0.0"),
            root.join("node_modules/odd/node_modules/number")
        );
        let links: Vec<(&Path, &Path)> = tree
            .nodes
            .iter()
            .filter_map(|node| Some((node.pkg_dir.as_deref()?, node.link.as_deref()?)))
            .collect();
        assert_eq!(
            links,
            [
                (
                    root.join("node_modules/a").as_path(),
                    root.join("packages/a").as_path()
                ),
                (
                    root.join("node_modules/number").as_path(),
                    root.join("packages/number").as_path()
                ),
            ]
        );
        assert_eq!(
            tree.nodes
                .iter()
                .filter(|node| node.pkg_dir.is_some())
                .count(),
            6
        );

        // A hoisting limit is the planner's: npm has none.
        assert!(plan(HoistingLimits::Workspaces).is_none());
    }

    #[test]
    fn workspace_importer_outside_root_keeps_a_local_copy() {
        // A `../**` workspace pattern can name a member that lives OUTSIDE
        // the workspace directory. Node's ancestor walk from
        // `/sibling/node_modules` never reaches `/workspace/node_modules`, so
        // hoisting that member's dep to the shared root would leave it
        // unresolvable. It gets its own copy instead.
        let root_nm = PathBuf::from("/workspace/node_modules");
        let outside_nm = PathBuf::from("/sibling/node_modules");
        let mut graph = LockfileGraph::default();
        graph
            .packages
            .insert("shared@1.0.0".into(), pkg("shared", "1.0.0", &[]));
        let deps = vec![dep("shared", "shared@1.0.0")];
        let seeds = vec![(root_nm.clone(), deps.clone()), (outside_nm.clone(), deps)];

        let plan = plan_workspace(&seeds, &graph).unwrap();

        let dirs: BTreeSet<PathBuf> = plan
            .nodes
            .iter()
            .filter(|n| n.dep_path.as_deref() == Some("shared@1.0.0"))
            .filter_map(|n| n.pkg_dir.clone())
            .collect();
        assert_eq!(
            dirs,
            BTreeSet::from([root_nm.join("shared"), outside_nm.join("shared")]),
            "an importer outside the workspace root cannot share the root placement"
        );
    }

    #[test]
    fn from_graph_recomputes_workspace_spanning_hoist() {
        // `from_graph` (rebuild/prune's on-disk recompute) must dispatch to
        // the SAME workspace-spanning planner the installer uses under the
        // `none` default, or it would look for a shared dep under a member
        // where the installer never wrote it.
        let root = tempfile::tempdir().unwrap();
        let root_nm = root.path().join("node_modules");
        let lodash_dir = root_nm.join("lodash");
        std::fs::create_dir_all(&lodash_dir).unwrap();
        // Member dirs exist but hold no lodash — it hoisted to the root.
        std::fs::create_dir_all(root.path().join("packages/a/node_modules")).unwrap();
        std::fs::create_dir_all(root.path().join("packages/b/node_modules")).unwrap();

        let mut graph = LockfileGraph::default();
        graph.importers.insert(".".into(), vec![]);
        graph
            .importers
            .insert("packages/a".into(), vec![dep("lodash", "lodash@4.0.0")]);
        graph
            .importers
            .insert("packages/b".into(), vec![dep("lodash", "lodash@4.0.0")]);
        graph
            .packages
            .insert("lodash@4.0.0".into(), pkg("lodash", "4.0.0", &[]));

        let placements = HoistedPlacements::from_graph(
            root.path(),
            &graph,
            "node_modules",
            HoistingLimits::None,
        )
        .unwrap();

        assert_eq!(
            placements.package_dir("lodash@4.0.0"),
            Some(lodash_dir.as_path())
        );
        assert_eq!(
            placements.all_package_dirs("lodash@4.0.0").len(),
            1,
            "recompute must find the shared dep once, at the workspace root"
        );
    }

    #[test]
    fn full_hoist_places_transitive_closure_for_dep_path_edge_values() {
        // The yarn readers store a dependency edge's VALUE as the full dep_path
        // (`bar@1.0.0`), where npm/pnpm store the bare tail (`1.0.0`). The
        // placement BFS must resolve BOTH conventions to the child's graph key.
        // The old inline `name@tail` guess doubled the name for the yarn
        // convention (`bar@bar@1.0.0`), missed `graph.packages`, and silently
        // dropped the entire subtree — cal.com's missing execa/micromatch
        // closure under `nodeLinker: node-modules`.
        let nm = PathBuf::from("/project/node_modules");
        let mut graph = LockfileGraph::default();
        // `foo`'s edge value is the full dep_path (the yarn convention); `baz`
        // is a deeper transitive to prove the whole subtree is walked.
        graph.packages.insert(
            "foo@1.0.0".into(),
            pkg("foo", "1.0.0", &[("bar", "bar@1.0.0")]),
        );
        graph.packages.insert(
            "bar@1.0.0".into(),
            pkg("bar", "1.0.0", &[("baz", "baz@1.0.0")]),
        );
        graph
            .packages
            .insert("baz@1.0.0".into(), pkg("baz", "1.0.0", &[]));
        let root_deps = vec![dep("foo", "foo@1.0.0")];

        let plan = plan_importer(&nm, &root_deps, &graph, HoistingLimits::None).unwrap();

        // The full closure hoists to root; nothing is dropped.
        assert_eq!(package_dir(&plan, "foo@1.0.0"), nm.join("foo"));
        assert_eq!(package_dir(&plan, "bar@1.0.0"), nm.join("bar"));
        assert_eq!(package_dir(&plan, "baz@1.0.0"), nm.join("baz"));
    }

    #[test]
    fn full_hoist_direct_dep_wins_root_over_transitive_majority() {
        // The importer DIRECTLY depends on foo@1.0.0, while five transitive
        // packages each depend on foo@2.0.0 (the transitive majority). The
        // direct edge must own the root slot regardless of the rival's
        // consumer count — the importer resolves `foo` from root and must see
        // its declared 1.0.0. foo@2.0.0 nests under each of its consumers.
        let nm = PathBuf::from("/project/node_modules");
        let mut graph = LockfileGraph::default();
        graph
            .packages
            .insert("foo@1.0.0".into(), pkg("foo", "1.0.0", &[]));
        graph
            .packages
            .insert("foo@2.0.0".into(), pkg("foo", "2.0.0", &[]));
        for t in ["t1", "t2", "t3", "t4", "t5"] {
            graph
                .packages
                .insert(format!("{t}@1.0.0"), pkg(t, "1.0.0", &[("foo", "2.0.0")]));
        }
        // foo declared first as a direct dep; the five transitive consumers
        // of foo@2.0.0 follow. Arrival order does NOT decide root here.
        let mut root_deps = vec![dep("foo", "foo@1.0.0")];
        for t in ["t1", "t2", "t3", "t4", "t5"] {
            root_deps.push(dep(t, &format!("{t}@1.0.0")));
        }

        let plan = plan_importer(&nm, &root_deps, &graph, HoistingLimits::None).unwrap();

        // The direct dep wins the root slot; the transitive majority never does.
        assert_eq!(package_dir(&plan, "foo@1.0.0"), nm.join("foo"));
        assert_eq!(
            plan.nodes
                .iter()
                .filter(|n| n.parent == Some(plan.root_idx)
                    && n.dep_path.as_deref() == Some("foo@1.0.0"))
                .count(),
            1,
            "exactly one root-level foo, and it is the direct 1.0.0"
        );
        assert_eq!(
            plan.nodes
                .iter()
                .filter(|n| n.parent == Some(plan.root_idx)
                    && n.dep_path.as_deref() == Some("foo@2.0.0"))
                .count(),
            0,
            "foo@2.0.0 must never sit at root when foo@1.0.0 is a direct dep"
        );
        // The transitive majority nests under each of its five consumers.
        let nested_v2: BTreeSet<PathBuf> = plan
            .nodes
            .iter()
            .filter(|n| n.dep_path.as_deref() == Some("foo@2.0.0"))
            .map(|n| n.pkg_dir.clone().unwrap())
            .collect();
        let expected_v2: BTreeSet<PathBuf> = ["t1", "t2", "t3", "t4", "t5"]
            .iter()
            .map(|t| nm.join(format!("{t}/node_modules/foo")))
            .collect();
        assert_eq!(
            nested_v2, expected_v2,
            "foo@2.0.0 must nest under every consumer, never at root"
        );
    }

    #[test]
    fn hoisting_never_shadows_a_dependency_the_parent_resolves_above() {
        // `send` depends on ms@2.1.3 and on debug@2.6.9, which itself depends
        // on ms@2.0.0. The importer declares ms@2.1.3 and debug@4.3.4, so both
        // win root: debug@2.6.9 nests under `send`, and `send`'s own ms edge
        // DEDUPES onto root, leaving no entry under `send`. debug's ms@2.0.0
        // must not take that empty slot — Node resolves `require('ms')` from
        // inside `send` through `send/node_modules` first, so a 2.0.0 there
        // silently downgrades what `send` itself loads. Observed on the
        // 1,168-package npm fixture under `node-linker=hoisted`.
        let nm = PathBuf::from("/project/node_modules");
        let mut graph = LockfileGraph::default();
        graph.packages.insert(
            "send@0.18.0".into(),
            pkg("send", "0.18.0", &[("ms", "2.1.3"), ("debug", "2.6.9")]),
        );
        graph.packages.insert(
            "debug@2.6.9".into(),
            pkg("debug", "2.6.9", &[("ms", "2.0.0")]),
        );
        graph
            .packages
            .insert("debug@4.3.4".into(), pkg("debug", "4.3.4", &[]));
        graph
            .packages
            .insert("ms@2.1.3".into(), pkg("ms", "2.1.3", &[]));
        graph
            .packages
            .insert("ms@2.0.0".into(), pkg("ms", "2.0.0", &[]));
        let root_deps = vec![
            dep("send", "send@0.18.0"),
            dep("ms", "ms@2.1.3"),
            dep("debug", "debug@4.3.4"),
        ];

        let plan = plan_importer(&nm, &root_deps, &graph, HoistingLimits::None).unwrap();

        assert_eq!(package_dir(&plan, "ms@2.1.3"), nm.join("ms"));
        assert_eq!(
            package_dir(&plan, "ms@2.0.0"),
            nm.join("send/node_modules/debug/node_modules/ms"),
            "debug's ms must nest under debug, not in send's node_modules"
        );
        let send_idx = plan
            .nodes
            .iter()
            .position(|n| n.dep_path.as_deref() == Some("send@0.18.0"))
            .expect("send was not placed");
        assert!(
            !plan.nodes[send_idx].children.contains_key("ms"),
            "send/node_modules/ms would shadow the ms@2.1.3 send resolves from root"
        );
    }

    #[test]
    fn full_hoist_seats_majority_version_at_root_over_arrival_order() {
        // `bad` (one consumer of shared@2.0.0) is declared first, so a plain
        // arrival-order BFS would seat shared@2.0.0 at root and force the
        // three shared@1.0.0 consumers to each nest a copy. The majority
        // (shared@1.0.0, three consumers) must win the root slot instead,
        // leaving a single nested shared@2.0.0 under `bad`.
        let nm = PathBuf::from("/project/node_modules");
        let mut graph = LockfileGraph::default();
        graph.packages.insert(
            "bad@1.0.0".into(),
            pkg("bad", "1.0.0", &[("shared", "2.0.0")]),
        );
        for c in ["a", "b", "c"] {
            graph.packages.insert(
                format!("{c}@1.0.0"),
                pkg(c, "1.0.0", &[("shared", "1.0.0")]),
            );
        }
        graph
            .packages
            .insert("shared@1.0.0".into(), pkg("shared", "1.0.0", &[]));
        graph
            .packages
            .insert("shared@2.0.0".into(), pkg("shared", "2.0.0", &[]));
        let root_deps = vec![
            dep("bad", "bad@1.0.0"),
            dep("a", "a@1.0.0"),
            dep("b", "b@1.0.0"),
            dep("c", "c@1.0.0"),
        ];

        let plan = plan_importer(&nm, &root_deps, &graph, HoistingLimits::None).unwrap();

        assert_eq!(package_dir(&plan, "shared@1.0.0"), nm.join("shared"));
        assert_eq!(
            package_dir(&plan, "shared@2.0.0"),
            nm.join("bad/node_modules/shared")
        );
        // Exactly one copy of the majority version, at root.
        assert_eq!(
            plan.nodes
                .iter()
                .filter(|n| n.dep_path.as_deref() == Some("shared@1.0.0"))
                .count(),
            1
        );
    }

    #[test]
    fn full_hoist_three_way_conflict_promotes_the_most_used() {
        // Three versions of `shared`: 1.0.0 has two consumers, 2.0.0 and 3.0.0
        // one each. The two-consumer version wins root; the other two nest.
        let nm = PathBuf::from("/project/node_modules");
        let mut graph = LockfileGraph::default();
        graph
            .packages
            .insert("a@1.0.0".into(), pkg("a", "1.0.0", &[("shared", "1.0.0")]));
        graph
            .packages
            .insert("b@1.0.0".into(), pkg("b", "1.0.0", &[("shared", "1.0.0")]));
        graph
            .packages
            .insert("d@1.0.0".into(), pkg("d", "1.0.0", &[("shared", "2.0.0")]));
        graph
            .packages
            .insert("e@1.0.0".into(), pkg("e", "1.0.0", &[("shared", "3.0.0")]));
        for v in ["1.0.0", "2.0.0", "3.0.0"] {
            graph
                .packages
                .insert(format!("shared@{v}"), pkg("shared", v, &[]));
        }
        // Minorities declared first — arrival order must NOT decide root.
        let root_deps = vec![
            dep("d", "d@1.0.0"),
            dep("e", "e@1.0.0"),
            dep("a", "a@1.0.0"),
            dep("b", "b@1.0.0"),
        ];

        let plan = plan_importer(&nm, &root_deps, &graph, HoistingLimits::None).unwrap();

        assert_eq!(package_dir(&plan, "shared@1.0.0"), nm.join("shared"));
        assert_eq!(
            package_dir(&plan, "shared@2.0.0"),
            nm.join("d/node_modules/shared")
        );
        assert_eq!(
            package_dir(&plan, "shared@3.0.0"),
            nm.join("e/node_modules/shared")
        );
    }

    #[test]
    fn full_hoist_materializes_single_version_dep_reachable_only_through_a_winner() {
        // `deep` has a single version whose ONLY consumer is the promoted
        // majority version of `shared`. Pre-placing the winner must still
        // pull `deep` into the tree — the regression this guards is dropping
        // a package reachable solely through a pre-placed winner.
        let nm = PathBuf::from("/project/node_modules");
        let mut graph = LockfileGraph::default();
        graph
            .packages
            .insert("a@1.0.0".into(), pkg("a", "1.0.0", &[("shared", "1.0.0")]));
        graph
            .packages
            .insert("b@1.0.0".into(), pkg("b", "1.0.0", &[("shared", "1.0.0")]));
        graph.packages.insert(
            "bad@1.0.0".into(),
            pkg("bad", "1.0.0", &[("shared", "2.0.0")]),
        );
        graph.packages.insert(
            "shared@1.0.0".into(),
            pkg("shared", "1.0.0", &[("deep", "1.0.0")]),
        );
        graph
            .packages
            .insert("shared@2.0.0".into(), pkg("shared", "2.0.0", &[]));
        graph
            .packages
            .insert("deep@1.0.0".into(), pkg("deep", "1.0.0", &[]));
        let root_deps = vec![
            dep("bad", "bad@1.0.0"),
            dep("a", "a@1.0.0"),
            dep("b", "b@1.0.0"),
        ];

        let plan = plan_importer(&nm, &root_deps, &graph, HoistingLimits::None).unwrap();

        // Winner at root, its sole-consumer transitive hoisted alongside it.
        assert_eq!(package_dir(&plan, "shared@1.0.0"), nm.join("shared"));
        assert_eq!(package_dir(&plan, "deep@1.0.0"), nm.join("deep"));
        // The minority still nests.
        assert_eq!(
            package_dir(&plan, "shared@2.0.0"),
            nm.join("bad/node_modules/shared")
        );
    }

    #[test]
    fn full_hoist_promotes_majority_peer_variant() {
        // Two peer-context variants of one name are distinct dep_paths. The
        // variant with more consumers wins root; the minority peer variant
        // nests — promotion keys on the full dep_path, not the bare name.
        let nm = PathBuf::from("/project/node_modules");
        let major = "router@6.0.0(react@18.0.0)";
        let minor = "router@6.0.0(react@17.0.0)";
        let mut graph = LockfileGraph::default();
        for app in ["app1", "app2"] {
            graph.packages.insert(
                format!("{app}@1.0.0"),
                pkg(app, "1.0.0", &[("router", "6.0.0(react@18.0.0)")]),
            );
        }
        graph.packages.insert(
            "app3@1.0.0".into(),
            pkg("app3", "1.0.0", &[("router", "6.0.0(react@17.0.0)")]),
        );
        graph
            .packages
            .insert(major.into(), pkg_dp("router", major, &[]));
        graph
            .packages
            .insert(minor.into(), pkg_dp("router", minor, &[]));
        let root_deps = vec![
            dep("app3", "app3@1.0.0"),
            dep("app1", "app1@1.0.0"),
            dep("app2", "app2@1.0.0"),
        ];

        let plan = plan_importer(&nm, &root_deps, &graph, HoistingLimits::None).unwrap();

        assert_eq!(package_dir(&plan, major), nm.join("router"));
        assert_eq!(
            package_dir(&plan, minor),
            nm.join("app3/node_modules/router")
        );
    }

    #[test]
    fn dependencies_limit_keeps_transitives_under_their_direct_dep() {
        let nm = PathBuf::from("/project/node_modules");
        let mut graph = LockfileGraph::default();
        graph.packages.insert(
            "app@1.0.0".into(),
            pkg("app", "1.0.0", &[("left-pad", "1.0.0")]),
        );
        graph.packages.insert(
            "left-pad@1.0.0".into(),
            pkg("left-pad", "1.0.0", &[("repeat", "1.0.0")]),
        );
        graph
            .packages
            .insert("repeat@1.0.0".into(), pkg("repeat", "1.0.0", &[]));
        let root_deps = vec![dep("app", "app@1.0.0")];

        let unlimited = plan_importer(&nm, &root_deps, &graph, HoistingLimits::None).unwrap();
        assert_eq!(
            package_dir(&unlimited, "left-pad@1.0.0"),
            nm.join("left-pad")
        );
        assert_eq!(package_dir(&unlimited, "repeat@1.0.0"), nm.join("repeat"));

        let limited = plan_importer(&nm, &root_deps, &graph, HoistingLimits::Dependencies).unwrap();
        assert_eq!(
            package_dir(&limited, "left-pad@1.0.0"),
            nm.join("app/node_modules/left-pad")
        );
        assert_eq!(
            package_dir(&limited, "repeat@1.0.0"),
            nm.join("app/node_modules/left-pad/node_modules/repeat")
        );
    }

    #[test]
    fn dependencies_limit_reuses_matching_direct_dependency_above_floor() {
        let nm = PathBuf::from("/project/node_modules");
        let mut graph = LockfileGraph::default();
        graph.packages.insert(
            "app@1.0.0".into(),
            pkg("app", "1.0.0", &[("shared", "1.0.0")]),
        );
        graph
            .packages
            .insert("shared@1.0.0".into(), pkg("shared", "1.0.0", &[]));
        let root_deps = vec![dep("shared", "shared@1.0.0"), dep("app", "app@1.0.0")];

        let limited = plan_importer(&nm, &root_deps, &graph, HoistingLimits::Dependencies).unwrap();

        assert_eq!(package_dir(&limited, "shared@1.0.0"), nm.join("shared"));
        assert_eq!(
            limited
                .nodes
                .iter()
                .filter(|node| node.dep_path.as_deref() == Some("shared@1.0.0"))
                .count(),
            1
        );
    }

    #[test]
    fn dependencies_limit_does_not_reuse_above_version_blocker() {
        let nm = PathBuf::from("/project/node_modules");
        let mut graph = LockfileGraph::default();
        graph.packages.insert(
            "app@1.0.0".into(),
            pkg("app", "1.0.0", &[("shared", "2.0.0"), ("tool", "1.0.0")]),
        );
        graph.packages.insert(
            "tool@1.0.0".into(),
            pkg("tool", "1.0.0", &[("shared", "1.0.0")]),
        );
        graph
            .packages
            .insert("shared@1.0.0".into(), pkg("shared", "1.0.0", &[]));
        graph
            .packages
            .insert("shared@2.0.0".into(), pkg("shared", "2.0.0", &[]));
        let root_deps = vec![dep("shared", "shared@1.0.0"), dep("app", "app@1.0.0")];

        let limited = plan_importer(&nm, &root_deps, &graph, HoistingLimits::Dependencies).unwrap();

        let shared_v1_dirs: Vec<_> = limited
            .nodes
            .iter()
            .filter(|node| node.dep_path.as_deref() == Some("shared@1.0.0"))
            .filter_map(|node| node.pkg_dir.as_ref())
            .collect();
        assert_eq!(shared_v1_dirs.len(), 2);
        assert!(shared_v1_dirs.contains(&&nm.join("shared")));
        assert!(shared_v1_dirs.contains(&&nm.join("app/node_modules/tool/node_modules/shared")));
    }

    #[test]
    fn from_graph_respects_dependencies_limit() {
        let root = tempfile::tempdir().unwrap();
        let nm = root.path().join("node_modules");
        let app_dir = nm.join("app");
        let left_pad_dir = app_dir.join("node_modules/left-pad");
        std::fs::create_dir_all(&left_pad_dir).unwrap();

        let mut graph = LockfileGraph::default();
        graph
            .importers
            .insert(".".into(), vec![dep("app", "app@1.0.0")]);
        graph.packages.insert(
            "app@1.0.0".into(),
            pkg("app", "1.0.0", &[("left-pad", "1.0.0")]),
        );
        graph
            .packages
            .insert("left-pad@1.0.0".into(), pkg("left-pad", "1.0.0", &[]));

        let placements = HoistedPlacements::from_graph(
            root.path(),
            &graph,
            "node_modules",
            HoistingLimits::Dependencies,
        )
        .unwrap();

        assert_eq!(
            placements.package_dir("left-pad@1.0.0"),
            Some(left_pad_dir.as_path())
        );
    }
}
