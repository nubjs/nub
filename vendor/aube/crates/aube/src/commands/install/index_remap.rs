use std::collections::BTreeMap;

/// Where `graph` has each archive that a resolve streams, by what that goes by there
/// ([`LockedPackage::archive_key`](aube_lockfile::LockedPackage::archive_key)). Peers bind
/// after that, and one archive can have several copies.
pub(super) fn placements(graph: &aube_lockfile::LockfileGraph) -> BTreeMap<String, Vec<&str>> {
    let mut placements: BTreeMap<String, Vec<&str>> = BTreeMap::new();
    for (dep_path, pkg) in &graph.packages {
        let placements = placements.entry(pkg.archive_key()).or_default();
        placements.push(dep_path);
    }
    placements.retain(|_, dep_paths| {
        share_an_archive(dep_paths.iter().map(|dep_path| &graph.packages[*dep_path]))
    });
    placements
}

/// Move the index of each archive that was streamed to where `graph` has it. Only further
/// copies need a copy of that.
pub(super) fn remap_indices_to_contextualized(
    mut streamed: BTreeMap<String, aube_store::PackageIndex>,
    graph: &aube_lockfile::LockfileGraph,
) -> BTreeMap<String, aube_store::PackageIndex> {
    let mut out = BTreeMap::new();
    for (key, mut dep_paths) in placements(graph) {
        let (Some(index), Some(last)) = (streamed.remove(&key), dep_paths.pop()) else {
            continue;
        };
        for dep_path in dep_paths {
            out.insert(dep_path.to_owned(), index.clone());
        }
        out.insert(last.to_owned(), index);
    }
    out
}

/// Whether `placements`, which the resolver streamed under one key, are of one archive.
/// Two projects that each have a lockfile can lock different ones for a version. What was
/// streamed doesn't say whose it is, so neither takes it, and the fetch after the resolve
/// gets each by the checksum its own lockfile has.
fn share_an_archive<'a>(
    placements: impl Iterator<Item = &'a aube_lockfile::LockedPackage>,
) -> bool {
    let mut archives = placements.map(|pkg| pkg.integrity.as_deref());
    let first = archives.next();
    archives.all(|archive| Some(archive) == first)
}

/// Strip the peer-context suffix from a `dep_path`, recovering the
/// canonical dep_path the resolver streamed it under (and that
/// `canonical_indices` is keyed by). The peer-context pass in
/// `aube-resolver` appends either a parenthesized `(peer@ver)…` tail
/// or, when the suffix body exceeds the length cap, a single
/// parenthesized short hash `(<short-hash>)` (pnpm's
/// `createPeerDepGraphHash`). Both forms begin at the first `(`, so
/// cutting there is the exact inverse and recovers the canonical
/// coordinate. A `dep_path` with no suffix is returned unchanged — a
/// bare `_<hex>` tail belongs to a `git+`/`url+`/`file+` source
/// coordinate and is never a peer marker, so it is preserved.
pub(super) fn strip_peer_context_suffix(dep_path: &str) -> &str {
    dep_path.split('(').next().unwrap_or(dep_path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use aube_lockfile::{LockedPackage, LockfileGraph};
    use aube_store::{PackageIndex, StoredFile};

    fn index(hash: &str) -> PackageIndex {
        [(
            "package.json".into(),
            StoredFile {
                hex_hash: hash.into(),
                store_path: "/store/file".into(),
                executable: false,
                size: Some(2),
            },
        )]
        .into_iter()
        .collect()
    }

    const FOO: &str = "foo@npm:foo@1.0.0";

    #[test]
    fn moves_single_placement_and_clones_additional_peers() {
        let original = index("original");
        let hash_ptr = original["package.json"].hex_hash.as_ptr();
        let mut graph = LockfileGraph::default();
        for path in ["foo@1.0.0(peer@1)", "foo@1.0.0(peer@2)"] {
            graph.packages.insert(
                path.into(),
                LockedPackage {
                    name: "foo".into(),
                    version: "1.0.0".into(),
                    dep_path: path.into(),
                    ..Default::default()
                },
            );
        }
        let mut output = remap_indices_to_contextualized([(FOO.into(), original)].into(), &graph);
        assert_eq!(output.len(), 2);
        assert_eq!(
            output["foo@1.0.0(peer@2)"]["package.json"]
                .hex_hash
                .as_ptr(),
            hash_ptr
        );
        output.get_mut("foo@1.0.0(peer@1)").unwrap().clear();
        assert_eq!(
            output["foo@1.0.0(peer@2)"]["package.json"].hex_hash,
            "original"
        );
    }

    /// Projects that lock different archives of a version were streamed both under it.
    #[test]
    fn an_index_goes_to_no_package_when_it_can_be_of_another_archive() {
        let mut graph = LockfileGraph::default();
        for (path, integrity) in [
            ("foo@1.0.0(deps=a)", "sha512-a"),
            ("foo@1.0.0(deps=b)", "sha512-b"),
            ("bar@1.0.0(peer@1)", "sha512-c"),
            ("bar@1.0.0(peer@2)", "sha512-c"),
        ] {
            graph.packages.insert(
                path.into(),
                LockedPackage {
                    name: path[..3].into(),
                    version: "1.0.0".into(),
                    dep_path: path.into(),
                    integrity: Some(integrity.into()),
                    ..Default::default()
                },
            );
        }
        let streamed = [FOO, "bar@npm:bar@1.0.0"].map(|key| (key.into(), index(key)));
        let output = remap_indices_to_contextualized(streamed.into(), &graph);
        assert_eq!(
            output.keys().collect::<Vec<_>>(),
            ["bar@1.0.0(peer@1)", "bar@1.0.0(peer@2)"]
        );
    }

    /// Which of the two has the plain key isn't known while they are streamed, so that is
    /// nobody's.
    #[test]
    fn an_alias_and_the_package_of_its_name_get_their_own_files() {
        for (of_foo, of_alias) in [
            ("foo@1.0.0", "foo@npm:alt@1.0.0"),
            ("foo@1.0.0(peer@1)", "foo@npm:alt@1.0.0(peer@1)"),
        ] {
            let mut graph = LockfileGraph::default();
            for (path, alias_of) in [(of_foo, None), (of_alias, Some("alt".to_string()))] {
                let package = LockedPackage {
                    name: "foo".into(),
                    version: "1.0.0".into(),
                    dep_path: path.into(),
                    alias_of,
                    ..Default::default()
                };
                graph.packages.insert(path.into(), package);
            }
            let streamed = [FOO, "foo@npm:alt@1.0.0", "foo@1.0.0"];
            let streamed = streamed.map(|key| (key.into(), index(key)));
            let output = remap_indices_to_contextualized(streamed.into(), &graph);
            assert_eq!(output.len(), 2);
            assert_eq!(output[of_foo]["package.json"].hex_hash, FOO);
            let of_alias = &output[of_alias]["package.json"].hex_hash;
            assert_eq!(of_alias, "foo@npm:alt@1.0.0");
        }
    }
}
