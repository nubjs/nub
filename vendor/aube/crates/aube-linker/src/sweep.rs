use crate::Error;
use aube_lockfile::LockedPackage;
pub(crate) use aube_store::STAGING_PREFIX;
use aube_store::copy_stays;
use std::collections::HashSet;
use std::path::{Path, PathBuf};

/// Sweep orphan staging directories in a project's virtual store.
///
/// Linker materializes each package into a staging directory, then
/// atomic-renames it into `.aube/<subdir>/`. Crash or Ctrl-C between
/// materialize and rename leaves the staging directory behind.
///
/// Called early in link_all so each fresh install reclaims space
/// from prior crashes. Only matches the names we produce so
/// user files named `.tmp-*` in the virtual store are safe.
pub fn sweep_stale_tmp_dirs(virtual_store: &Path) {
    sweep_staging_dirs(virtual_store, |token| {
        // `.tmp-<pid>-<n>` is what older versions wrote.
        let Some((head, n)) = token.split_once('-') else {
            return false;
        };
        let ours = head.bytes().all(|b| b.is_ascii_digit())
            || (head.len() == 16 && head.bytes().all(|b| b.is_ascii_hexdigit()));
        ours && n.bytes().all(|b| b.is_ascii_digit()) && !aube_util::fs_atomic::is_own_token(token)
    });
}

/// Remove every staging directory in a directory only Nub writes to. The caller
/// holds the lock that keeps installs out, so none of them is in use.
pub fn sweep_all_staging_dirs(dir: &Path) {
    sweep_staging_dirs(dir, |_| true);
}

fn sweep_staging_dirs(dir: &Path, is_orphan: impl Fn(&str) -> bool) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        if name
            .to_string_lossy()
            .strip_prefix(STAGING_PREFIX)
            .is_some_and(&is_orphan)
        {
            let _ = remove_dir_all_with_retry(&entry.path());
        }
    }
}

/// Delete a published directory so that no moment shows part of it: the name
/// goes first, in one rename, and a run killed after that leaves a staging
/// directory for the next sweep.
///
/// Deleting in place is not safe for a shared entry. Its readers treat the name
/// as proof that the contents are complete, and nothing ever repairs it.
pub fn remove_published_dir(path: &Path) -> std::io::Result<()> {
    let aside = path.with_file_name(format!(
        "{STAGING_PREFIX}{}",
        aube_util::fs_atomic::unique_token()
    ));
    rename_dir(path, &aside)?;
    remove_dir_all_with_retry(&aside)
}

/// Rename a directory to a name that nothing has.
pub fn rename_dir(from: &Path, to: &Path) -> std::io::Result<()> {
    with_transient_retry(|| std::fs::rename(from, to))
}

/// Whether a Windows filesystem error is the transient
/// somebody-else-holds-a-handle kind that backing off will clear, raised
/// whenever another process has the file open — Defender mid-scan, the
/// search indexer, a dev server, a `--watch` task, an editor. One definition
/// with `fs_atomic::rename_with_retry`; a copy here that tested `ErrorKind`
/// left this linker's own rename retry blind to sharing violations (#552).
#[cfg(windows)]
pub(crate) fn is_transient_fs_error(e: &std::io::Error) -> bool {
    aube_util::fs_atomic::is_windows_file_lock(e)
}

/// Full ladder for an operation whose failure is FATAL to the install:
/// 10 attempts, 50ms doubling to a 2s cap, ~10s worst case. Long enough to
/// outlast an AV scan, short enough that a genuinely stuck file fails the
/// install rather than hanging it.
pub(crate) fn with_transient_retry<T>(
    op: impl FnMut() -> std::io::Result<T>,
) -> std::io::Result<T> {
    with_transient_retry_bounded(10, op)
}

