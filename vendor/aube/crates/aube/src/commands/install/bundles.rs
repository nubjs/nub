//! What a package's tarball bundles, read for npm's lockfile.
//!
//! npm records every package a dependency bundles as an entry of its own,
//! and only the tarball says what those are, so the npm writer needs the
//! fetched package. A rewrite of npm's own lockfile already carries them
//! (the reader keeps them on their bundler); this fills in the rest.

use aube_lockfile::{BundledPackage, LocalSource, LockedPackage, LockfileGraph};
use aube_store::PackageIndex;
use std::collections::BTreeMap;
use std::sync::Arc;

/// Whether `pkg` lists something as bundled and has no record of a bundle yet.
fn is_unread_bundler(pkg: &LockedPackage) -> bool {
    !pkg.bundled_dependencies.is_empty()
        && pkg.bundled().is_empty()
        // A directory's bundle is whatever sits in its node_modules,
        // which it installs itself.
        && !matches!(
            pkg.local_source,
            Some(LocalSource::Directory(_) | LocalSource::Link(_) | LocalSource::Portal(_))
        )
}

/// Read each bundler's bundle from the package index this run fetched or
/// reused for it. The record of a bundler this run did not fetch, such as an
/// optional dependency for another platform, is empty, as npm records nothing
/// for a package it does not extract.
///
/// Returns whether one of them turns out to ship something else than the graph had.
pub(super) fn record_bundled_packages(
    graph: &mut LockfileGraph,
    indices: &BTreeMap<String, PackageIndex>,
) -> bool {
    let mut read: BTreeMap<(String, Option<String>), Vec<BundledPackage>> = BTreeMap::new();
    let unread = graph.packages.iter();
    for (dep_path, pkg) in unread.filter(|(_, pkg)| is_unread_bundler(pkg)) {
        let key = (pkg.spec_key(), pkg.integrity.clone());
        if let Some(index) = indices.get(dep_path)
            && !read.contains_key(&key)
        {
            read.insert(key, bundle_in(pkg, index));
        }
    }
    let mut is_new = false;
    let unread = graph.packages.values_mut();
    for pkg in unread.filter(|pkg| is_unread_bundler(pkg)) {
        let bundle = read.get(&(pkg.spec_key(), pkg.integrity.clone()));
        let shipped_before = pkg.shipped().count();
        pkg.bundled_packages = Some(bundle.cloned().unwrap_or_default());
        is_new |= bundle.is_some() && pkg.shipped().count() != shipped_before;
    }
    is_new
}

/// `--lockfile-only` fetches nothing else, but npm's `--package-lock-only`
/// extracts every bundler's tarball to read its bundle (`buildIdealTree`
/// cracks it open), so this fetches the bundlers into the store first.
pub(super) async fn fetch_and_record_bundled_packages(
    graph: &mut LockfileGraph,
    cwd: &std::path::Path,
    settings_ctx: &aube_settings::ResolveCtx<'_>,
    client: Arc<aube_registry::client::RegistryClient>,
) {
    let bundlers: BTreeMap<String, LockedPackage> = (graph.packages.iter())
        .filter(|(_, pkg)| is_unread_bundler(pkg))
        .map(|(dep_path, pkg)| (dep_path.clone(), pkg.clone()))
        .collect();
    if bundlers.is_empty() {
        return;
    }
    let fetched = match crate::commands::open_store_with_ctx(cwd, settings_ctx) {
        Ok(store) => {
            let store = Arc::new(store);
            super::fetch::fetch_packages(
                &bundlers,
                &store,
                client,
                None,
                crate::commands::LifecycleScripts::OFF,
                0,
                Vec::new(),
            )
            .await
            .map(|(indices, _, _)| indices)
        }
        Err(err) => Err(err),
    };
    match fetched {
        Ok(indices) => {
            record_bundled_packages(graph, &indices);
        }
        Err(err) => tracing::warn!(
            code = aube_codes::warnings::WARN_AUBE_BUNDLED_PACKAGES_NOT_RECORDED,
            "could not fetch packages to read what they bundle, so the lockfile leaves those out: {err}"
        ),
    }
}

fn bundle_in(bundler: &LockedPackage, index: &PackageIndex) -> Vec<BundledPackage> {
    let mut dirs = BTreeMap::new();
    for (file, stored) in index {
        let Some(path) = file
            .strip_suffix("/package.json")
            .and_then(path_below_node_modules)
        else {
            continue;
        };
        let manifest = std::fs::read(&stored.store_path)
            .ok()
            .and_then(|bytes| aube_manifest::PackageJson::from_slice(&bytes).ok());
        if let Some(manifest) = manifest {
            dirs.insert(path.to_string(), manifest);
        }
    }
    aube_lockfile::npm::read_bundle(bundler, &dirs)
}

/// `node_modules/a/node_modules/@s/b` → `a/node_modules/@s/b`: a package
/// directory in the tarball's `node_modules/` tree, as the path below it.
/// Anything else (a fixture's `node_modules` deeper in `test/`, a stray
/// directory) is not a package npm would load.
fn path_below_node_modules(dir: &str) -> Option<&str> {
    let below = dir.strip_prefix("node_modules/")?;
    let mut segments = below.split('/');
    loop {
        let name = segments.next()?;
        if name.starts_with('@') {
            segments.next()?;
        } else if name.starts_with('.') {
            return None;
        }
        match segments.next() {
            None => return Some(below),
            Some("node_modules") => {}
            Some(_) => return None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::path_below_node_modules;

    #[test]
    fn package_directories_are_the_node_modules_chain_only() {
        let cases = [
            ("node_modules/form-data", Some("form-data")),
            (
                "node_modules/a/node_modules/@s/b",
                Some("a/node_modules/@s/b"),
            ),
            ("node_modules/@s/b", Some("@s/b")),
            ("node_modules/a/test/fixtures", None),
            ("node_modules/@s", None),
            ("node_modules/.bin", None),
            ("lib/node_modules/a", None),
            ("node_modules/a/node_modules", None),
        ];
        for (dir, expected) in cases {
            assert_eq!(path_below_node_modules(dir), expected, "for {dir}");
        }
    }
}
