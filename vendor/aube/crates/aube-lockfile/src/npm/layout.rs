use crate::{Error, LocalSource, LockedPackage, LockfileGraph};
use std::collections::BTreeMap;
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
    find_nested(pkg_install_path, dep_name, |path| {
        holds(path).then(|| std::mem::take(path))
    })
}

/// What `at` has for the first install path on that walk that it has something for.
pub(super) fn find_nested<T>(
    pkg_install_path: &str,
    dep_name: &str,
    at: impl Fn(&mut String) -> Option<T>,
) -> Option<T> {
    const SEGMENT: &str = "/node_modules/";
    let mut base = pkg_install_path;
    let mut candidate = String::with_capacity(base.len() + SEGMENT.len() + dep_name.len());
    loop {
        candidate.clear();
        candidate.push_str(base);
        candidate.push_str(if base.is_empty() {
            &SEGMENT[1..]
        } else {
            SEGMENT
        });
        candidate.push_str(dep_name);
        if let Some(found) = at(&mut candidate) {
            return Some(found);
        }
        if base.is_empty() {
            return None;
        }
        // Walk up one level: strip the trailing "/node_modules/<pkg>" segment.
        base = if let Some((above, _)) = split_last_node_modules(base) {
            above
        } else if base.starts_with("node_modules/") {
            // A top-level path like "node_modules/foo" — next step is root.
            ""
        } else {
            // A member target directory: its parent directory is next.
            base.rsplit_once('/').map_or("", |(parent, _)| parent)
        };
    }
}

/// `path.rsplit_once("/node_modules/")`, which the placement and every
/// resolution walk ask of each path they meet, so it looks only at the last
/// few separators rather than set up a substring search each time.
pub(super) fn split_last_node_modules(path: &str) -> Option<(&str, &str)> {
    let mut end = path.len();
    while let Some(slash) = path[..end].rfind('/') {
        if let Some(name) = path[slash..].strip_prefix("/node_modules/") {
            return Some((&path[..slash], name));
        }
        end = slash;
    }
    None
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

/// Whether a package is a folder rather than something to fetch.
pub(super) fn is_folder(source: &Option<LocalSource>) -> bool {
    matches!(
        source,
        Some(LocalSource::Link(_) | LocalSource::Directory(_))
    )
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