/// Short ladder for a BEST-EFFORT operation the caller proceeds past either
/// way: 4 attempts, ~750ms worst case.
///
/// The distinction is about where the call sits, not how much we want it to
/// succeed. Best-effort removals run once per entry inside sweep loops, so a
/// ~10s ladder does not cost 10s — it costs 10s PER LOCKED ENTRY, and a branch
/// switch with a dev server running turns that into a multi-minute stall on
/// what is supposed to be a cleanup pass. The transient being waited out (an
/// AV scan window) clears well inside a second, so the short ladder catches
/// essentially all of what the long one would.
pub(crate) fn with_transient_retry_bounded<T>(
    #[cfg_attr(not(windows), allow(unused_variables))] attempts: u32,
    mut op: impl FnMut() -> std::io::Result<T>,
) -> std::io::Result<T> {
    // Unix is a straight passthrough — the failure mode does not exist there
    // (an open file can be replaced or unlinked freely), so behavior off
    // Windows is byte-for-byte unchanged.
    #[cfg(not(windows))]
    {
        op()
    }
    #[cfg(windows)]
    {
        for attempt in 0..attempts.max(1) {
            match op() {
                Ok(v) => return Ok(v),
                Err(e) => {
                    if !is_transient_fs_error(&e) || attempt == attempts.max(1) - 1 {
                        return Err(e);
                    }
                    let delay = (50u64 << attempt.min(6)).min(2000);
                    std::thread::sleep(std::time::Duration::from_millis(delay));
                }
            }
        }
        unreachable!("the loop returns on the final attempt")
    }
}

/// Remove a directory with retry on Windows sharing violations.
///
/// Windows does not let you delete a file while another process holds
/// a handle open. Dev server, vitest watcher, tsc --watch all hold
/// .js / .node files inside node_modules. aube reinstall hits ERROR
/// 32 (SHARING_VIOLATION) or ERROR 5 (ACCESS_DENIED, AV scanner
/// mid-scan) and leaves a half-deleted virtual store. pnpm, npm,
/// rimraf all retry with backoff. Do the same. Unix passthrough.
pub fn remove_dir_all_with_retry(path: &Path) -> std::io::Result<()> {
    #[cfg(not(windows))]
    {
        std::fs::remove_dir_all(path)
    }
    #[cfg(windows)]
    {
        // Already gone — including a concurrent remover winning the race —
        // is success, not failure.
        match with_transient_retry(|| std::fs::remove_dir_all(path)) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            other => other,
        }
    }
}

/// Real workspace importer, not a peer-context bookkeeping entry.
///
/// pnpm v9 lockfiles record the peer-resolution view of each
/// workspace package reached through every nested `node_modules/`
/// traversal. Those virtual importer paths (e.g.
/// `packages/a/node_modules/@scope/b/node_modules/@scope/c`) describe
/// *how* a package looks from a particular context — they are reached
/// via the workspace-to-workspace symlink chain and have no
/// independent `node_modules/` to populate. When the link pipeline
/// treats them as physical importers it queues parallel symlink tasks
/// whose `link_path`s canonicalize to the same inode as a physical
/// importer's task, producing EEXIST races on large monorepos.
pub fn is_physical_importer(importer_path: &str) -> bool {
    importer_path == "." || !importer_path.contains("/node_modules/")
}

/// Wipe `path` when it looks like a linker-managed `.aube/node_modules`
/// tree. If a previously-tampered install (or attacker) replaced the
/// tree with a symlink / junction pointing elsewhere on disk, refuse
/// to recurse into it — modern Rust `remove_dir_all` already declines
/// to follow symlinks, mirroring the invariant at the call site keeps
/// the intent explicit and catches any future regression in the
/// callee.
pub(crate) fn remove_hidden_hoist_tree(path: &Path) {
    match std::fs::symlink_metadata(path) {
        Ok(md) if md.file_type().is_symlink() => {
            let _ = aube_util::fs::remove_link(path);
        }
        Ok(_) => {
            let _ = std::fs::remove_dir_all(path);
        }
        Err(_) => {}
    }
}

/// Best-effort unlink of `path` regardless of whether it's a file,
/// symlink, junction, or populated directory. Errors are intentionally
/// ignored because this is a "clear the slot" operation — the caller is
/// about to place something else here and any residual entry that
/// survives will surface as a downstream error.
///
/// Goes through the Windows retry (a plain passthrough on Unix): the
/// slots this clears live inside `node_modules`, where a dev server,
/// watcher, or AV scanner holding a handle turns the delete into a
/// transient os-5/32 failure. Swallowed here, that failure re-emerges
/// as an `ERROR_ALREADY_EXISTS` from whatever the caller places next.
pub(crate) fn try_remove_entry(path: &Path) {
    // A partial wipe is not just a re-emerging `ERROR_ALREADY_EXISTS` (above):
    // the refill that follows only writes paths present in the NEW index, so
    // anything the old version had and the new one does not survives and stays
    // resolvable, silently blending two package versions.
    //
    // SHORT ladder, not the full one: this runs once per entry inside three
    // sweep loops, so the ~10s ladder would not cost 10s — it would cost 10s
    // PER LOCKED ENTRY, turning a cleanup pass into a multi-minute stall when
    // a dev server holds several. The transient here is an AV scan window,
    // which clears well inside a second.
    let _ = with_transient_retry_bounded(4, || std::fs::remove_dir_all(path));
    let _ = std::fs::remove_file(path);
}

