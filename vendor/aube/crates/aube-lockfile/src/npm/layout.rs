use crate::{DirectDep, Error, LocalSource, LockedPackage, LockfileGraph};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::Path;

/// Resolve a transitive dep name from the perspective of a package at
/// `pkg_install_path` using npm's nested-resolution walk: look first inside
/// the package's own `node_modules`, then walk up each ancestor's
/// `node_modules`, finally falling back to the root `node_modules`.
///
/// A workspace member's target path (`test/installation`) walks its
/// DIRECTORY ancestors, not just `node_modules` boundaries: Node's upward
/// lookup from `test/installation/` checks `test/node_modules/` before the
/// root, and npm places a dep there when `test` is itself a member with
/// its own tree (puppeteer keeps `diff@9` at `test/node_modules/diff` for
/// both `test` and `test/installation`). Jumping straight to the root
/// missed it and made every frozen install of that lockfile read as
/// `manifest adds diff@^9.0.0`.
pub(super) fn resolve_nested<V>(
    pkg_install_path: &str,
    dep_name: &str,
    install_paths: &BTreeMap<String, V>,
) -> Option<String> {
    resolve_nested_by(pkg_install_path, dep_name, |path| {
        install_paths.contains_key(path)
    })
}

/// [`resolve_nested`] over the install paths `holds` answers for.
pub(super) fn resolve_nested_by(
    pkg_install_path: &str,
    dep_name: &str,
    holds: impl Fn(&str) -> bool,
) -> Option<String> {
    let mut base = pkg_install_path.to_string();
    loop {
        let candidate = if base.is_empty() {
            format!("node_modules/{dep_name}")
        } else {
            format!("{base}/node_modules/{dep_name}")
        };
        if holds(&candidate) {
            return Some(candidate);
        }
        if base.is_empty() {
            return None;
        }
        // Walk up one level: strip the trailing "/node_modules/<pkg>" segment.
        if let Some(idx) = base.rfind("/node_modules/") {
            base.truncate(idx);
        } else if base.starts_with("node_modules/") {
            // A top-level path like "node_modules/foo" — next step is root.
            base.clear();
        } else if let Some(idx) = base.rfind('/') {
            // A member target directory: its parent directory is next.
            base.truncate(idx);
        } else {
            base.clear();
        }
    }
}

/// Extract a package name from an install path like `node_modules/foo`,
/// `node_modules/@scope/foo`, or `node_modules/foo/node_modules/bar`.
pub(super) fn package_name_from_install_path(install_path: &str) -> Option<String> {
    // Find the last "node_modules/" segment and return everything after it,
    // preserving a scope prefix (`@scope/pkg`).
    let nm_idx = install_path.rfind("node_modules/")?;
    let tail = &install_path[nm_idx + "node_modules/".len()..];

    if tail.is_empty() {
        return None;
    }

    if let Some(rest) = tail.strip_prefix('@') {
        // @scope/pkg
        let slash = rest.find('/')?;
        let scoped_end = slash + 1;
        let name_end = rest[scoped_end..]
            .find('/')
            .map(|i| scoped_end + i)
            .unwrap_or(rest.len());
        return Some(format!("@{}", &rest[..name_end]));
    }

    let end = tail.find('/').unwrap_or(tail.len());
    Some(tail[..end].to_string())
}

pub(crate) fn dep_path_tail<'a>(name: &str, dep_path: &'a str) -> &'a str {
    dep_path
        .strip_prefix(name)
        .and_then(|rest| rest.strip_prefix('@'))
        .unwrap_or_else(|| {
            debug_assert!(
                false,
                "dep_path '{dep_path}' does not start with name '{name}'"
            );
            dep_path
        })
}

/// Render a segment list `["foo", "bar"]` as an npm-style install
/// path `node_modules/foo/node_modules/bar`. Empty list → empty
/// string (the root importer key).
pub(crate) fn segments_to_install_path(segs: &[String]) -> String {
    if segs.is_empty() {
        return String::new();
    }
    let mut out = String::from("node_modules/");
    for (i, s) in segs.iter().enumerate() {
        if i > 0 {
            out.push_str("/node_modules/");
        }
        out.push_str(s);
    }
    out
}

