use aube_lockfile::dep_path_filename::dep_path_to_filename;
use aube_util::path::{normalize_lexical, strip_verbatim_prefix};
use std::collections::HashSet;
use std::path::{Path, PathBuf};

pub(super) fn invalidate_changed_aube_entries(
    aube_dir: &std::path::Path,
    dep_paths: &[String],
    virtual_store_dir_max_length: usize,
    real_dirs_only: bool,
) -> usize {
    let mut removed = 0usize;
    for dep_path in dep_paths {
        let path = aube_dir.join(dep_path_to_filename(dep_path, virtual_store_dir_max_length));
        if real_dirs_only && !aube_util::fs::is_real_dir(&path) {
            continue;
        }
        let result = std::fs::remove_dir_all(&path).or_else(|_| std::fs::remove_file(&path));
        match result {
            Ok(()) => removed += 1,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => tracing::warn!(
                code = aube_codes::warnings::WARN_AUBE_DELTA_INVALIDATE_FAILED,
                "delta: failed to invalidate {}: {e}",
                path.display()
            ),
        }
    }
    removed
}

/// The entries of the store `aube_dir` that `links` lead to, and the ones those lead to.
///
/// The lockfiles alone don't tell which entries are in use. An install of one project
/// leaves the links of the others as they are, and those can lead to an entry that the
/// lockfiles have another name or no use for by now.
pub(crate) fn linked_entries(aube_dir: &Path, mut links: Vec<PathBuf>) -> HashSet<String> {
    let mut stores = vec![normalize_lexical(aube_dir)];
    stores.extend(std::fs::canonicalize(aube_dir).map(|dir| strip_verbatim_prefix(&dir)));
    let mut linked = HashSet::new();
    while let Some(link) = links.pop() {
        let (Ok(target), Some(dir)) = (std::fs::read_link(&link), link.parent()) else {
            continue;
        };
        let target = normalize_lexical(&dir.join(strip_verbatim_prefix(&target)));
        let inside = stores
            .iter()
            .find_map(|store| target.strip_prefix(store).ok());
        let Some(entry) = inside.and_then(|path| path.components().next()) else {
            continue;
        };
        let entry = entry.as_os_str().to_string_lossy();
        if linked.insert(entry.to_string()) {
            let modules_dir = aube_dir.join(&*entry).join("node_modules");
            let own = super::bin_linking::packages_in(&modules_dir);
            links.extend(own.into_iter().map(|(_, link)| link));
        }
    }
    linked
}