/// [`try_remove_entry`] for an entry of a virtual store, whose name says that it's whole.
pub(crate) fn try_remove_store_entry(path: &Path) {
    let _ = with_transient_retry_bounded(4, || aube_store::remove_entry(path));
}

/// Free the name at `path` in a virtual store for a new copy of `pkg`, or for a link to one.
/// What can't go would be taken for the new one, or is in its way.
pub(crate) fn clear_store_entry(path: &Path, pkg: &LockedPackage) -> Result<(), Error> {
    match with_transient_retry_bounded(4, || aube_store::remove_entry(path)) {
        Err(e) if path.symlink_metadata().is_ok() => Err(Error::not_replaced(pkg, path, e)),
        _ => Ok(()),
    }
}

/// Recursive directory creation, retried through Windows' transient
/// sharing errors. Every materialize pass calls this before creating a
/// symlink / junction, so the retry and the path-carrying error
/// conversion live in exactly one place.
pub fn mkdirp(dir: &Path) -> Result<(), Error> {
    // Calls `std::fs::create_dir_all` rather than `xx::file::mkdirp` so the
    // raw OS error survives: `xx` wraps it in its own error type, and the
    // retry predicate below matches on `raw_os_error()`, so a wrapped error
    // would silently never be retriable. `xx::file::mkdirp` is an `exists()`
    // check plus this same call, and `create_dir_all` is already a no-op on an
    // existing directory, so dropping the check changes nothing.
    //
    // Retried because creating a directory whose slot is in Windows'
    // pending-delete state returns ACCESS_DENIED — a state reachable precisely
    // because a wipe just ran against a path something else holds open.
    // Failure here is fatal to the install.
    with_transient_retry(|| std::fs::create_dir_all(dir))
        .map_err(|e| Error::Io(dir.to_path_buf(), e))
}

/// Classification of a `.aube/<dep_path>` symlink relative to the
/// current hashed global entry the linker wants to point at.
#[derive(Copy, Clone)]
pub(crate) enum EntryState {
    /// The symlink already points at `expected` and the target exists —
    /// nothing to do. Caller can bump a `packages_cached` counter and
    /// move on.
    Fresh,
    /// No entry at `link_path` yet. Caller needs to materialize and
    /// create the symlink, but there's nothing to unlink first.
    Missing,
    /// An entry exists but is stale (different target, dangling link,
    /// or an `Err` read that isn't NotFound). Caller must unlink
    /// before resymlinking.
    Stale,
}

/// What becomes of an entry at the top of a `node_modules` that the install
/// doesn't place.
#[derive(Debug, Clone, Default)]
pub enum Unlisted {
    /// It goes: an install put everything there.
    #[default]
    Sweep,
    /// A file or directory may be the project's own, committed there, so it goes
    /// only when an earlier hoisted install put it in `placed`. A link is always
    /// an install's.
    KeepOwn { placed: HashSet<PathBuf> },
}

impl Unlisted {
    fn keeps(&self, entry: &std::fs::DirEntry) -> bool {
        let Self::KeepOwn { placed } = self else {
            return false;
        };
        let is_link = entry.file_type().is_ok_and(|kind| kind.is_symlink());
        !is_link && !placed.contains(&entry.path())
    }
}