/// Build a hoist + nest tree from a flat [`LockfileGraph`]-derived
/// `canonical` map. Returned keys are segment lists — an empty list
/// is the root importer; `["foo"]` is the hoisted top-level `foo`;
/// `["foo", "bar"]` is a nested `bar` living under `foo` when the
/// version conflict forced it off the top.
///
/// Shared by the npm and bun writers, which both model a hoisted
/// nested `node_modules` layout and differ only in how they render
/// the segment list as a lookup key. Yarn v1 has no nesting and
/// doesn't use this function.
///
/// Algorithm:
///   1. Place each root direct dep at `[name]`.
///   2. BFS: for each placed node, walk its declared deps. For every
///      child, search the ancestor chain for an existing entry —
///      nearest-ancestor first. If an ancestor already carries the
///      right version, the child resolves through that and needs no
///      new entry. If an ancestor has the *wrong* version (or we
///      reach the root empty-handed), try hoisting to `[child]`;
///      if that slot is occupied by a different version, nest at
///      `[...parent, child]`.
///   3. Cycles terminate because each segment-list is placed at most once.
pub(crate) fn build_hoist_tree(
    path: &Path,
    canonical: &BTreeMap<String, &LockedPackage>,
    roots: &[DirectDep],
    preferred_roots: Option<&BTreeMap<String, String>>,
) -> Result<BTreeMap<Vec<String>, String>, Error> {
    build_linked_hoist_tree(path, canonical, roots, preferred_roots, None)
}

/// The folders of a tree that links them, as npm's does, where others copy them.
#[derive(Default)]
pub(crate) struct LinkedFolders {
    /// The root's own links, by name, with the key each leads to. The tree does not
    /// place them, but nothing else may take their names at the root: a package of
    /// the same name nests under its dependent instead.
    pub(crate) held: BTreeMap<String, String>,
    /// The folders whose dependencies the tree places, by key, with their paths. Node
    /// looks for these from the folder itself, so what can't go to the root goes to the
    /// folder's `node_modules`, under a first segment of `./<path>`.
    pub(crate) with_dependencies: BTreeMap<String, String>,
}

/// [`build_hoist_tree`] for a tree that links its folders, for the file at `path`.
///
/// Two versions that depend on each other in turn (`a@1` on `b@1`, that on `a@2`, on
/// `b@2`, on `a@1`) would nest forever. A tree with links ends where a package comes up
/// again below itself: that slot leads back to the one above ([`earlier_copy`]). One
/// without them can't hold such packages.
pub(crate) fn build_linked_hoist_tree(
    path: &Path,
    canonical: &BTreeMap<String, &LockedPackage>,
    roots: &[DirectDep],
    preferred_roots: Option<&BTreeMap<String, String>>,
    folders: Option<&LinkedFolders>,
) -> Result<BTreeMap<Vec<String>, String>, Error> {
    let mut placed: BTreeMap<Vec<String>, String> = BTreeMap::new();
    let mut queue: VecDeque<(Vec<String>, String)> = VecDeque::new();

    for dep in roots {
        let key = canonical_key_from_dep_path(&dep.dep_path);
        if !canonical.contains_key(&key) {
            continue;
        }
        let segs = vec![dep.name.clone()];
        if placed.insert(segs.clone(), key.clone()).is_none() {
            queue.push_back((segs, key));
        }
    }
    let mut held = Vec::new();
    for (name, key) in folders.into_iter().flat_map(|folders| &folders.held) {
        let root_slot = vec![name.clone()];
        if !placed.contains_key(&root_slot) {
            placed.insert(root_slot.clone(), key.clone());
            held.push(root_slot);
        }
    }
    for (key, path) in folders
        .into_iter()
        .flat_map(|folders| &folders.with_dependencies)
    {
        queue.push_back((vec![format!("./{path}")], key.clone()));
    }
    let is_link = |key: &str| {
        folders.is_some()
            && canonical
                .get(key)
                .is_some_and(|pkg| is_folder(&pkg.local_source))
    };

    // npm preserves an existing valid top-level placement when an install
    // changes an unrelated dependency. Seed those choices before traversing
    // transitives so the first BFS path to a multi-version package does not
    // arbitrarily replace the version npm had already hoisted. Direct roots
    // above remain authoritative, and the reachability gate prevents stale
    // lockfile entries from surviving after their last edge is removed.
    if let Some(preferred_roots) = preferred_roots {
        let from_folders = queue.iter().map(|(_, key)| key.clone()).collect();
        let reachable = reachable_canonical_keys(canonical, from_folders, is_link);
        for (name, key) in preferred_roots {
            if !reachable.contains(key) {
                continue;
            }
            let root_slot = vec![name.clone()];
            if placed.contains_key(&root_slot) {
                continue;
            }
            placed.insert(root_slot.clone(), key.clone());
            queue.push_back((root_slot, key.clone()));
        }
    }

    while let Some((parent_segs, parent_key)) = queue.pop_front() {
        let Some(pkg) = canonical.get(&parent_key).copied() else {
            continue;
        };
        let above = (1..=parent_segs.len()).filter_map(|depth| placed.get(&parent_segs[..depth]));
        let above: Vec<&str> = above.map(String::as_str).collect();
        if folders.is_some() {
            if above[..above.len().saturating_sub(1)].contains(&parent_key.as_str()) {
                continue;
            }
        } else if let Some(cycle) = repeated_round(&above) {
            return Err(Error::DependencyCycle {
                path: path.to_path_buf(),
                cycle: [cycle, &cycle[..1]].concat().join(" > "),
            });
        }
        let mut child_entries: Vec<(String, String)> = Vec::new();
        for (child_name, child_value) in &pkg.dependencies {
            // The copy its tarball ships meets a bundled dependency, so
            // nothing is placed for it here.
            if pkg.bundled_dependencies.contains(child_name) {
                continue;
            }
            if let Some(child_key) = canonical_child(canonical, child_name, child_value) {
                child_entries.push((child_name.clone(), child_key));
            }
        }

        for (child_name, child_key) in child_entries {
            match ancestor_resolution(&parent_segs, &child_name, &child_key, &placed) {
                AncestorHit::Match => continue,
                AncestorHit::Shadowed => {
                    // An intermediate ancestor carries a *different*
                    // version of `child_name`, which shadows anything
                    // at root. Node's runtime walk would stop at the
                    // ancestor and resolve the wrong version, so we
                    // must place a new entry directly inside the
                    // parent's own `node_modules` to short-circuit
                    // the shadow. Never fall through to the root-slot
                    // logic here, even if root happens to already
                    // carry the right version.
                    let mut nested = parent_segs.clone();
                    nested.push(child_name.clone());
                    if placed.insert(nested.clone(), child_key.clone()).is_none()
                        && !is_link(&child_key)
                    {
                        queue.push_back((nested, child_key));
                    }
                }
                AncestorHit::Miss => {
                    // Ancestor chain is empty (including root). Hoist.
                    // Today the walk guarantees the root slot is empty
                    // when we get here, so `.is_none()` always holds —
                    // but match the `Shadowed` branch's insert-guard
                    // pattern exactly so a future change to when Miss
                    // is returned can't silently introduce duplicate
                    // queue entries or an unguarded overwrite.
                    let root_slot = vec![child_name.clone()];
                    if placed
                        .insert(root_slot.clone(), child_key.clone())
                        .is_none()
                        && !is_link(&child_key)
                    {
                        queue.push_back((root_slot, child_key));
                    }
                }
            }
        }
    }

    for root_slot in &held {
        placed.remove(root_slot);
    }
    Ok(placed)
}