/// Remove `node_modules/.aube/<encoded_dep_path>` entries that aren't
/// referenced by the current lockfile graph, aren't among the `linked` ones
/// AND whose last-modified time is older than `max_age`. The `.aube/` directory accumulates
/// orphaned entries as dependencies are upgraded or removed; this
/// pass enforces `modulesCacheMaxAge` (default 7 days) so stale
/// packages don't live forever.
///
/// Runs best-effort: I/O errors are logged and swallowed so a partial
/// sweep never fails an install that otherwise succeeded. Returns the
/// number of entries successfully removed so the caller can decide
/// whether to emit a tracing line.
pub(super) fn sweep_orphaned_aube_entries(
    aube_dir: &std::path::Path,
    graph: &aube_lockfile::LockfileGraph,
    virtual_store_dir_max_length: usize,
    max_age: std::time::Duration,
    linked: impl FnOnce() -> HashSet<String>,
) -> usize {
    // Read once there is an entry old enough to go, which most installs don't have.
    let linked = std::cell::LazyCell::new(linked);
    let entries = match std::fs::read_dir(aube_dir) {
        Ok(e) => e,
        // No `.aube` directory = nothing to sweep (e.g. fresh CI
        // install). Not an error.
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return 0,
        Err(e) => {
            tracing::debug!(
                "modulesCacheMaxAge: cannot read {}: {e}; skipping sweep",
                aube_dir.display()
            );
            return 0;
        }
    };

    let in_use: HashSet<String> = graph
        .packages
        .keys()
        .map(|dep_path| dep_path_to_filename(dep_path, virtual_store_dir_max_length))
        .collect();

    let now = std::time::SystemTime::now();
    let mut removed = 0usize;
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        // Dotfiles (`.patches`, future sidecars) are always preserved.
        if name_str.starts_with('.') {
            continue;
        }
        // `.aube/node_modules/` is the hidden hoist tree populated
        // by `link_hidden_hoist`, not a `dep_path_to_filename`
        // output, so it never appears in `in_use`. Removing it
        // would break Node's parent-walk resolution for packages
        // inside the virtual store. The hoist is fully managed by
        // the linker (it sweeps stale entries on every run when
        // `hoist=false`), so the modulesCacheMaxAge sweep has no
        // business touching it.
        if name_str == "node_modules" {
            continue;
        }
        if in_use.contains(name_str.as_ref()) {
            continue;
        }
        let metadata = match entry.path().symlink_metadata() {
            Ok(m) => m,
            Err(e) => {
                tracing::debug!(
                    "modulesCacheMaxAge: cannot stat {}: {e}",
                    entry.path().display()
                );
                continue;
            }
        };
        let modified = match metadata.modified() {
            Ok(t) => t,
            Err(_) => continue, // platform doesn't expose mtime; keep.
        };
        let age = now.duration_since(modified).unwrap_or_default();
        if age < max_age || linked.contains(name_str.as_ref()) {
            continue;
        }
        let path = entry.path();
        let file_type = metadata.file_type();
        let result = if file_type.is_symlink() {
            aube_util::fs::remove_link(&path)
        } else {
            std::fs::remove_dir_all(&path).or_else(|_| std::fs::remove_file(&path))
        };
        match result {
            Ok(()) => removed += 1,
            Err(e) => tracing::debug!(
                "modulesCacheMaxAge: failed to remove {}: {e}",
                path.display()
            ),
        }
    }
    removed
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The links of a project that an install left out can lead to entries that no
    /// lockfile names any more.
    #[test]
    fn an_entry_that_a_link_leads_to_is_kept() {
        let dir = tempfile::tempdir().unwrap();
        let aube_dir = dir.path().join("node_modules/.store");
        let package =
            |entry: &str, name: &str| aube_dir.join(entry).join("node_modules").join(name);
        for name in ["@acme/old", "dep", "gone"] {
            let entry = format!("{}@1.0.0", name.replace('/', "+"));
            std::fs::create_dir_all(package(&entry, name)).unwrap();
        }
        let scope = dir.path().join("node_modules/@acme");
        std::fs::create_dir(&scope).unwrap();
        for (target, link) in [
            (package("@acme+old@1.0.0", "@acme/old"), scope.join("old")),
            (
                package("dep@1.0.0", "dep"),
                package("@acme+old@1.0.0", "dep"),
            ),
        ] {
            aube_linker::create_dir_link(&target, &link).unwrap();
        }

        let graph = aube_lockfile::LockfileGraph::default();
        let max_age = std::time::Duration::ZERO;
        let removed = sweep_orphaned_aube_entries(&aube_dir, &graph, 120, max_age, || {
            linked_entries(&aube_dir, vec![scope.join("old")])
        });
        assert_eq!(removed, 1);
        assert!(scope.join("old").exists());
        assert!(package("@acme+old@1.0.0", "dep").exists());
    }

    /// Under the global virtual store every entry is a link, a junction on
    /// Windows, so a sweep that cannot remove one never reclaims anything.
    #[test]
    fn an_orphaned_link_is_swept_and_its_target_kept() {
        let dir = tempfile::tempdir().unwrap();
        let shared = dir.path().join("shared");
        std::fs::create_dir(&shared).unwrap();
        std::fs::write(shared.join("keep.txt"), b"keep me").unwrap();
        let aube_dir = dir.path().join("store");
        std::fs::create_dir(&aube_dir).unwrap();
        let entry = aube_dir.join("gone@1.0.0");
        aube_linker::create_dir_link(&shared, &entry).unwrap();

        let graph = aube_lockfile::LockfileGraph::default();
        let removed = sweep_orphaned_aube_entries(
            &aube_dir,
            &graph,
            120,
            std::time::Duration::ZERO,
            HashSet::new,
        );

        assert_eq!(removed, 1);
        assert!(entry.symlink_metadata().is_err());
        assert!(shared.join("keep.txt").exists());
    }
}