/// Sweep stale entries out of a `node_modules/` directory while
/// preserving everything in `preserve` (bare names like `lodash` and
/// scope prefixes like `@babel`), dotfiles, and — if set — the
/// virtual-store leaf (`aube_dir_leaf`) sitting right under `nm`
/// with a non-dotfile name (the `virtualStoreDir=node_modules/vstore`
/// case). For `@scope` entries we recurse one level and drop any
/// `@scope/<pkg>` whose full `@scope/pkg` name is not in `preserve`;
/// an empty scope directory left behind by the sweep is removed so
/// the next install doesn't trip over a phantom scope tombstone.
pub(crate) fn sweep_stale_top_level_entries(
    nm: &Path,
    preserve: &HashSet<&str>,
    aube_dir_leaf: Option<&std::ffi::OsStr>,
    unlisted: &Unlisted,
) {
    let scope_prefixes: HashSet<&str> = preserve
        .iter()
        .filter_map(|n| n.split_once('/').map(|(scope, _)| scope))
        .collect();
    let Ok(entries) = std::fs::read_dir(nm) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if name_str.starts_with('.') {
            continue;
        }
        if aube_dir_leaf == Some(name.as_os_str()) {
            continue;
        }
        if preserve.contains(name_str.as_ref()) {
            continue;
        }
        // Whose packages a scope holds shows only inside it. A scope that is a
        // link leads out of `node_modules`, to files no install put there, so
        // the link goes and nothing behind it.
        let is_link = entry.file_type().is_ok_and(|kind| kind.is_symlink());
        let looks_inside = name_str.starts_with('@') && !matches!(unlisted, Unlisted::Sweep);
        if !is_link && (looks_inside || scope_prefixes.contains(name_str.as_ref())) {
            let scope_dir = entry.path();
            if let Ok(inner) = std::fs::read_dir(&scope_dir) {
                for inner_entry in inner.flatten() {
                    let inner_name = inner_entry.file_name();
                    let inner_name = inner_name.to_string_lossy();
                    // Not a package: what Nub keeps beside one, such as the
                    // marker of its build.
                    if inner_name.starts_with('.') {
                        continue;
                    }
                    let full = format!("{name_str}/{inner_name}");
                    if !preserve.contains(full.as_str()) && !unlisted.keeps(&inner_entry) {
                        try_remove_entry(&inner_entry.path());
                    }
                }
            }
            // If the scope dir is now empty (every member was stale),
            // drop the tombstone directory too.
            if std::fs::read_dir(&scope_dir)
                .map(|mut d| d.next().is_none())
                .unwrap_or(false)
            {
                let _ = std::fs::remove_dir(&scope_dir);
            }
            continue;
        }
        if !unlisted.keeps(&entry) {
            try_remove_entry(&entry.path());
        }
    }
}

/// The entries each linked `file:` directory ships in its own
/// `node_modules`, by that `node_modules`: the dependencies its
/// `bundleDependencies` names ([`LockfileGraph::linked_directory_bundles`]).
/// Nothing is installed there for them, so a sweep keeps them.
pub(crate) fn shipped_by_linked_directories(
    root_dir: &Path,
    graph: &aube_lockfile::LockfileGraph,
    modules_dir_name: &str,
) -> std::collections::HashMap<std::path::PathBuf, std::collections::BTreeSet<String>> {
    graph
        .linked_directory_bundles(root_dir)
        .into_iter()
        .map(|(importer, names)| {
            let nm =
                aube_util::path::normalize_lexical(&root_dir.join(importer).join(modules_dir_name));
            (nm, names)
        })
        .collect()
}

/// Sweep broken entries from a shared hidden-hoist directory without
/// deleting live links owned by other projects. The GVS hidden hoist is
/// global, so "not in this project's graph" is not stale enough: another
/// project may still need that link. Only entries whose target no longer
/// exists (or non-link junk) are reclaimed here; current-project names are
/// still target-reconciled by `reconcile_top_level_link` below.
pub(crate) fn sweep_dead_hidden_hoist_entries(hidden: &Path) {
    let Ok(entries) = std::fs::read_dir(hidden) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if name_str.starts_with('.') {
            continue;
        }
        let path = entry.path();
        if name_str.starts_with('@') {
            match std::fs::symlink_metadata(&path) {
                Ok(md) if md.is_dir() && !md.file_type().is_symlink() => {
                    sweep_dead_hidden_hoist_scope(&path);
                    if std::fs::read_dir(&path)
                        .map(|mut d| d.next().is_none())
                        .unwrap_or(false)
                    {
                        let _ = std::fs::remove_dir(&path);
                    }
                }
                Ok(_) => sweep_dead_hidden_hoist_entry(&path),
                Err(_) => {}
            }
            continue;
        }
        sweep_dead_hidden_hoist_entry(&path);
    }
}