/// The packages at the end of `above`, each nested in the one before, that are there
/// twice in a row. What each of them sees of the others is settled after one round, so
/// the third would be the same, and every other after it.
fn repeated_round<'a, 'k>(above: &'a [&'k str]) -> Option<&'a [&'k str]> {
    (1..=above.len() / 2).find_map(|length| {
        let (rest, last) = above.split_at(above.len() - length);
        rest.ends_with(last).then_some(last)
    })
}

/// The install path above `install_path` that holds the same package, `key`: npm writes
/// a link to it instead of a further copy.
pub(super) fn earlier_copy<'p>(
    placed: &BTreeMap<String, String>,
    install_path: &'p str,
    key: &str,
) -> Option<&'p str> {
    let mut path = install_path;
    while let Some((above, _)) = path.rsplit_once("/node_modules/") {
        if placed.get(above).is_some_and(|held| held == key) {
            return Some(above);
        }
        path = above;
    }
    None
}

/// Whether a package is a folder rather than something to fetch.
pub(super) fn is_folder(source: &Option<LocalSource>) -> bool {
    matches!(
        source,
        Some(LocalSource::Link(_) | LocalSource::Directory(_))
    )
}

fn reachable_canonical_keys(
    canonical: &BTreeMap<String, &LockedPackage>,
    mut queue: VecDeque<String>,
    is_link: impl Fn(&str) -> bool,
) -> BTreeSet<String> {
    let mut reachable: BTreeSet<String> = queue.iter().cloned().collect();
    while let Some(key) = queue.pop_front() {
        let Some(pkg) = canonical.get(&key).copied() else {
            continue;
        };
        for (child_name, child_value) in &pkg.dependencies {
            if pkg.bundled_dependencies.contains(child_name) {
                continue;
            }
            if let Some(child_key) = canonical_child(canonical, child_name, child_value)
                && reachable.insert(child_key.clone())
                && !is_link(&child_key)
            {
                queue.push_back(child_key);
            }
        }
    }
    reachable
}

/// Three-way result of an ancestor-chain lookup. Differentiating
/// `Miss` (nothing anywhere — safe to hoist) from `Shadowed` (a
/// wrong-version ancestor blocks hoisting and forces a nested
/// placement) is load-bearing: conflating them caused a real bug
/// where an intermediate ancestor carrying the wrong version would
/// silently shadow a correct root entry at runtime.
enum AncestorHit {
    Match,
    Shadowed,
    Miss,
}

/// Walk the ancestor chain of `parent_segs` nearest-first looking
/// for an entry named `child_name`, and classify the first hit
/// against `child_key`. `Match` iff the nearest hit equals
/// `child_key`; `Shadowed` iff it's a different version; `Miss` iff
/// the entire chain (including root) is empty.
fn ancestor_resolution(
    parent_segs: &[String],
    child_name: &str,
    child_key: &str,
    placed: &BTreeMap<Vec<String>, String>,
) -> AncestorHit {
    // Candidate layering, nearest first:
    //   parent_segs + [child]
    //   parent_segs[..-1] + [child]
    //   ...
    //   [child]  (root)
    for i in (0..=parent_segs.len()).rev() {
        let mut candidate: Vec<String> = parent_segs[..i].to_vec();
        candidate.push(child_name.to_string());
        if let Some(existing) = placed.get(&candidate) {
            return if existing == child_key {
                AncestorHit::Match
            } else {
                AncestorHit::Shadowed
            };
        }
    }
    AncestorHit::Miss
}

/// Strip any peer-context suffix from a dep_path tail, returning just
/// the version. Both the normal `(peer@ver)…` form and the capped
/// `(<short-hash>)` form (pnpm's `createPeerDepGraphHash`) begin at the
/// first `(`, so cutting there handles either. Input
/// `"18.2.0(prop-types@15.8.1)"` → `"18.2.0"`.
fn version_from_tail(tail: &str) -> &str {
    tail.split_once('(').map(|(v, _)| v).unwrap_or(tail)
}

/// The key in `canonical` of the package a dependency edge leads to, or `None`
/// when it holds no such package. Every writer of a format without peer contexts
/// follows its edges through here, so the ways a reader can spell one are known in
/// [`crate::resolve_dep_edge`] alone.
pub(crate) fn canonical_child<V>(
    canonical: &BTreeMap<String, V>,
    child_name: &str,
    value: &str,
) -> Option<String> {
    crate::resolve_dep_edge(child_name, version_from_tail(value), |key| {
        canonical.contains_key(key)
    })
}

/// Stop at a dependency the file would leave out because the writer finds no package
/// for it in `canonical`: an install would miss the package without a word. So it would
/// one that only a workspace member leads to, which npm's own lockfiles may lack.
pub(crate) fn check_edges(
    path: &Path,
    graph: &LockfileGraph,
    canonical: &BTreeMap<String, &LockedPackage>,
) -> Result<(), Error> {
    let has_entry = |name: &str, tail: &str| canonical_child(canonical, name, tail).is_some();
    let missing = graph.required_edges_without_entry(false, has_entry);
    let Some((dep_path, name, tail)) = missing.first() else {
        return Ok(());
    };
    let locked = graph.edge_target(name, tail);
    let source = locked.and_then(|key| graph.packages[&key].local_source.as_ref());
    let locked_to = source.map_or_else(|| tail.clone(), LocalSource::specifier);
    Err(Error::MissingDependency {
        path: path.to_path_buf(),
        package: graph.packages[dep_path].spec_key(),
        dependency: name.clone(),
        locked_to: aube_util::url::redact_url(&locked_to),
    })
}

/// Render a child dep value back as a bare version string, regardless
/// of which encoding it was stored in. Used when writing out the
/// `dependencies` field of a nested package entry.
pub(crate) fn dep_value_as_version<'a>(child_name: &str, value: &'a str) -> &'a str {
    let no_peer = version_from_tail(value);
    let prefix = format!("{child_name}@");
    if let Some(rest) = no_peer.strip_prefix(&prefix) {
        rest
    } else {
        no_peer
    }
}

/// Extract `"name@version"` from a full dep_path, dropping any peer
/// context suffix. Strips the `(peer@ver)` tail *first* so the
/// `rfind('@')` that separates name from version can't land inside
/// the peer suffix — e.g. `"foo@1.0.0(react@18.2.0)"` must resolve
/// to `"foo@1.0.0"`, not `"foo@1.0.0(react@18.2.0)"` (which would
/// then miss the canonical map and silently drop the package from
/// the written lockfile).
pub(crate) fn canonical_key_from_dep_path(dep_path: &str) -> String {
    let trimmed = version_from_tail(dep_path);
    let (name, version) = match trimmed.rfind('@') {
        Some(0) | None => return trimmed.to_string(),
        Some(idx) => (&trimmed[..idx], &trimmed[idx + 1..]),
    };
    format!("{name}@{version}")
}