fn sweep_dead_hidden_hoist_scope(scope_dir: &Path) {
    let Ok(entries) = std::fs::read_dir(scope_dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        if name.to_string_lossy().starts_with('.') {
            continue;
        }
        sweep_dead_hidden_hoist_entry(&entry.path());
    }
}

fn sweep_dead_hidden_hoist_entry(path: &Path) {
    match std::fs::symlink_metadata(path) {
        Ok(md) if md.file_type().is_symlink() && path.exists() => {}
        Ok(md) if md.file_type().is_symlink() => {
            try_remove_entry(path);
        }
        Ok(md) if md.is_dir() => {
            try_remove_entry(path);
        }
        Ok(_) => {
            try_remove_entry(path);
        }
        Err(_) => {}
    }
}

/// Classify `link_path` against `expected` without the double-check
/// (`read_link` then `exists`) that ate ~1.4k ENOENT syscalls per
/// install on the medium fixture. Fresh means "points at expected
/// AND the target still exists" and may stay; everything else is Missing
/// or Stale.
#[inline]
pub(crate) fn classify_entry_state(link_path: &Path, expected: &Path) -> EntryState {
    match std::fs::read_link(link_path) {
        Ok(existing) if existing == expected => {
            if copy_stays(link_path) {
                EntryState::Fresh
            } else {
                EntryState::Stale
            }
        }
        Ok(_) => EntryState::Stale,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => EntryState::Missing,
        // Some other error (permission, etc.): treat as Stale and
        // let the removal/recreate path try its best-effort cleanup
        // + surface the real error on symlink creation if unlucky.
        Err(_) => EntryState::Stale,
    }
}

/// Classify a project-local virtual-store entry. A real directory is
/// already materialized and reusable, unless it is one to replace; symlinks
/// and other file types are stale shapes left by a different layout mode.
#[inline]
pub(crate) fn classify_local_entry_state(path: &Path) -> EntryState {
    match std::fs::symlink_metadata(path) {
        Ok(metadata) => {
            if metadata.file_type().is_symlink() {
                return EntryState::Stale;
            }
            #[cfg(windows)]
            {
                use std::os::windows::fs::MetadataExt;
                const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
                if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
                    return EntryState::Stale;
                }
            }
            if metadata.file_type().is_dir() && copy_stays(path) {
                EntryState::Fresh
            } else {
                EntryState::Stale
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => EntryState::Missing,
        Err(_) => EntryState::Stale,
    }
}

/// Whether the folder link at `link` leads to `target`, by what the link stores.
///
/// `target` need not be there. Installs that run side by side fill the shared
/// store together, and a package can be in place before what it links to. An
/// install that took such a link for a wrong one deleted it under the others.
pub(crate) fn dir_link_is_current(link: &Path, target: &Path) -> bool {
    let Ok(stored) = std::fs::read_link(link) else {
        return false;
    };
    #[cfg(windows)]
    {
        // A junction stores an absolute path, whatever it was made from. The same
        // folder can still have another spelling, as a short name or a `subst` drive.
        let wanted = link.parent().unwrap_or(Path::new("")).join(target);
        let plain = |path: &Path| {
            let path = aube_util::path::strip_verbatim_prefix(path);
            std::path::absolute(&path).unwrap_or(path)
        };
        plain(&stored) == plain(&wanted)
            || matches!((link.canonicalize(), wanted.canonicalize()), (Ok(a), Ok(b)) if a == b)
    }
    #[cfg(not(windows))]
    {
        stored == target
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_link_is_current_before_its_package_is_there() {
        let dir = tempfile::tempdir().unwrap();
        let at = |name: &str| dir.path().join(name);
        for (name, target) in [("full", at("wanted")), ("short", "wanted".into())] {
            crate::create_dir_link(&target, &at(name)).unwrap();
            assert!(dir_link_is_current(&at(name), &target), "{name}");
            assert!(!dir_link_is_current(&at(name), &at("other")), "{name}");
        }
        std::fs::create_dir(at("folder")).unwrap();
        for name in ["folder", "nothing"] {
            assert!(!dir_link_is_current(&at(name), &at("wanted")), "{name}");
        }
    }

    #[test]
    fn a_scope_keeps_what_is_kept_beside_its_packages() {
        let dir = tempfile::tempdir().unwrap();
        let scope = dir.path().join("@acme");
        for name in ["kept", "stale", ".kept-marker"] {
            std::fs::create_dir_all(scope.join(name)).unwrap();
        }

        sweep_stale_top_level_entries(dir.path(), &["@acme/kept"].into(), None, &Unlisted::Sweep);

        assert!(scope.join("kept").exists());
        assert!(scope.join(".kept-marker").exists());
        assert!(!scope.join("stale").exists());
    }

    #[test]
    fn the_projects_own_files_outlive_a_sweep_that_keeps_them() {
        let dir = tempfile::tempdir().unwrap();
        let at = |name: &str| dir.path().join(name);
        for name in ["wanted", "own", "placed", "@acme/own", "@acme/placed"] {
            std::fs::create_dir_all(at(name)).unwrap();
        }
        std::fs::write(at("own.js"), "").unwrap();
        std::fs::create_dir(at("@gone")).unwrap();
        for name in ["link", "@acme/link", "@gone/link"] {
            crate::create_dir_link(&at("wanted"), &at(name)).unwrap();
        }
        let placed = ["placed", "@acme/placed"].map(at).into();

        sweep_stale_top_level_entries(
            dir.path(),
            &["wanted"].into(),
            None,
            &Unlisted::KeepOwn { placed },
        );

        for name in ["wanted", "own", "own.js", "@acme/own"] {
            assert!(at(name).exists(), "{name} should stay");
        }
        for name in ["placed", "link", "@acme/placed", "@acme/link", "@gone"] {
            assert!(!at(name).exists(), "{name} should go");
        }
    }

    #[test]
    fn a_linked_scope_goes_and_what_it_leads_to_stays() {
        for unlisted in [
            Unlisted::Sweep,
            Unlisted::KeepOwn {
                placed: HashSet::new(),
            },
        ] {
            let dir = tempfile::tempdir().unwrap();
            let outside = dir.path().join("packages");
            std::fs::create_dir_all(outside.join("dir")).unwrap();
            std::fs::write(outside.join("file"), "").unwrap();
            crate::create_dir_link(&outside.join("dir"), &outside.join("link")).unwrap();
            let nm = dir.path().join("node_modules");
            std::fs::create_dir(&nm).unwrap();
            for scope in ["@wanted", "@other"] {
                crate::create_dir_link(&outside, &nm.join(scope)).unwrap();
            }

            sweep_stale_top_level_entries(&nm, &["@wanted/lib"].into(), None, &unlisted);

            assert_eq!(std::fs::read_dir(&nm).unwrap().count(), 0, "{unlisted:?}");
            for name in ["dir", "file", "link"] {
                assert!(outside.join(name).exists(), "{unlisted:?}: {name}");
            }
        }
    }

    #[test]
    fn project_sweep_keeps_this_run_and_names_it_did_not_write() {
        let dir = tempfile::tempdir().unwrap();
        let own = format!("{STAGING_PREFIX}{}", aube_util::fs_atomic::unique_token());
        let keep = [own.as_str(), ".tmp-notes", "ms@2.1.3"];
        // A leftover may carry this very pid: a restarted container reuses it.
        let pid = format!("{STAGING_PREFIX}{}-0", std::process::id());
        let gone = [pid.as_str(), ".tmp-0123456789abcdef-7"];
        for name in keep.iter().chain(&gone) {
            std::fs::create_dir(dir.path().join(name)).unwrap();
        }

        sweep_stale_tmp_dirs(dir.path());

        assert!(keep.iter().all(|name| dir.path().join(name).exists()));
        assert!(!gone.iter().any(|name| dir.path().join(name).exists()));
    }

    #[test]
    fn root_is_physical() {
        assert!(is_physical_importer("."));
    }

    #[test]
    fn workspace_paths_are_physical() {
        assert!(is_physical_importer("packages/dev/core"));
        assert!(is_physical_importer("apps/web"));
        assert!(is_physical_importer("libs/@scope/name"));
    }

    #[test]
    fn nested_peer_context_paths_are_virtual() {
        // pnpm v9 emits these for every peer-resolution view reachable
        // through the workspace symlink chain. They describe the graph,
        // they are not directories to populate.
        assert!(!is_physical_importer(
            "packages/dev/addons/node_modules/@dev/core"
        ));
        assert!(!is_physical_importer(
            "packages/a/node_modules/@s/b/node_modules/@s/c"
        ));
    }
}
