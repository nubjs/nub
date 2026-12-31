#[macro_use]
extern crate log;

pub mod dirs;

mod cas;
mod copies;
mod first_look;
mod git;
mod index;
mod integrity;
mod phantom_hook;
mod tarball;

pub use git::{
    CachedCheckout, TagId, cached_checkout, extract_bun_archive, extract_bun_archive_at,
    extract_codeload_tarball, extract_codeload_tarball_at, forget_checkout, git_clone_remote,
    git_expand_commit, git_full_id, git_host_in_list, git_is_installed, git_ls_first_remote,
    git_ls_remote, git_resolve_ref, git_shallow_clone, git_url_host,
};

#[cfg(test)]
pub(crate) use cas::blake3_hex;
use cas::copy_dir_recursive;
#[cfg(test)]
pub(crate) use cas::parse_compress_store_gate;
pub(crate) use cas::{cas_file_matches_len, cas_file_matches_name};
pub use copies::{STAGING_PREFIX, copy_stays, entries_in, keep_copy, remove_entry};
#[cfg(test)]
use git::{codeload_cache_paths, git_command, git_commit_matches, validate_git_positional};
pub use index::{PackageIndex, StoredFile, index_content_fingerprint};
pub use integrity::{
    SHA512_INTEGRITY_PREFIX, integrity_to_hex, local_archive_matches, sha512_integrity,
    sha512_integrity_from_digest, shasum_to_sri, strongest_hash, validate_and_encode_name,
    validate_pkg_content, validate_version, verify_integrity, verify_precomputed_sha512,
};
pub(crate) use phantom_hook::run_extract_hook;
pub use phantom_hook::set_extract_hook;
#[cfg(test)]
pub(crate) use tarball::normalize_tar_entry_path;
pub(crate) use tarball::{
    CappedReader, MAX_TARBALL_DECOMPRESSED_BYTES, MAX_TARBALL_ENTRIES, MAX_TARBALL_ENTRY_BYTES,
    archive_has_links,
};
pub use tarball::{
    directory_content_fingerprint, directory_fingerprints, directory_metadata_fingerprint,
    is_package_file,
};

#[cfg(test)]
use sha1::Sha1;
#[cfg(test)]
use sha2::{Digest as _, Sha256, Sha384, Sha512};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

pub const CACHE_DIR_NAME: &str = "aube-cache";
pub const INDEX_SUBDIR: &str = "index";
/// Sibling of `files/` holding per-package extracted trees — the
/// single-`clonefile(2)` clone sources for the macOS whole-dir linker
/// fast path. See [`Store::trees_dir`].
pub const TREES_SUBDIR: &str = "trees";

/// Separator between a tree key's coordinate and its content digest.
/// `dep_path_to_filename` never emits `=` for a real dep path (npm names,
/// semver versions and the hashed local/git/url forms cannot contain it),
/// so the split in [`tree_key_coordinate`] is unambiguous.
const TREE_KEY_CONTENT_SEPARATOR: char = '=';
const TREE_KEY_CONTENT_HEX_LEN: usize = 32;

/// Key of the extracted tree holding `index`, for the package whose
/// virtual-store subdir name is `coordinate`.
///
/// The tree is cloned verbatim into every later materialization with the
/// same key, so the key must determine the bytes. A coordinate alone does
/// not: a `file:` tarball's dep path hashes its relative PATH, so two
/// projects with `file:../p.tgz` — or one project whose tarball was
/// rebuilt — share a coordinate while their contents differ, and keying by
/// coordinate alone cloned the first tarball's files into every later
/// install. The index content fingerprint is appended so a tree is only
/// ever reused for byte-identical content. The coordinate stays as the
/// prefix so `store prune` can match a tree to the live virtual-store
/// entries that use it.
pub fn tree_key(coordinate: &str, index: &PackageIndex) -> String {
    let digest = index_content_fingerprint(index);
    format!(
        "{coordinate}{TREE_KEY_CONTENT_SEPARATOR}{}",
        &digest[..TREE_KEY_CONTENT_HEX_LEN]
    )
}

/// The coordinate part of a tree directory name — the inverse of
/// [`tree_key`]. A name without a content digest (a tree written before
/// trees were content-keyed) is returned unchanged.
pub fn tree_key_coordinate(name: &str) -> &str {
    match name.rsplit_once(TREE_KEY_CONTENT_SEPARATOR) {
        Some((coordinate, digest))
            if digest.len() == TREE_KEY_CONTENT_HEX_LEN
                && digest.bytes().all(|b| b.is_ascii_hexdigit()) =>
        {
            coordinate
        }
        _ => name,
    }
}
/// Registry of projects that have installed against the global virtual
/// store, kept INSIDE it as `<virtual-store>/.projects/<hash>.json` records.
/// A leading dot cannot collide with a store entry: entry names come from
/// `dep_path_to_filename`, and an npm package name may not begin with a
/// dot. Living inside the store keeps one delete/backup unit for the whole
/// tier, matching pnpm's `<store>/projects/`. The record format and every
/// read/write of it belong to the `aube` crate's project registry; this
/// crate only names the directory.
pub const PROJECTS_SUBDIR: &str = ".projects";
pub const PACKUMENT_CACHE_SUBDIR: &str = "packuments-v1";
pub const PACKUMENT_FULL_CACHE_SUBDIR: &str = "packuments-full-v1";
pub const MAINTENANCE_LOCK_FILE: &str = ".maintenance.lock";

#[derive(Default)]
struct MaintenanceState {
    shared: Mutex<Option<std::fs::File>>,
}

/// Exclusive store-maintenance lease held by `aube store prune`.
///
/// Every CAS/index writer takes the corresponding shared lease through
/// [`Store::prepare_for_write`], so holding this guard freezes one complete
/// prune snapshot across the GVS, cached indexes, and CAS files.
pub struct StoreMaintenanceGuard(std::fs::File);

impl Drop for StoreMaintenanceGuard {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

/// The global content-addressable store, owned by aube.
///
/// Default location: `$XDG_DATA_HOME/aube/store/v1/files/` (falling
/// back to `~/.local/share/aube/store/v1/files/`).
/// Files are stored by BLAKE3 hash with two-char hex directory sharding.
/// (Tarball-level integrity is still SHA-512 because that's the format the
/// npm registry returns; the per-file CAS key is an internal choice.)
///
/// Layout under the store-version directory (`v1/`):
/// - `v1/files/` — CAS shards, content-addressed by BLAKE3 hex
/// - `v1/index/` — cached package indexes (kept next to `files/` so a
///   single backup/mount captures the whole store; matches pnpm's
///   `~/.pnpm-store/v11/{files,index.db}` grouping)
///
/// `cache_dir` (the `cacheDir` setting, default: the platform cache
/// dir) still holds genuinely regenerable caches: the global virtual
/// store and packument metadata.
#[derive(Clone)]
pub struct Store {
    root: PathBuf,
    /// A second CAS root consulted, read-only, when `root` lacks a file or
    /// package index. Set when `root` is a project-local fallback standing
    /// in for a global store this process may read but not write (a coding
    /// agent's sandbox), so a warm global store still serves the install
    /// and only NEW content lands in the fallback.
    read_fallback: Option<PathBuf>,
    cache_dir: PathBuf,
    /// Root of the global virtual store. Defaults to
    /// `<cache_dir>/virtual-store` and is overridden wholesale by the
    /// `globalVirtualStoreDir` setting, which users point at the
    /// `storeDir` volume so materialized packages can be hardlinked
    /// out of the CAS.
    virtual_store_dir: PathBuf,
    maintenance: Arc<MaintenanceState>,
    migration_done: Arc<OnceLock<()>>,
    /// When set, `create_cas_file` writes directly to the final
    /// content-addressed path instead of using atomic publication. The paired
    /// lock file remains owned by every clone of this state, so detached
    /// blocking imports cannot outlive the exclusive store lock that makes
    /// direct writes safe.
    fast_path: Arc<AtomicBool>,
    fast_path_lock: Arc<Mutex<Option<std::fs::File>>>,
    copies: Arc<copies::Copies>,
    health: Arc<Health>,
}

/// What an install knows of the state its store is in.
struct Health {
    opened: std::time::SystemTime,
    suspects: OnceLock<Suspects>,
    /// Whether a file of the store had other bytes than its name says.
    was_damaged: AtomicBool,
}

enum Suspects {
    All,
    Named(BTreeSet<String>),
}

impl Default for Health {
    fn default() -> Self {
        Self {
            opened: std::time::SystemTime::now(),
            suspects: OnceLock::new(),
            was_damaged: AtomicBool::new(false),
        }
    }
}

impl Store {
    /// Open the store at the platform default location (see
    /// [`dirs::store_dir`] and [`dirs::cache_dir`]).
    ///
    /// aube's own CLI resolves `storeDir` / `cacheDir` /
    /// `globalVirtualStoreDir` first and goes through [`Store::with_dirs`];
    /// this is the entry point for embedders that just want the same
    /// directories a default install would use.
    pub fn default_location() -> Result<Self, Error> {
        let root = dirs::store_dir().ok_or(Error::NoHome)?;
        let cache_dir = dirs::cache_dir().ok_or(Error::NoHome)?;
        Ok(Self::with_dirs(root, cache_dir))
    }

    /// Open the store with an explicit CAS root, keeping the platform
    /// cache dir for the global virtual store and packument caches.
    /// Equivalent to `with_dirs(root, dirs::cache_dir())`.
    pub fn with_root(root: PathBuf) -> Result<Self, Error> {
        let cache_dir = dirs::cache_dir().ok_or(Error::NoHome)?;
        Ok(Self::with_dirs(root, cache_dir))
    }

    /// Open the store with an explicit CAS root and cache dir. Used when
    /// a user overrides `storeDir` (the CAS) and/or `cacheDir` (the
    /// global virtual store + packument caches); the two are independent
    /// settings, but the global virtual store hardlinks out of the CAS,
    /// so a caller pointing them at different volumes gives up the
    /// hardlink fast path.
    ///
    /// `root` is the CAS shard directory (`<storeDir>/v1/files`), not the
    /// user-facing store dir. The global virtual store lands under
    /// `cache_dir` unless [`Store::with_virtual_store_dir`] moves it.
    ///
    /// Infallible by construction: unlike [`with_root`] / [`default_location`]
    /// it resolves no HOME/XDG path of its own, so the embedded install
    /// pipeline can honor a configured `storeDir` in an environment with no
    /// HOME (a stripped test env, a minimal container).
    pub fn with_dirs(root: PathBuf, cache_dir: PathBuf) -> Self {
        Self {
            root,
            read_fallback: None,
            virtual_store_dir: cache_dir.join(aube_util::embedder().virtual_store_subdir),
            cache_dir,
            maintenance: Arc::new(MaintenanceState::default()),
            migration_done: Arc::new(OnceLock::new()),
            fast_path: Arc::new(AtomicBool::new(false)),
            fast_path_lock: Arc::new(Mutex::new(None)),
            copies: Arc::default(),
            health: Arc::default(),
        }
    }

    /// Point the global virtual store somewhere other than
    /// `<cache_dir>/<embedder virtual-store subdir>` (the
    /// `globalVirtualStoreDir` setting). The path is used verbatim.
    #[must_use]
    pub fn with_virtual_store_dir(mut self, dir: PathBuf) -> Self {
        self.virtual_store_dir = dir;
        self
    }

    /// Read through to a second CAS root (`<store>/v1/files`) when this
    /// store lacks a file or index. Nothing is ever written there.
    #[must_use]
    pub fn with_read_fallback(mut self, root: PathBuf) -> Self {
        self.read_fallback = Some(root);
        self
    }

    /// Prefer `primary` if it exists; else the same relative location under
    /// the read fallback if THAT exists; else `primary`, so a miss writes to
    /// this store. `rel` is the path relative to the CAS root's parent
    /// (`v1/`), which covers both `files/<shard>/<rest>` and `index/...`.
    fn read_through(&self, primary: PathBuf, rel: &Path) -> PathBuf {
        if primary.exists() {
            return primary;
        }
        match &self.read_fallback {
            Some(fallback) => {
                let candidate = fallback.parent().unwrap_or(fallback).join(rel);
                if candidate.exists() {
                    candidate
                } else {
                    primary
                }
            }
            None => primary,
        }
    }

    /// Open the store at a specific path (cache dir derived from store root).
    /// Used by tests that need a fully isolated layout; production code
    /// should prefer `with_dirs`.
    pub fn at(root: PathBuf) -> Self {
        let cache_dir = root.parent().unwrap_or(&root).join(CACHE_DIR_NAME);
        Self {
            root,
            read_fallback: None,
            virtual_store_dir: cache_dir.join(aube_util::embedder().virtual_store_subdir),
            cache_dir,
            maintenance: Arc::new(MaintenanceState::default()),
            migration_done: Arc::new(OnceLock::new()),
            fast_path: Arc::new(AtomicBool::new(false)),
            fast_path_lock: Arc::new(Mutex::new(None)),
            copies: Arc::default(),
            health: Arc::default(),
        }
    }

    /// Enable the direct-write fast path for CAS imports. Bypasses
    /// the tempfile + persist_noclobber pattern and writes straight to
    /// the final content-addressed path, saving ~80µs/file on APFS. The
    /// `lock` MUST already hold the store's exclusive install lock. The
    /// store takes ownership so the lock remains held until all clones used
    /// by blocking imports are dropped.
    pub fn enable_fast_path(&self, lock: std::fs::File) {
        *self
            .fast_path_lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(lock);
        self.fast_path.store(true, Ordering::Release);
    }

    /// Have the files of every package compared with their hashes when an
    /// install looks for it in the store.
    pub fn suspect_all(&self) {
        let _ = self.health.suspects.set(Suspects::All);
    }

    /// [`Self::suspect_all`] for the packages in `names` alone.
    pub fn suspect(&self, names: BTreeSet<String>) {
        let _ = self.health.suspects.set(Suspects::Named(names));
    }

    pub fn is_suspect(&self, name: &str) -> bool {
        match self.health.suspects.get() {
            Some(Suspects::All) => true,
            Some(Suspects::Named(names)) => names.contains(name),
            None => false,
        }
    }

    /// Whether a file was found with other bytes than its name says, and written anew.
    pub fn was_damaged(&self) -> bool {
        self.health.was_damaged.load(Ordering::Relaxed)
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// The store-version directory containing `files/` and `index/`.
    ///
    /// For the default layout this is `<storeDir>/v1/` (parent of
    /// `root`, which is the `files/` subdir). Matches the granularity
    /// of `pnpm store path` — a single cache-mount or backup covering
    /// this directory captures both the CAS shards and the cached
    /// package indexes, so they cannot drift apart.
    ///
    /// Falls back to `root` itself when `root` has no parent (only
    /// possible at the filesystem root, which is never a real store).
    pub fn store_v1_dir(&self) -> PathBuf {
        self.root
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| self.root.clone())
    }

    /// Directory for cached package indexes. Lives next to `files/`
    /// at `<v1_dir>/index/` so the whole store is one mount/backup
    /// unit. Public so introspection commands (`aube find-hash`,
    /// `aube store status`, `aube store prune`) can walk it directly.
    pub fn index_dir(&self) -> PathBuf {
        self.store_v1_dir().join(INDEX_SUBDIR)
    }

    /// Legacy index location at `$XDG_CACHE_HOME/aube/index/`, where
    /// aube wrote cached package indexes before they were moved next
    /// to the CAS files. Used only by [`migrate_legacy_index_dir`]; new
    /// code should always go through [`index_dir`].
    pub fn legacy_index_dir(&self) -> PathBuf {
        self.cache_dir.join(INDEX_SUBDIR)
    }

    /// Whether opening this store for writes would migrate the legacy index.
    pub fn legacy_index_migration_needed(&self) -> bool {
        self.legacy_index_dir().exists() && !self.index_dir().exists()
    }

    /// One-shot migration from the legacy XDG-cache index location to
    /// the in-store `v1/index/` directory. Runs when the store first prepares
    /// for a write, after its shared maintenance lease is acquired.
    ///
    /// The legacy location was a footgun under Docker BuildKit cache
    /// mounts: users would mount the CAS files dir, the indexes would
    /// silently land on the image layer instead, and the next install
    /// would hit `MissingStoreFile` on every package whose CAS shards
    /// the cache mount dropped. Co-locating index with files matches
    /// pnpm's grouping and removes the drift class entirely.
    ///
    /// Best-effort: a same-filesystem rename is one syscall; on
    /// `EXDEV` (cache dir and store dir on different filesystems, e.g.
    /// tmpfs cache + persistent data) we fall back to a recursive
    /// copy + remove. Either failure logs a warning and proceeds —
    /// the worst-case is re-fetching tarballs on the next install,
    /// which is what would have happened without the migration anyway.
    fn migrate_legacy_index_dir(&self) {
        let legacy = self.legacy_index_dir();
        let new = self.index_dir();
        if !legacy.exists() || new.exists() {
            return;
        }
        if let Some(parent) = new.parent()
            && let Err(e) = std::fs::create_dir_all(parent)
        {
            warn!(
                "failed to create {} for index migration: {e}",
                parent.display()
            );
            return;
        }
        if std::fs::rename(&legacy, &new).is_ok() {
            debug!(
                "migrated cached indexes from {} to {}",
                legacy.display(),
                new.display()
            );
            return;
        }
        // Rename lost (cross-FS, or a concurrent process already won
        // the race). If `legacy` is gone, a concurrent process already
        // migrated successfully — leave `new` alone.
        if !legacy.exists() {
            return;
        }
        // Cross-filesystem rename (cache dir on tmpfs, data dir on a
        // persistent FS — common in containers) or any other rename
        // failure: fall back to recursive copy + remove.
        if let Err(e) = copy_dir_recursive(&legacy, &new) {
            warn!(
                "failed to migrate cached indexes from {} to {}: {e}; will be rebuilt on next install",
                legacy.display(),
                new.display()
            );
            // Only roll back `new` if `legacy` is still here — meaning
            // we own the half-copied content and have a recovery
            // path (next install re-fetches). If `legacy` is also gone,
            // a concurrent rename succeeded between our two checks and
            // `new` holds that process's valid data; removing it would
            // silently delete the only good copy.
            if legacy.exists() {
                let _ = std::fs::remove_dir_all(&new);
            }
            return;
        }
        if let Err(e) = std::fs::remove_dir_all(&legacy) {
            warn!(
                "migrated indexes to {} but failed to remove old {}: {e}",
                new.display(),
                legacy.display()
            );
        }
    }

    pub fn maintenance_lock_path(&self) -> PathBuf {
        self.store_v1_dir().join(MAINTENANCE_LOCK_FILE)
    }

    fn open_maintenance_lock(&self) -> Result<std::fs::File, Error> {
        let path = self.maintenance_lock_path();
        let Some(parent) = path.parent() else {
            return Err(Error::Io(
                path,
                std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "store maintenance lock has no parent",
                ),
            ));
        };
        std::fs::create_dir_all(parent).map_err(|e| Error::Io(parent.to_path_buf(), e))?;
        // Readable: a shared lock on Linux NFS is a byte-range read lock,
        // which a write-only descriptor cannot take (EBADF).
        std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(&path)
            .map_err(|e| Error::Io(path, e))
    }

    /// Acquire the shared writer lease and perform any pending legacy-index
    /// migration. The lease is retained by this `Store` and all of its clones.
    pub fn prepare_for_write(&self) -> Result<(), Error> {
        // `migration_done` is set only after the shared lease has been stored
        // in `maintenance.shared` and migration has completed. Once visible,
        // the Arc-owned lease remains live for every Store clone, so hot CAS
        // and index writes can skip the maintenance mutex entirely.
        if self.migration_done.get().is_some() {
            return Ok(());
        }
        let mut shared = self.maintenance.shared.lock().map_err(|_| {
            Error::Io(
                self.maintenance_lock_path(),
                std::io::Error::other("store maintenance lock state is poisoned"),
            )
        })?;
        if shared.is_none() {
            let file = self.open_maintenance_lock()?;
            file.lock_shared()
                .map_err(|e| Error::Io(self.maintenance_lock_path(), e))?;
            *shared = Some(file);
        }
        drop(shared);
        self.migration_done.get_or_init(|| {
            self.migrate_legacy_index_dir();
        });
        Ok(())
    }

    /// Acquire an exclusive lease for a complete prune plan/apply operation.
    pub fn lock_for_maintenance(&self) -> Result<StoreMaintenanceGuard, Error> {
        let shared = self.maintenance.shared.lock().map_err(|_| {
            Error::Io(
                self.maintenance_lock_path(),
                std::io::Error::other("store maintenance lock state is poisoned"),
            )
        })?;
        if shared.is_some() {
            return Err(Error::Io(
                self.maintenance_lock_path(),
                std::io::Error::new(
                    std::io::ErrorKind::WouldBlock,
                    "this Store already holds a writer lease",
                ),
            ));
        }
        let file = self.open_maintenance_lock()?;
        // An install keeps its lease while its scripts run. A prune started by
        // one of them would wait for the install, which waits for the script.
        if aube_util::tree_lock::inside_a_script()
            && matches!(file.try_lock(), Err(std::fs::TryLockError::WouldBlock))
        {
            return Err(Error::Io(
                self.maintenance_lock_path(),
                std::io::Error::new(
                    std::io::ErrorKind::WouldBlock,
                    "a script of a running install cannot prune the store",
                ),
            ));
        }
        file.lock()
            .map_err(|e| Error::Io(self.maintenance_lock_path(), e))?;
        Ok(StoreMaintenanceGuard(file))
    }

    /// Apply the legacy-index migration while an exclusive maintenance lease
    /// is held. Used by real prune after its candidate plan is complete.
    pub fn migrate_legacy_index_for_maintenance(&self, _guard: &StoreMaintenanceGuard) {
        self.migrate_legacy_index_dir();
    }

    /// Directory for the global virtual store (materialized packages).
    /// `<cacheDir>/<leaf>/` unless `globalVirtualStoreDir` moved it, so it
    /// follows `cacheDir` by default.
    ///
    /// The default leaf name is the active embedder's [`virtual_store_subdir`]
    /// — `virtual-store` for standalone aube, an embedder's own name otherwise
    /// (nub: `store`) — so the shared store follows the host's naming.
    ///
    /// [`virtual_store_subdir`]: aube_util::Embedder::virtual_store_subdir
    pub fn virtual_store_dir(&self) -> PathBuf {
        self.virtual_store_dir.clone()
    }

    /// Registry of projects installed against the global virtual store.
    /// See [`PROJECTS_SUBDIR`] for why it lives inside the store.
    pub fn projects_dir(&self) -> PathBuf {
        self.virtual_store_dir.join(PROJECTS_SUBDIR)
    }

    /// Advisory lock serializing a store sweep against in-flight installs.
    ///
    /// The linker publishes a virtual-store entry under its FINAL name in
    /// its step 1 (`place_materialized_entry` renames off a `.tmp-` name)
    /// and only creates the project symlinks pointing at it in step 2. In
    /// that window the entry is reachable from nothing, so an unsynchronized
    /// sweep would delete a directory the running install is about to link —
    /// and the install would then symlink at nothing and still exit 0.
    ///
    /// **No exclusive taker remains.** `store prune` now excludes installs
    /// through [`Self::lock_for_maintenance`] and `.maintenance.lock`, which
    /// every store writer takes shared via [`Self::prepare_for_write`], so
    /// `.gc.lock` has shared holders only and the acquisitions below always
    /// succeed immediately.
    ///
    /// Distinct from the existing `.install.lock`, which cannot serve here:
    /// it is macOS-only and a `try_lock` whose failure path deliberately
    /// continues, because it gates a CAS write optimization rather than
    /// correctness.
    fn gc_lock_file(&self) -> Option<std::fs::File> {
        let dir = self.store_v1_dir();
        std::fs::create_dir_all(&dir).ok()?;
        // Readable, for the same NFS reason as `open_maintenance_lock`.
        std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(dir.join(".gc.lock"))
            .ok()
    }

    /// Take the sweep lock SHARED for the duration of a link phase. Nothing
    /// takes `.gc.lock` exclusively any more, so the wait path below is
    /// currently unreachable.
    ///
    /// `on_wait` runs if the lock is not immediately available, before the
    /// blocking acquire. Without it an install just stalls with no output and
    /// then reports the waiting time as its own work — measured at 24 s of
    /// silence against a held lock, ending in `✓ resolved 2 · reused 2 in
    /// 24.0s`.
    ///
    /// Returns the guard; drop it to release. `None` means the lock could
    /// not be taken at all (a filesystem without advisory locks), in which
    /// case the caller proceeds unsynchronized — the same posture
    /// `.install.lock` already takes, and the alternative is failing an
    /// install over a lock file.
    pub fn lock_for_link_with(&self, on_wait: impl FnOnce()) -> Option<std::fs::File> {
        let file = self.gc_lock_file()?;
        match file.try_lock_shared() {
            Ok(()) => return Some(file),
            Err(std::fs::TryLockError::WouldBlock) => on_wait(),
            Err(std::fs::TryLockError::Error(_)) => return None,
        }
        file.lock_shared().ok()?;
        Some(file)
    }

    /// [`Self::lock_for_link_with`] with no wait notice. For callers whose
    /// critical section is a single file write, where a wait is imperceptible.
    pub fn lock_for_link(&self) -> Option<std::fs::File> {
        self.lock_for_link_with(|| {})
    }

    /// Root of the per-package *extracted-tree* tier, a sibling of the
    /// CAS `files/` dir at `<v1_dir>/trees/`. Each entry is a real,
    /// fully-materialized package directory (every file reflinked from
    /// the CAS) keyed by [`tree_key`] — the linker's virtual-store subdir
    /// name plus a digest of the package's file content. It
    /// exists solely as a single-`clonefile(2)` clone *source* for the
    /// macOS whole-dir materialization fast path: the kernel clones the
    /// whole tree in one syscall instead of the linker reflinking each
    /// file individually. Lives next to `files/` so one store
    /// mount/backup/prune unit covers the CAS, the cached indexes, and
    /// the trees together. Empty/absent on platforms that never build
    /// the tier (everything but macOS+APFS), where the linker keeps its
    /// per-file path unchanged.
    pub fn trees_dir(&self) -> PathBuf {
        self.store_v1_dir().join(TREES_SUBDIR)
    }

    /// On-disk path of the extracted tree for `tree_key` (see
    /// [`tree_key`] — a single filesystem-safe path component). The tree
    /// root *is* the package root: files sit at the same relative
    /// layout they'd have under `<entry>/node_modules/<name>/`.
    pub fn tree_path(&self, tree_key: &str) -> PathBuf {
        self.trees_dir().join(tree_key)
    }

    /// Directory for cached packument metadata (abbreviated/corgi format).
    /// Versioned so we can bump the schema without breaking old caches —
    /// old caches at older versions stay around until manually pruned.
    pub fn packument_cache_dir(&self) -> PathBuf {
        self.cache_dir.join(PACKUMENT_CACHE_SUBDIR)
    }

    /// Directory for cached *full* packument JSON (non-corgi) used by
    /// human-facing commands like `aube view` that need fields the resolver
    /// doesn't parse (`description`, `repository`, `license`, `keywords`,
    /// `maintainers`). Separate from `packument_cache_dir` because the
    /// corgi and full responses have different shapes.
    pub fn packument_full_cache_dir(&self) -> PathBuf {
        self.cache_dir.join(PACKUMENT_FULL_CACHE_SUBDIR)
    }

    /// Get the path to a file in the store by its hex hash. A READ path: it
    /// resolves to the read fallback when only that holds the file. Writers
    /// use [`Self::write_path_from_hex`], which never leaves this store.
    pub fn file_path_from_hex(&self, hex_hash: &str) -> PathBuf {
        let primary = self.write_path_from_hex(hex_hash);
        if self.read_fallback.is_none() {
            return primary;
        }
        let (shard, rest) = hex_hash.split_at(2);
        let files_leaf = self.root.file_name().map(PathBuf::from).unwrap_or_default();
        self.read_through(primary, &files_leaf.join(shard).join(rest))
    }

    /// Where a NEW CAS entry for `hex_hash` is created: always under this
    /// store's own root. The read fallback is a store this process may not
    /// write, so no create, temp file, or marker may ever be aimed at it.
    pub(crate) fn write_path_from_hex(&self, hex_hash: &str) -> PathBuf {
        let (shard, rest) = hex_hash.split_at(2);
        self.root.join(shard).join(rest)
    }

    /// The read fallback's copy of `hex_hash` when it holds those `len`
    /// bytes, so an import can share it instead of duplicating the bytes
    /// into this store. `None` without a fallback or on a miss.
    pub(crate) fn fallback_file(&self, hex_hash: &str, len: u64) -> Option<PathBuf> {
        let fallback = self.read_fallback.as_ref()?;
        let (shard, rest) = hex_hash.split_at(2);
        let candidate = fallback.join(shard).join(rest);
        self.holds(&candidate, len).then_some(candidate)
    }
}

/// `Error::Io`'s message. A permission denial on a store path is almost
/// always the store location, not the file — a sandbox or a store on a
/// read-only mount — so it names the remedy (`store-dir`) and, when a coding
/// agent's sandbox is detected, the sandbox; a bare "Operation not permitted"
/// on a CAS temp path sent users hunting in the wrong place.
fn io_error_message(path: &Path, e: &std::io::Error) -> String {
    match e.kind() {
        std::io::ErrorKind::PermissionDenied | std::io::ErrorKind::ReadOnlyFilesystem => {
            let sandbox = aube_util::agent_sandbox::detect()
                .map(|s| format!(", or rerun the command outside the {} sandbox", s.label()))
                .unwrap_or_default();
            format!(
                "store is not writable at {}: {e} — set `store-dir` in .npmrc to a writable location{sandbox}",
                path.display()
            )
        }
        _ => format!("I/O error at {}: {e}", path.display()),
    }
}

#[derive(Debug, thiserror::Error, miette::Diagnostic)]
#[non_exhaustive]
pub enum Error {
    #[error("HOME environment variable not set")]
    #[diagnostic(code(ERR_AUBE_NO_HOME))]
    NoHome,
    #[error("{}", io_error_message(.0, .1))]
    Io(PathBuf, std::io::Error),
    #[error("file error: {0}")]
    Xx(String),
    #[error("tarball extraction error: {0}")]
    #[diagnostic(code(ERR_AUBE_TARBALL_EXTRACT))]
    Tar(String),
    #[error("integrity verification failed: {0}")]
    #[diagnostic(code(ERR_AUBE_TARBALL_INTEGRITY))]
    Integrity(String),
    #[error("package.json content mismatch: tarball declares {actual}")]
    #[diagnostic(code(ERR_AUBE_PKG_CONTENT_MISMATCH))]
    PkgContentMismatch { actual: String },
    #[error("git error: {0}")]
    #[diagnostic(code(ERR_AUBE_GIT_ERROR))]
    Git(String),
    /// The repository answered, and none of its branches and tags lead to the commit.
    #[error("git error: {url} has no commit {commit}")]
    #[diagnostic(code(ERR_AUBE_GIT_ERROR))]
    GitCommitMissing { url: String, commit: String },
    #[error("offline: {0} is not available in the local cache")]
    #[diagnostic(code(ERR_AUBE_OFFLINE))]
    Offline(String),
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git::read_codeload_integrity;
    use aube_util::NetworkMode::{Offline, Online};

    #[test]
    fn git_ref_is_found_in_pnpm_order() {
        let refs = "1111111\tHEAD\n\
                    2222222\trefs/heads/main\n\
                    3333333\trefs/pull/7/head\n\
                    4444444\trefs/tags/v1.0.0\n\
                    5555555\trefs/tags/v1.0.0^{}\n\
                    6666666\trefs/heads/v1.0.0\n";
        let find = |want| crate::git::find_ref(refs, want, TagId::Commit);
        assert_eq!(find("HEAD").as_deref(), Some("1111111"));
        assert_eq!(find("refs/heads/main").as_deref(), Some("2222222"));
        assert_eq!(find("pull/7/head").as_deref(), Some("3333333"));
        // A tag beats a branch of the same name, by the commit it points
        // at, however the tag is spelled.
        for want in ["v1.0.0", "tags/v1.0.0", "refs/tags/v1.0.0"] {
            assert_eq!(find(want).as_deref(), Some("5555555"), "{want}");
        }
        assert_eq!(find("main").as_deref(), Some("2222222"));
        let own = |want| crate::git::find_ref(refs, want, TagId::Own);
        assert_eq!(own("v1.0.0").as_deref(), Some("4444444"));
        assert_eq!(own("main").as_deref(), Some("2222222"));
        // A full ref name reaches the branch the same-named tag shadows.
        assert_eq!(find("refs/heads/v1.0.0").as_deref(), Some("6666666"));
        assert_eq!(find("missing"), None);
    }

    /// Construct a Store with explicit root + cache_dir, bypassing the
    /// XDG resolution path. Test-only so the migration test can drive
    /// `migrate_legacy_index_dir` against a fully isolated layout
    /// without touching env vars or process-global state.
    fn store_for_migration_test(root: PathBuf, cache_dir: PathBuf) -> Store {
        Store {
            root,
            read_fallback: None,
            virtual_store_dir: cache_dir.join(aube_util::embedder().virtual_store_subdir),
            cache_dir,
            maintenance: Arc::new(MaintenanceState::default()),
            migration_done: Arc::new(OnceLock::new()),
            fast_path: Arc::new(AtomicBool::new(false)),
            fast_path_lock: Arc::new(Mutex::new(None)),
            copies: Arc::default(),
            health: Arc::default(),
        }
    }

    #[test]
    fn fast_path_lock_lives_until_last_store_clone_drops() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("v1/files");
        std::fs::create_dir_all(&root).unwrap();
        let lock_path = tmp.path().join("v1/.install.lock");
        let lock = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&lock_path)
            .unwrap();
        lock.try_lock().unwrap();

        let store = Store::at(root);
        store.enable_fast_path(lock);
        let blocking_import_store = store.clone();
        drop(store);

        let contender = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&lock_path)
            .unwrap();
        assert!(matches!(
            contender.try_lock(),
            Err(std::fs::TryLockError::WouldBlock)
        ));

        drop(blocking_import_store);
        contender.try_lock().unwrap();
    }

    /// A nested install meets a half-written entry while its parent holds the
    /// install lock and waits for it, so an importer that waits for that lock
    /// hangs both for good.
    #[test]
    fn half_written_entry_is_replaced_while_another_install_holds_the_lock() {
        use std::io::Write;

        let tmp = tempfile::tempdir().unwrap();
        let store = Store::at(tmp.path().join("v1/files"));
        store.ensure_shards_exist().unwrap();
        let lock = std::fs::File::create(tmp.path().join("v1/.install.lock")).unwrap();
        lock.try_lock().unwrap();

        type Import = fn(&Store, &[u8]) -> Result<StoredFile, Error>;
        let importers: [(&str, Import); 2] = [
            ("buffered", |store, content| {
                store.import_bytes(content, false)
            }),
            ("streamed", |store, content| {
                let mut temp = tempfile::NamedTempFile::new_in(store.root()).unwrap();
                temp.write_all(content).unwrap();
                store.import_hashed_tempfile(temp, blake3_hex(content), content.len() as u64, false)
            }),
        ];
        for (name, import) in importers {
            let content = format!("{name}: every byte of this entry").into_bytes();
            let path = store.file_path_from_hex(&blake3_hex(&content));
            let mut direct_writer = std::fs::File::create_new(&path).unwrap();
            direct_writer.write_all(&content[..1]).unwrap();

            let (done, finished) = std::sync::mpsc::channel();
            let (importer, bytes) = (store.clone(), content.clone());
            std::thread::spawn(move || done.send(import(&importer, &bytes).map(|_| ())));
            finished
                .recv_timeout(std::time::Duration::from_secs(10))
                .unwrap_or_else(|_| panic!("{name} import waited for the install lock"))
                .unwrap();
            assert_eq!(std::fs::read(&path).unwrap(), content, "{name} import");

            direct_writer.write_all(&content[1..]).unwrap();
            assert_eq!(
                std::fs::read(&path).unwrap(),
                content,
                "{name}: the direct writer finishing late must not disturb the entry"
            );
        }
    }

    /// The lock holder and another install can start healing one torn entry at
    /// once. Neither may fail, nor lose the entry after its import succeeded.
    #[test]
    fn two_installs_healing_one_torn_entry_both_succeed() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("v1/files");
        let lock_holder = Store::at(root.clone());
        lock_holder.ensure_shards_exist().unwrap();
        let lock = std::fs::File::create(tmp.path().join("v1/.install.lock")).unwrap();
        lock.try_lock().unwrap();
        lock_holder.enable_fast_path(lock);
        let other = Store::at(root);

        for round in 0..500 {
            let content = format!("round {round}: every byte of this entry").into_bytes();
            let path = other.file_path_from_hex(&blake3_hex(&content));
            std::fs::write(&path, &content[..1]).unwrap();
            let start = std::sync::Barrier::new(2);
            std::thread::scope(|scope| {
                for (name, store) in [("lock holder", &lock_holder), ("other install", &other)] {
                    let (start, content, path) = (&start, &content, &path);
                    scope.spawn(move || {
                        start.wait();
                        store
                            .import_bytes(content, false)
                            .unwrap_or_else(|e| panic!("round {round}, {name}: {e}"));
                        assert_eq!(
                            &std::fs::read(path).unwrap(),
                            content,
                            "round {round}, {name}"
                        );
                    });
                }
            });
        }
    }

    /// Fill `path` with `content` as something did an hour ago.
    fn damage(path: &Path, content: &[u8]) {
        std::fs::write(path, content).unwrap();
        let before = std::time::SystemTime::now() - std::time::Duration::from_secs(3600);
        let file = std::fs::File::options().write(true).open(path).unwrap();
        file.set_modified(before).unwrap();
    }

    #[test]
    fn an_entry_with_other_bytes_is_written_anew_beside_the_links_to_it() {
        use std::io::Write;

        type Import = fn(&Store, &[u8]) -> Result<StoredFile, Error>;
        let importers: [(&str, Import); 2] = [
            ("buffered", |store, content| {
                store.import_bytes(content, false)
            }),
            ("streamed", |store, content| {
                let mut temp = tempfile::NamedTempFile::new_in(store.root()).unwrap();
                temp.write_all(content).unwrap();
                store.import_hashed_tempfile(temp, blake3_hex(content), content.len() as u64, false)
            }),
        ];
        for (name, import) in importers {
            let tmp = tempfile::tempdir().unwrap();
            let store = Store::at(tmp.path().join("v1/files"));
            store.ensure_shards_exist().unwrap();
            let path = import(&store, b"as published").unwrap().store_path;
            let in_a_project = tmp.path().join("index.js");
            std::fs::hard_link(&path, &in_a_project).unwrap();
            damage(&path, b"as patched!!");

            assert!(!store.was_damaged(), "{name}");
            assert_eq!(import(&store, b"as published").unwrap().store_path, path);
            assert_eq!(std::fs::read(&path).unwrap(), b"as published", "{name}");
            assert_eq!(
                std::fs::read(&in_a_project).unwrap(),
                b"as patched!!",
                "{name}"
            );
            assert!(store.was_damaged(), "{name}");
        }
    }

    #[test]
    fn with_dirs_never_needs_home() {
        // The embedded install pipeline resolves both the store root and the
        // cache dir itself (with a $TMPDIR fallback) and hands them in, so a
        // configured storeDir is honored even with no HOME in the env — e.g.
        // pnpm's own test harness strips HOME. `with_root`/`default_location`
        // would have aborted with `NoHome`; this ctor must not — it is
        // infallible precisely so it can't.
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("store/v1/files");
        let cache_dir = tmp.path().join("cache");
        let store = Store::with_dirs(root.clone(), cache_dir.clone());
        assert_eq!(store.root(), root);
        assert_eq!(store.index_dir(), tmp.path().join("store/v1/index"));
    }

    #[test]
    fn migrate_legacy_index_dir_relocates_files_and_subdirs() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("data/aube/store/v1/files");
        let cache_dir = tmp.path().join("cache/aube");
        std::fs::create_dir_all(&root).unwrap();
        let legacy_index = cache_dir.join("index");
        let legacy_shard = legacy_index.join("0123456789abcdef");
        std::fs::create_dir_all(&legacy_shard).unwrap();
        std::fs::write(legacy_index.join("foo@1.0.0.json"), b"{\"index\":\"a\"}").unwrap();
        std::fs::write(legacy_shard.join("bar@2.0.0.json"), b"{\"index\":\"b\"}").unwrap();

        let store = store_for_migration_test(root.clone(), cache_dir.clone());
        store.migrate_legacy_index_dir();

        let new_index = store.index_dir();
        assert!(new_index.exists(), "new index dir must exist");
        assert_eq!(
            std::fs::read(new_index.join("foo@1.0.0.json")).unwrap(),
            b"{\"index\":\"a\"}",
            "integrity-less entry must migrate"
        );
        assert_eq!(
            std::fs::read(new_index.join("0123456789abcdef/bar@2.0.0.json")).unwrap(),
            b"{\"index\":\"b\"}",
            "integrity-keyed shard subdir must migrate"
        );
        assert!(
            !legacy_index.exists(),
            "legacy index dir must be removed after a successful migration"
        );
    }

    #[test]
    fn migrate_legacy_index_dir_is_a_noop_when_new_dir_exists() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("data/aube/store/v1/files");
        let cache_dir = tmp.path().join("cache/aube");
        std::fs::create_dir_all(&root).unwrap();
        let legacy_index = cache_dir.join("index");
        std::fs::create_dir_all(&legacy_index).unwrap();
        std::fs::write(legacy_index.join("foo@1.0.0.json"), b"old").unwrap();

        let store = store_for_migration_test(root.clone(), cache_dir.clone());
        // Pre-existing new-location entry must not be clobbered.
        std::fs::create_dir_all(store.index_dir()).unwrap();
        std::fs::write(store.index_dir().join("keep.json"), b"new").unwrap();

        store.migrate_legacy_index_dir();

        assert!(
            legacy_index.exists(),
            "legacy dir must stay untouched when new dir already exists"
        );
        assert_eq!(
            std::fs::read(store.index_dir().join("keep.json")).unwrap(),
            b"new",
            "existing new-location content must not be overwritten"
        );
        assert!(
            !store.index_dir().join("foo@1.0.0.json").exists(),
            "no copy must happen — migration only runs when new dir is absent"
        );
    }

    #[test]
    fn migrate_legacy_index_dir_is_a_noop_when_legacy_absent() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("data/aube/store/v1/files");
        let cache_dir = tmp.path().join("cache/aube");
        std::fs::create_dir_all(&root).unwrap();

        let store = store_for_migration_test(root, cache_dir);
        store.migrate_legacy_index_dir();

        assert!(
            !store.index_dir().exists(),
            "migration must not create an empty new dir when there's nothing to migrate"
        );
    }

    #[test]
    fn maintenance_lock_waits_for_writer_lease() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("store/v1/files");
        let cache = tmp.path().join("cache");
        let writer = Store::with_dirs(root.clone(), cache.clone());
        writer.prepare_for_write().unwrap();

        let maintenance = Store::with_dirs(root, cache);
        let (tx, rx) = std::sync::mpsc::channel();
        let handle = std::thread::spawn(move || {
            let guard = maintenance.lock_for_maintenance().unwrap();
            tx.send(()).unwrap();
            drop(guard);
        });
        assert!(
            rx.recv_timeout(std::time::Duration::from_millis(50))
                .is_err(),
            "maintenance must wait while a writer lease is live"
        );
        drop(writer);
        rx.recv_timeout(std::time::Duration::from_secs(2))
            .expect("maintenance should proceed after the writer exits");
        handle.join().unwrap();
    }

    /// Linux NFS emulates flock() with byte-range locks, and a shared lock
    /// is a read lock, which a write-only descriptor cannot take (EBADF).
    /// Local flock ignores the access mode, so this asserts on the
    /// descriptors rather than on a successful lock.
    #[test]
    fn shared_lock_files_open_readable() {
        use std::io::Read;
        let tmp = tempfile::tempdir().unwrap();
        let store = Store::with_dirs(tmp.path().join("store/v1/files"), tmp.path().join("cache"));
        for (name, file) in [
            (".maintenance.lock", store.open_maintenance_lock().ok()),
            (".gc.lock", store.gc_lock_file()),
        ] {
            let mut file = file.unwrap_or_else(|| panic!("{name} should open"));
            if let Err(e) = file.read_to_end(&mut Vec::new()) {
                panic!("{name} must be opened readable: {e}");
            }
        }
    }

    #[test]
    fn store_v1_dir_is_parent_of_files() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("data/aube/store/v1/files");
        let cache_dir = tmp.path().join("cache/aube");
        let store = store_for_migration_test(root.clone(), cache_dir);
        assert_eq!(store.store_v1_dir(), root.parent().unwrap());
        assert_eq!(store.index_dir(), root.parent().unwrap().join("index"));
    }

    #[test]
    fn git_commit_matches_abbreviated_sha() {
        assert!(git_commit_matches(
            "98e8ff1da1a89f93d1397a24d7413ed15421c139",
            "98e8ff1"
        ));
        assert!(!git_commit_matches(
            "98e8ff1da1a89f93d1397a24d7413ed15421c139",
            "98e8ff2"
        ));
        assert!(!git_commit_matches(
            "98e8ff1da1a89f93d1397a24d7413ed15421c139",
            "main"
        ));
    }

    #[test]
    fn test_integrity_to_hex() {
        let integrity = "sha512-AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA==";
        let result = integrity_to_hex(integrity);
        assert!(result.is_some());
        let hex = result.unwrap();
        assert_eq!(hex.len(), 128);
        assert!(hex.chars().all(|c| c == '0'));
    }

    #[test]
    fn test_integrity_to_hex_invalid() {
        assert!(integrity_to_hex("md5-abc").is_none());
        assert!(integrity_to_hex("notahash").is_none());
        assert!(integrity_to_hex("").is_none());
    }

    #[test]
    fn test_integrity_to_hex_sha1() {
        // `co@4.6.0`'s real registry integrity.
        let hex = integrity_to_hex("sha1-bqa989hTrlTMuOR7+gvz+QMfsYQ=").unwrap();
        assert_eq!(hex.len(), 40);
        assert_eq!(hex, "6ea6bdf3d853ae54ccb8e47bfa0bf3f9031fb184");
    }

    #[test]
    fn test_integrity_to_hex_sha256() {
        let hex = integrity_to_hex("sha256-47DEQpj8HBSa+/TImW+5JCeuQeRkm5NMpJWZG3hSuFU=").unwrap();
        assert_eq!(hex.len(), 64);
    }

    #[test]
    fn read_fallback_serves_files_and_indexes_the_primary_lacks() {
        let dir = tempfile::tempdir().unwrap();
        let global = dir.path().join("global/v1/files");
        let local = dir.path().join("local/v1/files");
        let hex = "abcdef1234567890abcdef1234567890";
        let (shard, rest) = hex.split_at(2);
        std::fs::create_dir_all(global.join(shard)).unwrap();
        std::fs::write(global.join(shard).join(rest), b"warm").unwrap();
        let index_rel = PathBuf::from(INDEX_SUBDIR).join("dep@1.0.0.json");
        std::fs::create_dir_all(global.parent().unwrap().join(INDEX_SUBDIR)).unwrap();
        std::fs::write(global.parent().unwrap().join(&index_rel), b"{}").unwrap();

        let store = Store::at(local.clone()).with_read_fallback(global.clone());
        // A file only the fallback holds resolves there; a miss everywhere
        // resolves to the primary, so a write lands in the local store.
        assert_eq!(store.file_path_from_hex(hex), global.join(shard).join(rest));
        assert!(store.file_path_from_hex("ffff0000").starts_with(&local));
        assert_eq!(
            store.index_path("dep", "1.0.0", None).unwrap(),
            global.parent().unwrap().join(&index_rel)
        );
        // Once the primary has its own copy, it wins.
        std::fs::create_dir_all(local.join(shard)).unwrap();
        std::fs::write(local.join(shard).join(rest), b"new").unwrap();
        assert_eq!(store.file_path_from_hex(hex), local.join(shard).join(rest));
    }

    #[test]
    fn import_shares_fallback_content_and_never_writes_toward_the_fallback() {
        let dir = tempfile::tempdir().unwrap();
        let global = dir.path().join("global/v1/files");
        let local = dir.path().join("local/v1/files");
        let warm = b"bytes the global store already holds";
        let seeded = Store::at(global.clone()).import_bytes(warm, false).unwrap();
        // Lock the global shard the way a sandbox would: any create, temp
        // file, or marker aimed at it fails, so a write there cannot hide.
        #[cfg(unix)]
        let shard_dir = seeded.store_path.parent().unwrap().to_path_buf();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&shard_dir, std::fs::Permissions::from_mode(0o555)).unwrap();
        }

        let store = Store::at(local.clone()).with_read_fallback(global.clone());
        let shared = store.import_bytes(warm, false).unwrap();
        assert_eq!(
            shared.store_path, seeded.store_path,
            "warm content is shared, not copied"
        );
        assert!(
            !store.write_path_from_hex(&shared.hex_hash).exists(),
            "no duplicate lands in the local store"
        );
        // An executable import of the same content still shares it; the
        // `-exec` marker is a prune hint, never written toward the fallback.
        let shared_exec = store.import_bytes(warm, true).unwrap();
        assert_eq!(shared_exec.store_path, seeded.store_path);
        assert!(shared_exec.executable);
        assert!(!local.exists(), "sharing writes nothing at all locally");
        // New executable content lands in the local store, marker beside it.
        let fresh = store.import_bytes(b"fresh executable", true).unwrap();
        assert!(
            fresh.store_path.starts_with(&local),
            "{}",
            fresh.store_path.display()
        );
        assert!(PathBuf::from(format!("{}-exec", fresh.store_path.display())).exists());

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&shard_dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
    }

    #[test]
    fn stale_fallback_index_is_a_miss_left_in_place_and_shadowed_by_a_fresh_save() {
        let dir = tempfile::tempdir().unwrap();
        let global = dir.path().join("global/v1/files");
        let local = dir.path().join("local/v1/files");
        let global_store = Store::at(global.clone());
        // A global index whose CAS file is gone.
        let mut stale = PackageIndex::default();
        stale.insert(
            "index.js".to_string(),
            StoredFile {
                hex_hash: "00ff".to_string(),
                store_path: global.join("00").join("ff"),
                executable: false,
                size: Some(3),
            },
        );
        global_store
            .save_index("dep", "1.0.0", None, &stale)
            .unwrap();
        let global_index = global_store.index_dir().join("dep@1.0.0.json");
        assert!(global_index.exists());

        let store = Store::at(local.clone()).with_read_fallback(global.clone());
        assert!(
            store.load_index("dep", "1.0.0", None).is_none(),
            "stale entry is a miss"
        );
        assert!(
            global_index.exists(),
            "a fallback entry is never deleted on staleness"
        );
        assert!(!store.invalidate_cached_index("dep", "1.0.0", None).unwrap());
        assert!(
            global_index.exists(),
            "invalidation touches only the primary"
        );

        // The re-fetch this miss triggers saves into the local store, which
        // then shadows the stale copy on every later read.
        let fresh_file = store.import_bytes(b"abc", false).unwrap();
        let mut fresh = PackageIndex::default();
        fresh.insert("index.js".to_string(), fresh_file);
        store.save_index("dep", "1.0.0", None, &fresh).unwrap();
        assert!(store.index_dir().join("dep@1.0.0.json").exists());
        let loaded = store
            .load_index("dep", "1.0.0", None)
            .expect("fresh index served");
        assert!(loaded["index.js"].store_path.starts_with(&local));
        assert!(store.invalidate_cached_index("dep", "1.0.0", None).unwrap());
        assert!(global_index.exists());
    }

    #[test]
    fn test_file_path_from_hex_sharding() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::at(dir.path().join("files"));

        let path = store.file_path_from_hex("abcdef1234567890");
        // First 2 chars are the shard directory. Use the platform's
        // separator so the test works on Windows as well as Unix.
        let sep = std::path::MAIN_SEPARATOR;
        assert!(path.to_string_lossy().contains(&format!("{sep}ab{sep}")));
        assert!(path.to_string_lossy().ends_with("cdef1234567890"));
    }

    #[test]
    fn test_import_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::at(dir.path().join("files"));

        let content = b"hello world";
        let stored = store.import_bytes(content, false).unwrap();

        assert!(stored.store_path.exists());
        assert_eq!(std::fs::read(&stored.store_path).unwrap(), content);
        assert!(!stored.executable);

        // Importing same content returns same hash (idempotent)
        let stored2 = store.import_bytes(content, false).unwrap();
        assert_eq!(stored.hex_hash, stored2.hex_hash);
    }

    // ---- store-compression gate (AUBE_COMPRESS_STORE) ----------------

    #[test]
    fn parse_compress_store_gate_affirmative_is_default_node_glob() {
        for val in ["1", "true", "on", "yes", ""] {
            let gate = parse_compress_store_gate(val).expect("affirmative → gate");
            assert_eq!(gate.glob(), Some("**/*.node"));
            assert_eq!(gate.size(), None);
        }
    }

    #[test]
    fn parse_compress_store_gate_reads_glob_and_size_directives() {
        let gate = parse_compress_store_gate("glob:**/*.dylib;size:>= 1MB").unwrap();
        assert_eq!(gate.glob(), Some("**/*.dylib"));
        assert!(gate.matches("a/b.dylib", 2_000_000));
        assert!(!gate.matches("a/b.dylib", 500_000));

        // size: alone keeps the default glob.
        let gate = parse_compress_store_gate("size:> 100").unwrap();
        assert_eq!(gate.glob(), Some("**/*.node"));
        assert!(gate.matches("x.node", 200));
        assert!(!gate.matches("x.node", 50));

        // An unrecognized directive falls back to the default gate.
        assert!(parse_compress_store_gate("garbage").is_some());
    }

    #[test]
    fn parse_compress_store_gate_fails_closed_on_bad_size() {
        // A malformed size predicate disables compression rather than
        // widening the gate.
        assert!(parse_compress_store_gate("size:< 1MB").is_none());
        assert!(parse_compress_store_gate("size:nonsense").is_none());
    }

    #[test]
    fn import_bytes_gated_off_is_byte_identical_to_import_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::at(dir.path().join("files"));

        // A fake addon (ELF magic so a backend would attempt to compress
        // it on a supporting FS).
        let mut content = vec![0x7f, b'E', b'L', b'F'];
        content.extend_from_slice(&[7u8; 9000]);

        let plain = store.import_bytes(&content, false).unwrap();
        // gate=None → exact same CAS key and bytes.
        let gated = store
            .import_bytes_with_gate("build/Release/x.node", &content, false, None)
            .unwrap();
        assert_eq!(plain.hex_hash, gated.hex_hash);
        assert_eq!(gated.size, Some(content.len() as u64));
        assert_eq!(std::fs::read(&gated.store_path).unwrap(), content);
    }

    #[test]
    fn import_bytes_gated_stores_node_addon_transparently() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::at(dir.path().join("files"));
        store.ensure_shards_exist().unwrap();

        let mut content = vec![0x7f, b'E', b'L', b'F'];
        content.extend_from_slice(&[0x5au8; 12_000]);
        let gate = decmpfs::Gate::default();

        let stored = store
            .import_bytes_with_gate("build/Release/addon.node", &content, false, Some(&gate))
            .unwrap();

        // Whether the FS compressed it or fell back to a plain write, the
        // file MUST land with the exact bytes and the logical size — the
        // kernel-transparent contract `cas_file_matches_len` relies on.
        assert!(stored.store_path.exists(), "addon landed in the CAS");
        assert_eq!(stored.size, Some(content.len() as u64));
        assert!(cas_file_matches_len(
            &stored.store_path,
            content.len() as u64
        ));
        assert_eq!(std::fs::read(&stored.store_path).unwrap(), content);
        // CAS key is the BLAKE3 of the stored (logical) content.
        assert_eq!(stored.hex_hash, blake3_hex(&content));
    }

    #[test]
    fn import_bytes_gated_excludes_non_node_paths() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::at(dir.path().join("files"));
        store.ensure_shards_exist().unwrap();

        let content = b"module.exports = 1;\n".to_vec();
        let gate = decmpfs::Gate::default();
        // A `.js` file does not match `**/*.node` → plain CAS path, but
        // still lands with the same key as the ungated import.
        let gated = store
            .import_bytes_with_gate("index.js", &content, false, Some(&gate))
            .unwrap();
        assert_eq!(gated.hex_hash, blake3_hex(&content));
        assert_eq!(std::fs::read(&gated.store_path).unwrap(), content);
    }

    #[test]
    fn import_bytes_gated_unwraps_a_napi_compress_hybrid() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::at(dir.path().join("files"));
        store.ensure_shards_exist().unwrap();

        // The raw addon the hybrid wraps.
        let raw = {
            let mut v = vec![0x7f, b'E', b'L', b'F'];
            v.extend_from_slice(&[0x66u8; 6000]);
            v
        };
        let hybrid = synth_elf_hybrid(&raw);

        let gate = decmpfs::Gate::default();
        let stored = store
            .import_bytes_with_gate("build/Release/native.node", &hybrid, false, Some(&gate))
            .unwrap();

        // The CAS stores the UNWRAPPED raw addon, not the hybrid wrapper.
        assert_eq!(stored.size, Some(raw.len() as u64));
        assert_eq!(stored.hex_hash, blake3_hex(&raw));
        assert_eq!(std::fs::read(&stored.store_path).unwrap(), raw);
    }

    /// Build a synthetic napi `--compress` hybrid: a minimal ELF64 with a
    /// `.PRESSED_DATA` section holding the bin-infra pressed-data blob for
    /// `raw`. Mirrors decmpfs's own addon round-trip fixture.
    #[cfg(test)]
    fn synth_elf_hybrid(raw: &[u8]) -> Vec<u8> {
        use sha2::{Digest as _, Sha512};

        // Pressed-data blob: magic + sizes + cache key + platform +
        // SHA-512(payload) + has_config=0 + zstd payload.
        const MAGIC: &[u8; 32] = b"__SMOL_PRESSED_DATA_MAGIC_MARKER";
        let payload = zstd::stream::encode_all(raw, 3).unwrap();
        let mut hasher = Sha512::new();
        hasher.update(&payload);
        let hash = hasher.finalize();
        let mut blob = Vec::new();
        blob.extend_from_slice(MAGIC);
        blob.extend_from_slice(&(payload.len() as u64).to_le_bytes());
        blob.extend_from_slice(&(raw.len() as u64).to_le_bytes());
        blob.extend_from_slice(&[b'a'; 16]); // cache key
        blob.extend_from_slice(&[1u8, 1u8, 255u8]); // platform/arch/libc
        blob.extend_from_slice(&hash);
        blob.push(0u8); // has_config = 0
        blob.extend_from_slice(&payload);

        // Minimal ELF64: ehdr + strtab + 2 section headers + blob.
        let shentsize = 64usize;
        let mut strtab = vec![0u8];
        let shstrtab_name = strtab.len() as u32;
        strtab.extend_from_slice(b".shstrtab\0");
        let pressed_name = strtab.len() as u32;
        strtab.extend_from_slice(b".PRESSED_DATA\0");

        let ehdr_len = 64usize;
        let strtab_off = ehdr_len;
        let shoff = strtab_off + strtab.len();
        let blob_off = shoff + 2 * shentsize;

        let mut bin = vec![0u8; blob_off];
        bin[0..4].copy_from_slice(&[0x7f, b'E', b'L', b'F']);
        bin[4] = 2; // EI_CLASS = 64-bit
        bin[40..48].copy_from_slice(&(shoff as u64).to_le_bytes());
        bin[58..60].copy_from_slice(&(shentsize as u16).to_le_bytes());
        bin[60..62].copy_from_slice(&2u16.to_le_bytes());
        bin[62..64].copy_from_slice(&0u16.to_le_bytes()); // e_shstrndx = 0
        bin[strtab_off..strtab_off + strtab.len()].copy_from_slice(&strtab);

        let sh0 = shoff;
        bin[sh0..sh0 + 4].copy_from_slice(&shstrtab_name.to_le_bytes());
        bin[sh0 + 24..sh0 + 32].copy_from_slice(&(strtab_off as u64).to_le_bytes());
        bin[sh0 + 32..sh0 + 40].copy_from_slice(&(strtab.len() as u64).to_le_bytes());

        let sh1 = shoff + shentsize;
        bin[sh1..sh1 + 4].copy_from_slice(&pressed_name.to_le_bytes());
        bin[sh1 + 24..sh1 + 32].copy_from_slice(&(blob_off as u64).to_le_bytes());
        bin[sh1 + 32..sh1 + 40].copy_from_slice(&(blob.len() as u64).to_le_bytes());
        bin.extend_from_slice(&blob);
        bin
    }

    #[test]
    fn test_import_bytes_repairs_truncated_existing_cas_entry() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::at(dir.path().join("files"));
        store.ensure_shards_exist().unwrap();

        let content = br#"{"name":"@babel/helper-string-parser","version":"7.27.1"}"#;
        let hex_hash = blake3_hex(content);
        let store_path = store.file_path_from_hex(&hex_hash);
        std::fs::write(&store_path, b"").unwrap();

        let stored = store.import_bytes(content, false).unwrap();

        assert_eq!(stored.hex_hash, hex_hash);
        assert_eq!(stored.size, Some(content.len() as u64));
        assert_eq!(std::fs::read(&stored.store_path).unwrap(), content);
    }

    #[test]
    fn verify_precomputed_sha512_happy_path() {
        let data = b"hello world";
        let mut hasher = Sha512::new();
        hasher.update(data);
        let mut digest = [0u8; 64];
        digest.copy_from_slice(&hasher.finalize()[..]);
        use base64::Engine;
        let b64 = base64::engine::general_purpose::STANDARD.encode(digest);
        let integrity = format!("sha512-{b64}");
        assert!(verify_precomputed_sha512(&digest, &integrity).unwrap());
    }

    #[test]
    fn verify_precomputed_sha512_mismatch_errors() {
        // Build a properly-shaped sha512 SRI for all-FF bytes, then
        // verify against an all-zero digest — same length, different
        // content, lands on the byte-compare mismatch arm.
        use base64::Engine;
        let other = [0xFFu8; 64];
        let other_b64 = base64::engine::general_purpose::STANDARD.encode(other);
        let wrong = format!("sha512-{other_b64}");
        let digest = [0u8; 64];
        let err = verify_precomputed_sha512(&digest, &wrong).unwrap_err();
        assert!(err.to_string().contains("integrity mismatch"));
    }

    #[test]
    fn verify_precomputed_sha512_corrupt_b64_errors_distinctly() {
        // Non-base64 characters: decode fails, user gets "malformed
        // base64" instead of the misleading "integrity mismatch" they
        // would see if every failure collapsed into one bucket.
        let digest = [0u8; 64];
        let corrupt = "sha512-not_valid_base64_!!!!!";
        let err = verify_precomputed_sha512(&digest, corrupt).unwrap_err();
        assert!(err.to_string().contains("malformed base64"));
    }

    #[test]
    fn verify_precomputed_sha512_short_b64_errors_distinctly() {
        // Valid base64 but decodes to too few bytes for sha512.
        // Reports actual decoded length rather than mismatch.
        let digest = [0u8; 64];
        let short = "sha512-AAAA";
        let err = verify_precomputed_sha512(&digest, short).unwrap_err();
        assert!(err.to_string().contains("expected 64 for sha512"));
    }

    #[test]
    fn verify_precomputed_sha512_non_sha512_returns_false() {
        // Caller is expected to fall through to the buffered path
        // with the right algo. Function returns Ok(false) so the
        // caller can detect this without matching on a sentinel
        // error variant.
        let digest = [0u8; 64];
        for algo in ["sha1-AAAA", "sha256-AAAA", "sha384-AAAA"] {
            assert!(
                !verify_precomputed_sha512(&digest, algo).unwrap(),
                "{algo} should return Ok(false) for fallback"
            );
        }
    }

    #[test]
    fn verify_precomputed_sha512_malformed_errors() {
        let digest = [0u8; 64];
        for bad in ["", "garbage", "not-an-algo-tag", "sha512", "sha512-"] {
            let result = verify_precomputed_sha512(&digest, bad);
            assert!(result.is_err(), "{bad:?} should not be Ok");
        }
    }

    #[test]
    fn test_verify_integrity_valid() {
        let data = b"hello world";
        // Compute the actual sha512 of "hello world"
        let mut hasher = Sha512::new();
        hasher.update(data);
        let hash = hasher.finalize();
        use base64::Engine;
        let b64 = base64::engine::general_purpose::STANDARD.encode(hash);
        let integrity = format!("sha512-{b64}");

        assert!(verify_integrity(data, &integrity).is_ok());
    }

    #[test]
    fn test_verify_integrity_mismatch() {
        let data = b"hello world";
        let wrong = "sha512-AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA==";
        let result = verify_integrity(data, wrong);
        assert!(result.is_err());
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("integrity mismatch")
        );
    }

    #[test]
    fn test_verify_integrity_unsupported_format() {
        let result = verify_integrity(b"test", "md5-abc123");
        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("unsupported"));
    }

    #[test]
    fn test_verify_integrity_sha1_valid() {
        // SRI sha1- tarballs exist for legacy packages like co@4.6.0;
        // aube must still install them, so this is a regression guard.
        let data = b"hello world";
        let hash = Sha1::digest(data);
        use base64::Engine;
        let b64 = base64::engine::general_purpose::STANDARD.encode(hash);
        assert!(verify_integrity(data, &format!("sha1-{b64}")).is_ok());
    }

    #[test]
    fn test_verify_integrity_sha1_mismatch() {
        let result = verify_integrity(b"hello world", "sha1-AAAAAAAAAAAAAAAAAAAAAAAAAAA=");
        let err = result.unwrap_err().to_string();
        assert!(err.contains("integrity mismatch"));
        assert!(err.contains("sha1-"));
    }

    #[test]
    fn test_verify_integrity_sha256_valid() {
        let data = b"hello world";
        let hash = Sha256::digest(data);
        use base64::Engine;
        let b64 = base64::engine::general_purpose::STANDARD.encode(hash);
        assert!(verify_integrity(data, &format!("sha256-{b64}")).is_ok());
    }

    #[test]
    fn test_verify_integrity_sha384_valid() {
        let data = b"hello world";
        let hash = Sha384::digest(data);
        use base64::Engine;
        let b64 = base64::engine::general_purpose::STANDARD.encode(hash);
        assert!(verify_integrity(data, &format!("sha384-{b64}")).is_ok());
    }

    #[test]
    fn test_import_bytes_executable() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::at(dir.path().join("files"));

        let content = b"#!/bin/sh\necho hello";
        let stored = store.import_bytes(content, true).unwrap();
        assert!(stored.executable);

        // Check exec marker file exists
        let exec_marker = PathBuf::from(format!("{}-exec", stored.store_path.display()));
        assert!(exec_marker.exists());
    }

    #[test]
    fn test_import_bytes_different_content_different_hash() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::at(dir.path().join("files"));

        let stored1 = store.import_bytes(b"content a", false).unwrap();
        let stored2 = store.import_bytes(b"content b", false).unwrap();
        assert_ne!(stored1.hex_hash, stored2.hex_hash);
    }

    /// SHA-512 of an arbitrary test payload, encoded as npm's
    /// `sha512-<base64>`. Shared across index-cache tests so every
    /// save/load pair uses the same integrity and the filename is
    /// deterministic.
    const TEST_INTEGRITY: &str = "sha512-7iaw3Ur350mqGo7jwQrpkj9hiYB3Lkc/iBml1JQODbJ6wYX4oOHV+E+IvIh/1ntDcowEzF+prYseb2BRlkqKKw==";
    const OTHER_INTEGRITY: &str = "sha512-n4udRxsOEWaTbNrUjcrNvWAd1/aLvZeC/CwfsBIJZj0kHqyh0h10DmZerKIyp+/YqR09J8rBmdqkIy9SE/6rcQ==";

    #[test]
    fn test_index_cache_roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::at(dir.path().join("files"));

        let content = b"test file";
        let stored = store.import_bytes(content, false).unwrap();

        let mut index = PackageIndex::default();
        index.insert("index.js".to_string(), stored);

        store
            .save_index("test-pkg", "1.0.0", Some(TEST_INTEGRITY), &index)
            .unwrap();

        let loaded = store.load_index("test-pkg", "1.0.0", Some(TEST_INTEGRITY));
        assert!(loaded.is_some());
        let loaded = loaded.unwrap();
        assert_eq!(loaded.len(), 1);
        assert!(loaded.contains_key("index.js"));
    }

    #[test]
    fn test_index_cache_scoped_package() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::at(dir.path().join("files"));

        let stored = store.import_bytes(b"scoped content", false).unwrap();
        let mut index = PackageIndex::default();
        index.insert("index.js".to_string(), stored);

        // Scoped package name should work (slash replaced with __)
        store
            .save_index("@scope/pkg", "1.0.0", Some(TEST_INTEGRITY), &index)
            .unwrap();
        let loaded = store.load_index("@scope/pkg", "1.0.0", Some(TEST_INTEGRITY));
        assert!(loaded.is_some());
    }

    #[test]
    fn test_index_cache_stale_detection() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::at(dir.path().join("files"));

        let stored = store.import_bytes(b"content", false).unwrap();
        let store_path = stored.store_path.clone();
        let mut index = PackageIndex::default();
        index.insert("index.js".to_string(), stored);

        store
            .save_index("pkg", "1.0.0", Some(TEST_INTEGRITY), &index)
            .unwrap();

        // Delete the actual store file to simulate staleness
        std::fs::remove_file(&store_path).unwrap();

        // Both variants detect missing store files and return None.
        assert!(
            store
                .load_index("pkg", "1.0.0", Some(TEST_INTEGRITY))
                .is_none()
        );
        // save_index wrote the file and load_index just deleted it
        // after detecting the stale store entry, so re-seed before
        // exercising the verified variant.
        store
            .save_index("pkg", "1.0.0", Some(TEST_INTEGRITY), &index)
            .unwrap();
        assert!(
            store
                .load_index_verified("pkg", "1.0.0", Some(TEST_INTEGRITY))
                .is_none()
        );
    }

    #[test]
    fn load_index_passes_partial_corruption_load_index_verified_catches_it() {
        // The user's BuildKit failure mode: cached index references
        // multiple files; the iterated-first file's CAS shard
        // happens to still exist (or never did — `dist.size` is absent
        // on legacy indexes so the probe defaults to `exists()`), but a
        // later file's shard is gone. The fast `load_index` returns
        // Some(stale_index), which then dies inside the linker with
        // `ERR_AUBE_MISSING_STORE_FILE`. `load_index_verified` stats
        // every file and drops the index so the fetch path re-imports.
        let dir = tempfile::tempdir().unwrap();
        let store = Store::at(dir.path().join("files"));

        // FxMap iteration is hash-based, so pinning "BBB.txt" as the
        // later-iterated entry the way the BTreeMap test did doesn't
        // hold. Instead, build the index, round-trip it through
        // save+load, and read *that* iteration order — `FxMap`'s
        // FixedState seed is stable, but the incremental-insert map's
        // bucket count can differ from a freshly-deserialized map's,
        // and the cheap probe runs on the deserialized path. Corrupt
        // a non-first-iterated file so both halves of the invariant —
        // cheap probe accepts, verified probe rejects — are
        // deterministic.
        let mut index = PackageIndex::default();
        for i in 0..8 {
            let stored = store
                .import_bytes(format!("content-{i}").as_bytes(), false)
                .unwrap();
            index.insert(format!("file-{i:02}.txt"), stored);
        }
        store
            .save_index("pkg", "1.0.0", Some(TEST_INTEGRITY), &index)
            .unwrap();
        let loaded = store
            .load_index("pkg", "1.0.0", Some(TEST_INTEGRITY))
            .expect("freshly saved index must load before any corruption");
        let first_path = loaded.values().next().unwrap().store_path.clone();
        let dropped_path = loaded
            .values()
            .find(|f| f.store_path != first_path)
            .unwrap()
            .store_path
            .clone();

        // Remove a non-first file's CAS shard.
        std::fs::remove_file(&dropped_path).unwrap();

        // Cheap probe samples only the iterated-first file (still
        // healthy) and accepts the index — the bug class that motivated
        // the fix.
        assert!(
            store
                .load_index("pkg", "1.0.0", Some(TEST_INTEGRITY))
                .is_some(),
            "cheap probe must accept partial corruption (precondition for the fix)"
        );
        // Re-save defensively in case the cheap probe path ever drops
        // the index file on a future tuning. The verified-probe
        // assertion below is the real invariant.
        store
            .save_index("pkg", "1.0.0", Some(TEST_INTEGRITY), &index)
            .unwrap();

        // Verified probe walks every file and rejects the stale index.
        assert!(
            store
                .load_index_verified("pkg", "1.0.0", Some(TEST_INTEGRITY))
                .is_none(),
            "verified probe must reject an index whose later files are missing"
        );

        // Side effect: load_index_verified drops the JSON so the next
        // fetch re-imports rather than racing on the same dead reference.
        let path = store.index_path("pkg", "1.0.0", Some(TEST_INTEGRITY));
        assert!(
            !path.unwrap().exists(),
            "verified probe must drop the stale cached index"
        );
    }

    #[test]
    fn a_suspected_package_is_compared_with_its_hashes() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::at(dir.path().join("files"));
        let mut index = PackageIndex::default();
        for name in ["a", "b", "c"] {
            let stored = store.import_bytes(name.as_bytes(), false).unwrap();
            index.insert(name.to_string(), stored);
        }
        let find = |look: fn(&Store, &str, &str, Option<&str>) -> Option<PackageIndex>| {
            look(&store, "pkg", "1.0.0", None).is_some()
        };
        store.save_index("pkg", "1.0.0", None, &index).unwrap();
        assert!(find(Store::load_index_with_contents));

        damage(&index["b"].store_path, b"B");
        assert!(find(Store::load_index) && find(Store::load_index_verified));
        assert!(!find(Store::load_index_with_contents));
        assert!(!find(Store::load_index), "the package has to be fetched");
    }

    /// Nothing but the date of an index says whether its files have outlived a start of the machine.
    #[test]
    fn all_files_are_looked_at_once_after_the_first_start_of_the_machine() {
        use std::time::{Duration, SystemTime};

        let now = SystemTime::now();
        // Between the last shutdown and the start.
        let before = aube_util::uptime::machine_start().unwrap() - Duration::from_secs(1);
        let tomorrow = now + Duration::from_secs(86_400);
        let set_date = |path: &Path, date| aube_util::fs::set_date(path, date).unwrap();
        // Windows can leave a file its size without its content.
        let zeros_will_do = aube_util::env::is_ci() || aube_util::uptime::is_written_out(now);
        for (indexed, content, is_found, case) in [
            (before, "b", true, "whole"),
            (before, "", false, "empty"),
            (before, "\0", zeros_will_do, "zeros"),
            (now, "", true, "empty since the start"),
            (tomorrow, "", false, "from the future"),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let store = Store::at(dir.path().join("own/files"));
            let mut index = PackageIndex::default();
            for name in ["a", "b"] {
                let stored = store.import_bytes(name.as_bytes(), false).unwrap();
                index.insert(name.to_string(), stored);
            }
            store.save_index("pkg", "1.0.0", None, &index).unwrap();
            let load = |store: &Store| store.load_index("pkg", "1.0.0", None);
            // The order of the files in the index says which one is always looked at.
            let read = load(&store).unwrap();
            let last = &read.values().last().unwrap().store_path;
            if content != "b" {
                std::fs::write(last, content).unwrap();
            }
            let path = store.index_path("pkg", "1.0.0", None).unwrap();
            set_date(&path, indexed);

            // A store that is only read from isn't changed, so it isn't looked into either.
            let reader = Store::at(dir.path().join("other/files"))
                .with_read_fallback(store.root().to_path_buf());
            assert!(load(&reader).is_some(), "{case}");
            assert_eq!(load(&store).is_some(), is_found, "{case}");
            assert_eq!(path.exists(), is_found, "{case}");
            if is_found {
                std::fs::write(last, "").unwrap();
                assert!(load(&store).is_some(), "{case}: looked at twice");
            }
        }
    }

    #[test]
    fn an_index_that_lost_its_content_counts_as_none() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::at(dir.path().join("files"));
        let index = PackageIndex::default();
        store.save_index("pkg", "1.0.0", None, &index).unwrap();
        let path = store.index_path("pkg", "1.0.0", None).unwrap();
        damage(&path, b"");

        assert!(store.load_index("pkg", "1.0.0", None).is_none());
        assert!(!path.exists());
    }

    #[test]
    fn test_invalidate_cached_index_removes_entry() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::at(dir.path().join("files"));

        let stored = store.import_bytes(b"content", false).unwrap();
        let mut index = PackageIndex::default();
        index.insert("index.js".to_string(), stored);

        store
            .save_index("pkg", "1.0.0", Some(TEST_INTEGRITY), &index)
            .unwrap();
        // First call removes the entry; second call sees it gone.
        assert!(
            store
                .invalidate_cached_index("pkg", "1.0.0", Some(TEST_INTEGRITY))
                .unwrap()
        );
        assert!(
            !store
                .invalidate_cached_index("pkg", "1.0.0", Some(TEST_INTEGRITY))
                .unwrap()
        );
        // load_index now misses, forcing a re-import on the next install.
        assert!(
            store
                .load_index("pkg", "1.0.0", Some(TEST_INTEGRITY))
                .is_none()
        );
    }

    #[test]
    fn test_invalidate_cached_index_returns_false_for_invalid_coordinate() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::at(dir.path().join("files"));
        // Empty name doesn't yield a valid index path; must not error.
        assert!(
            !store
                .invalidate_cached_index("", "1.0.0", Some(TEST_INTEGRITY))
                .unwrap()
        );
    }

    #[test]
    fn test_index_cache_rejects_size_mismatch() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::at(dir.path().join("files"));

        let stored = store.import_bytes(b"content", false).unwrap();
        let store_path = stored.store_path.clone();
        let mut index = PackageIndex::default();
        index.insert("index.js".to_string(), stored);

        store
            .save_index("pkg", "1.0.0", Some(TEST_INTEGRITY), &index)
            .unwrap();
        std::fs::write(&store_path, b"").unwrap();

        assert!(
            store
                .load_index("pkg", "1.0.0", Some(TEST_INTEGRITY))
                .is_none()
        );
    }

    #[cfg(unix)]
    #[test]
    fn test_import_bytes_uses_world_readable_permissions() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let store = Store::at(dir.path().join("files"));

        let stored = store.import_bytes(b"content", false).unwrap();
        let mode = std::fs::metadata(&stored.store_path)
            .unwrap()
            .permissions()
            .mode()
            & 0o777;

        assert_eq!(mode, 0o644);
    }

    #[test]
    fn test_index_cache_miss() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::at(dir.path().join("files"));

        assert!(
            store
                .load_index("nonexistent", "1.0.0", Some(TEST_INTEGRITY))
                .is_none()
        );
    }

    #[test]
    fn test_index_cache_integrity_discriminates_sources() {
        // Regression: before this, two tarballs served under the same
        // `(name, version)` from different sources — e.g. a github
        // codeload archive and the npm-published bytes — would share
        // the `<name>@<version>.json` cache file and return each
        // other's file list to the linker.
        let dir = tempfile::tempdir().unwrap();
        let store = Store::at(dir.path().join("files"));

        let registry_bytes = store.import_bytes(b"registry tarball", false).unwrap();
        let mut registry_index = PackageIndex::default();
        registry_index.insert("package.json".to_string(), registry_bytes);

        let github_bytes = store.import_bytes(b"github tarball", false).unwrap();
        let mut github_index = PackageIndex::default();
        github_index.insert("package.json".to_string(), github_bytes);
        github_index.insert("extra-github-only.js".to_string(), {
            store.import_bytes(b"extra", false).unwrap()
        });

        store
            .save_index("node-expat", "2.4.1", Some(TEST_INTEGRITY), &registry_index)
            .unwrap();
        store
            .save_index("node-expat", "2.4.1", Some(OTHER_INTEGRITY), &github_index)
            .unwrap();

        // Each integrity returns its own distinct index.
        let registry = store
            .load_index("node-expat", "2.4.1", Some(TEST_INTEGRITY))
            .unwrap();
        let github = store
            .load_index("node-expat", "2.4.1", Some(OTHER_INTEGRITY))
            .unwrap();
        assert_eq!(registry.len(), 1);
        assert_eq!(github.len(), 2);
        assert!(github.contains_key("extra-github-only.js"));
    }

    #[test]
    fn test_index_cache_rejects_malformed_integrity() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::at(dir.path().join("files"));

        let stored = store.import_bytes(b"content", false).unwrap();
        let mut index = PackageIndex::default();
        index.insert("index.js".to_string(), stored);

        // Not a `sha512-<base64>` string — save returns an error and
        // load returns None rather than falling back to a weaker key.
        assert!(
            store
                .save_index("pkg", "1.0.0", Some("not-an-integrity"), &index)
                .is_err()
        );
        assert!(
            store
                .load_index("pkg", "1.0.0", Some("not-an-integrity"))
                .is_none()
        );
    }

    #[test]
    fn test_index_cache_integrity_none_roundtrip() {
        // Registry proxies that strip `dist.integrity` still need to
        // warm-install. With `integrity = None` the cache falls back
        // to `<name>@<version>.json` (no suffix), matching the
        // pre-integrity-keyed behavior for exactly that narrow case.
        let dir = tempfile::tempdir().unwrap();
        let store = Store::at(dir.path().join("files"));

        let stored = store.import_bytes(b"no-integrity content", false).unwrap();
        let mut index = PackageIndex::default();
        index.insert("index.js".to_string(), stored);

        store.save_index("pkg", "1.0.0", None, &index).unwrap();
        let loaded = store.load_index("pkg", "1.0.0", None);
        assert!(loaded.is_some());
        assert!(loaded.unwrap().contains_key("index.js"));

        // The integrity-keyed key does *not* see the integrity-less
        // entry — different directory on disk.
        assert!(
            store
                .load_index("pkg", "1.0.0", Some(TEST_INTEGRITY))
                .is_none()
        );
    }

    #[test]
    fn test_index_cache_build_metadata_does_not_collide_with_integrity() {
        // Regression: an earlier flat-filename scheme
        // (`<name>@<version>+<16 hex>.json`) could in theory collide
        // with an integrity-less entry for a version whose semver
        // build metadata was exactly 16 lowercase hex chars
        // (`1.0.0+a1b2c3d4e5f6a7b8`). The subdir layout forecloses
        // that: integrity lives in a directory, not in the filename.
        let dir = tempfile::tempdir().unwrap();
        let store = Store::at(dir.path().join("files"));

        let a = store.import_bytes(b"integrity-keyed bytes", false).unwrap();
        let mut integrity_keyed = PackageIndex::default();
        integrity_keyed.insert("integrity-keyed.js".to_string(), a);

        let b = store.import_bytes(b"build-metadata bytes", false).unwrap();
        let mut build_meta = PackageIndex::default();
        build_meta.insert("build-meta.js".to_string(), b);

        // Integrity whose first 16 hex == the version's build metadata.
        // TEST_INTEGRITY hex-decodes to `ee26b0dd4af7e749...`, so the
        // directory name for the integrity-keyed entry is
        // `ee26b0dd4af7e749`. A version with that exact 16-hex build
        // metadata under the plain key must not alias it.
        let colliding_version = "1.0.0+ee26b0dd4af7e749";
        store
            .save_index("pkg", "1.0.0", Some(TEST_INTEGRITY), &integrity_keyed)
            .unwrap();
        store
            .save_index("pkg", colliding_version, None, &build_meta)
            .unwrap();

        let by_integrity = store
            .load_index("pkg", "1.0.0", Some(TEST_INTEGRITY))
            .unwrap();
        let by_build_meta = store.load_index("pkg", colliding_version, None).unwrap();
        assert!(by_integrity.contains_key("integrity-keyed.js"));
        assert!(by_build_meta.contains_key("build-meta.js"));
        // And neither entry leaks into the other's file list.
        assert!(!by_integrity.contains_key("build-meta.js"));
        assert!(!by_build_meta.contains_key("integrity-keyed.js"));
    }

    fn index_with_manifest(store: &Store, name: &str, version: &str) -> PackageIndex {
        let manifest =
            serde_json::json!({"name": name, "version": version, "main": "index.js"}).to_string();
        let stored = store.import_bytes(manifest.as_bytes(), false).unwrap();
        let mut index = PackageIndex::default();
        index.insert("package.json".to_string(), stored);
        index
    }

    #[test]
    fn test_validate_pkg_content_match() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::at(dir.path().join("files"));
        let index = index_with_manifest(&store, "lodash", "4.17.21");
        assert!(validate_pkg_content(&index, "lodash", "4.17.21").is_ok());
    }

    #[test]
    fn test_validate_pkg_content_name_mismatch() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::at(dir.path().join("files"));
        let index = index_with_manifest(&store, "evil-pkg", "1.0.0");
        let err = validate_pkg_content(&index, "lodash", "1.0.0").unwrap_err();
        let msg = err.to_string();
        // The variant only carries the *actual* coordinate; the
        // caller's `{name}@{version}: ` prefix supplies the expected
        // half. See the comment on `Error::PkgContentMismatch`.
        assert!(msg.contains("content mismatch"), "{msg}");
        assert!(msg.contains("declares evil-pkg@1.0.0"), "{msg}");
    }

    #[test]
    fn test_validate_pkg_content_version_mismatch() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::at(dir.path().join("files"));
        let index = index_with_manifest(&store, "lodash", "9.9.9");
        let err = validate_pkg_content(&index, "lodash", "4.17.21").unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("content mismatch"), "{msg}");
        assert!(msg.contains("declares lodash@9.9.9"), "{msg}");
    }

    #[test]
    fn validate_pkg_content_reads_the_version_as_published() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::at(dir.path().join("files"));
        for (published, registry) in [
            ("v2.0.8", "2.0.8"),
            ("1.4.01", "1.4.1"),
            ("11.0.0-rc.747+64714681c", "11.0.0-rc.747"),
        ] {
            let index = index_with_manifest(&store, "@scope/pkg", published);
            let checked = validate_pkg_content(&index, "@scope/pkg", registry);
            assert!(checked.is_ok(), "{published} is {registry}: {checked:?}");
        }
    }

    #[test]
    fn test_validate_pkg_content_build_metadata_keeps_base_version_strict() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::at(dir.path().join("files"));
        let index = index_with_manifest(&store, "@trpc/react-query", "11.0.0-rc.748+64714681c");
        let err = validate_pkg_content(&index, "@trpc/react-query", "11.0.0-rc.747").unwrap_err();
        assert!(err.to_string().contains("content mismatch"), "{err}");
    }

    #[test]
    fn test_validate_pkg_content_skips_version_for_url_shaped_expected() {
        // pnpm v9 lockfiles key github-hosted deps by the codeload
        // tarball URL in the version slot; the tarball's real semver
        // will never match it. Skip the version comparison for
        // non-semver expected values, but still enforce the name.
        let dir = tempfile::tempdir().unwrap();
        let store = Store::at(dir.path().join("files"));
        let index = index_with_manifest(&store, "datejs", "1.0.0-rc3");
        let url = "https://codeload.github.com/abritinthebay/datejs/tar.gz/3675d46ed96d57e30aeddf9b1d1026ac81d37ae3";
        assert!(validate_pkg_content(&index, "datejs", url).is_ok());
        // Name mismatch still rejects.
        let err = validate_pkg_content(&index, "evil", url).unwrap_err();
        assert!(err.to_string().contains("content mismatch"), "{err}");
    }

    #[test]
    fn test_validate_pkg_content_missing_manifest() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::at(dir.path().join("files"));
        let stored = store.import_bytes(b"module.exports = 1;", false).unwrap();
        let mut index = PackageIndex::default();
        index.insert("index.js".to_string(), stored);
        let err = validate_pkg_content(&index, "lodash", "4.17.21").unwrap_err();
        assert!(err.to_string().contains("package.json missing"), "{err}",);
    }

    #[test]
    fn test_validate_pkg_content_unparseable_manifest() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::at(dir.path().join("files"));
        let stored = store.import_bytes(b"{not json", false).unwrap();
        let mut index = PackageIndex::default();
        index.insert("package.json".to_string(), stored);
        let err = validate_pkg_content(&index, "lodash", "4.17.21").unwrap_err();
        assert!(err.to_string().contains("invalid package.json"), "{err}");
    }

    #[test]
    fn test_import_tarball() {
        // Create a minimal .tar.gz in memory
        let mut builder = tar::Builder::new(Vec::new());

        let content = b"module.exports = 42;\n";
        let mut header = tar::Header::new_gnu();
        header.set_size(content.len() as u64);
        header.set_mode(0o644);
        header.set_cksum();
        builder
            .append_data(&mut header, "package/index.js", &content[..])
            .unwrap();

        let bin_content = b"#!/usr/bin/env node\nconsole.log('hi');\n";
        let mut bin_header = tar::Header::new_gnu();
        bin_header.set_size(bin_content.len() as u64);
        bin_header.set_mode(0o755);
        bin_header.set_cksum();
        builder
            .append_data(&mut bin_header, "package/bin/cli.js", &bin_content[..])
            .unwrap();

        let tar_bytes = builder.into_inner().unwrap();

        // Gzip it
        use flate2::write::GzEncoder;
        use std::io::Write;
        let mut encoder = GzEncoder::new(Vec::new(), flate2::Compression::fast());
        encoder.write_all(&tar_bytes).unwrap();
        let tgz_bytes = encoder.finish().unwrap();

        let dir = tempfile::tempdir().unwrap();
        let store = Store::at(dir.path().join("files"));

        let index = store.import_tarball(&tgz_bytes).unwrap();
        assert_eq!(index.len(), 2);
        assert!(index.contains_key("index.js"));
        assert!(index.contains_key("bin/cli.js"));

        // Verify file contents
        let idx_stored = &index["index.js"];
        assert!(!idx_stored.executable);
        assert_eq!(std::fs::read(&idx_stored.store_path).unwrap(), content);

        let bin_stored = &index["bin/cli.js"];
        assert!(bin_stored.executable);
        assert_eq!(std::fs::read(&bin_stored.store_path).unwrap(), bin_content);
    }

    #[test]
    fn test_git_url_host_https() {
        assert_eq!(
            git_url_host("https://github.com/user/repo.git"),
            Some("github.com")
        );
        assert_eq!(
            git_url_host("git+https://github.com/user/repo.git#main"),
            Some("github.com")
        );
        assert_eq!(
            git_url_host("git://git.example.com/repo.git"),
            Some("git.example.com")
        );
    }

    #[test]
    fn test_git_url_host_ssh() {
        assert_eq!(
            git_url_host("git+ssh://git@github.com/user/repo.git"),
            Some("github.com")
        );
        assert_eq!(
            git_url_host("ssh://git@gitlab.com:2222/user/repo.git"),
            Some("gitlab.com")
        );
        // scp-style URL (no scheme): git@host:path
        assert_eq!(
            git_url_host("git@github.com:user/repo.git"),
            Some("github.com")
        );
    }

    #[test]
    fn test_git_url_host_ipv6() {
        // IPv6 literals must keep their colons — the port-strip pass
        // has to unwrap the brackets before it even considers `:`.
        assert_eq!(git_url_host("https://[::1]/repo.git"), Some("::1"));
        assert_eq!(git_url_host("https://[::1]:8443/repo.git"), Some("::1"));
        assert_eq!(
            git_url_host("ssh://git@[2001:db8::1]:2222/user/repo.git"),
            Some("2001:db8::1")
        );
    }

    #[test]
    fn test_git_url_host_rejects_garbage() {
        assert_eq!(git_url_host(""), None);
        assert_eq!(git_url_host("not a url"), None);
        assert_eq!(git_url_host("/just/a/path"), None);
    }

    #[test]
    fn test_git_host_in_list_exact_match() {
        let hosts = vec![
            "github.com".to_string(),
            "gitlab.com".to_string(),
            "bitbucket.org".to_string(),
        ];
        assert!(git_host_in_list("https://github.com/user/repo.git", &hosts));
        assert!(git_host_in_list(
            "git+ssh://git@gitlab.com/user/repo.git",
            &hosts
        ));
        // Exact match — no subdomain folding, matching pnpm semantics.
        assert!(!git_host_in_list(
            "https://api.github.com/user/repo.git",
            &hosts
        ));
        assert!(!git_host_in_list(
            "https://self-hosted.example/user/repo.git",
            &hosts
        ));
    }

    #[test]
    fn test_git_host_in_list_empty_list() {
        let hosts: Vec<String> = vec![];
        assert!(!git_host_in_list(
            "https://github.com/user/repo.git",
            &hosts
        ));
    }

    #[test]
    fn test_validate_git_positional_accepts_normal_values() {
        validate_git_positional("https://github.com/u/r.git", "git url").unwrap();
        validate_git_positional("git@github.com:u/r.git", "git url").unwrap();
        validate_git_positional("main", "git commit").unwrap();
        validate_git_positional("0123456789abcdef0123456789abcdef01234567", "git commit").unwrap();
    }

    #[test]
    fn test_validate_git_positional_rejects_dash_prefix() {
        // CVE-2017-1000117 class: git treats a leading `-` as an
        // option. `--upload-pack=...` is the classic payload.
        let err = validate_git_positional("--upload-pack=/tmp/evil", "git url").unwrap_err();
        assert!(matches!(err, Error::Git(_)));
        let err = validate_git_positional("-oX", "git commit").unwrap_err();
        assert!(matches!(err, Error::Git(_)));
    }

    #[test]
    fn test_validate_git_positional_rejects_nul() {
        let err = validate_git_positional("normal\0tail", "git url").unwrap_err();
        assert!(matches!(err, Error::Git(_)));
    }

    #[test]
    fn test_git_resolve_ref_rejects_dash_prefixed_url() {
        // Must refuse before ever spawning `git ls-remote`. Confirms
        // the validation runs at the public entry point.
        let err = git_resolve_ref(
            &["--upload-pack=/tmp/evil".to_string()],
            None,
            TagId::Commit,
            Online,
        )
        .unwrap_err();
        assert!(matches!(err, Error::Git(_)));
    }

    /// A repository under `root` holding one empty commit, built through
    /// `git_command`, which shuts the user's git config out of tests.
    /// Returns its path, as a remote URL, and the commit's sha.
    fn fixture_repo(root: &Path, name: &str, tag: Option<&str>) -> (String, String) {
        let dir = root.join(name);
        std::fs::create_dir_all(&dir).unwrap();
        let git = |args: &[&str]| {
            let out = git_command().args(args).current_dir(&dir).output().unwrap();
            assert!(
                out.status.success(),
                "git {args:?}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            String::from_utf8(out.stdout).unwrap().trim().to_string()
        };
        git(&["init", "-q"]);
        git(&[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@example.com",
            "commit",
            "-q",
            "--allow-empty",
            "-m",
            name,
        ]);
        if let Some(tag) = tag {
            git(&["tag", tag]);
        }
        (dir.display().to_string(), git(&["rev-parse", "HEAD"]))
    }

    /// A remote that cannot be listed hands over to the next, as an
    /// unreachable HTTPS URL hands a private repo to SSH. A remote that
    /// lists no matching ref is the answer: the next is not asked.
    #[test]
    fn test_git_resolve_ref_moves_on_only_from_an_unlistable_remote() {
        let tmp = tempfile::tempdir().unwrap();
        let (tagged, sha) = fixture_repo(tmp.path(), "tagged", Some("v1.0.0"));
        let (untagged, _) = fixture_repo(tmp.path(), "untagged", None);
        let missing = tmp.path().join("missing").display().to_string();

        let resolved = git_resolve_ref(
            &[missing.clone(), tagged.clone()],
            Some("v1.0.0"),
            TagId::Commit,
            Online,
        )
        .unwrap();
        assert_eq!(resolved, sha);
        let err = git_resolve_ref(&[untagged, tagged], Some("v1.0.0"), TagId::Commit, Online)
            .unwrap_err();
        assert!(
            matches!(err, Error::Git(ref m) if m.contains("no ref matched")),
            "{err}"
        );
        let err = git_resolve_ref(&[missing], Some("v1.0.0"), TagId::Commit, Online).unwrap_err();
        assert!(
            matches!(err, Error::Git(ref m) if m.contains("ls-remote")),
            "{err}"
        );
    }

    /// A remote whose fetch succeeds without the pinned commit, such as a
    /// stale mirror an `insteadOf` rule points HTTPS at, hands over to the
    /// next remote instead of failing the checkout.
    #[test]
    fn test_git_shallow_clone_moves_on_from_a_remote_without_the_commit() {
        let tmp = tempfile::tempdir().unwrap();
        let (stale, _) = fixture_repo(tmp.path(), "stale", None);
        let (good, sha) = fixture_repo(tmp.path(), "good", None);
        let cache = tmp.path().join("cache");
        let (dir, head) =
            crate::git::git_shallow_clone_at(&cache, &[stale, good.clone()], &sha, false, Online)
                .unwrap();
        assert_eq!(head, sha);
        assert_eq!(git_clone_remote(&dir), Some(good));
        assert!(dir.starts_with(&cache), "{}", dir.display());
    }

    /// Only a repository that answers without the commit has lost it. One out of
    /// reach may still have it, so nothing may move to another commit.
    #[test]
    fn test_git_shallow_clone_tells_a_lost_commit_from_an_unreachable_remote() {
        let tmp = tempfile::tempdir().unwrap();
        let (repo, _) = fixture_repo(tmp.path(), "repo", None);
        let unreachable = tmp.path().join("missing").display().to_string();
        let cache = tmp.path().join("cache");
        let lost = "a".repeat(40);
        let clone = |remotes: &[String]| {
            crate::git::git_shallow_clone_at(&cache, remotes, &lost, false, Online).unwrap_err()
        };
        let err = clone(&[repo, unreachable.clone()]);
        assert!(matches!(err, Error::GitCommitMissing { .. }), "{err}");
        let err = clone(&[unreachable]);
        assert!(matches!(err, Error::Git(_)), "{err}");
    }

    /// An offline command starts no git that connects. It gets a checkout an earlier one
    /// left, and a repository on this machine, which needs no network.
    #[test]
    fn test_git_stays_off_the_network_offline() {
        let tmp = tempfile::tempdir().unwrap();
        let (local, sha) = fixture_repo(tmp.path(), "repo", Some("v1.0.0"));
        let cache = tmp.path().join("cache");
        let remotes = ["https://git.invalid/acme/tool.git".to_string()];
        let clone = |remotes: &[String]| {
            crate::git::git_shallow_clone_at(&cache, remotes, &sha, false, Offline)
        };
        for missing in [
            clone(&remotes).map(|_| ()),
            git_resolve_ref(&remotes, Some("v1.0.0"), TagId::Commit, Offline).map(|_| ()),
            git_ls_first_remote(&remotes, Offline).map(|_| ()),
        ] {
            let err = missing.unwrap_err();
            assert!(matches!(err, Error::Offline(_)), "{err}");
        }
        assert_eq!(git_expand_commit(&remotes, &sha[..7], Offline), sha[..7]);

        let local = [local];
        let tagged = git_resolve_ref(&local, Some("v1.0.0"), TagId::Commit, Offline).unwrap();
        assert_eq!(tagged, sha);
        let (checkout, _) = clone(&local).unwrap();
        std::fs::remove_dir_all(&local[0]).unwrap();
        assert_eq!(clone(&local).unwrap().0, checkout);
    }

    #[test]
    fn test_git_expand_commit_completes_what_a_ref_is_at() {
        let tmp = tempfile::tempdir().unwrap();
        let (repo, sha) = fixture_repo(tmp.path(), "repo", None);
        let other = if sha.starts_with('a') {
            "bbbbbbb"
        } else {
            "aaaaaaa"
        };
        let repo = [repo];
        assert_eq!(git_expand_commit(&repo, &sha[..7], Online), sha);
        assert_eq!(git_expand_commit(&repo, other, Online), other);
        let unreachable = [tmp.path().join("missing").display().to_string()];
        assert_eq!(git_expand_commit(&unreachable, &sha[..7], Online), sha[..7]);
    }

    /// Bun pins an annotated tag by its own id, however few digits of it a project asks
    /// for. Elsewhere those digits lead to the commit, which only a clone tells.
    #[test]
    fn a_tags_shortened_id_is_completed() {
        let tmp = tempfile::tempdir().unwrap();
        let (repo, sha) = fixture_repo(tmp.path(), "repo", None);
        let git = |args: &[&str]| {
            let git = git_command().args(args).current_dir(&repo).output();
            String::from_utf8(git.unwrap().stdout).unwrap()
        };
        let user = ["-c", "user.name=t", "-c", "user.email=t@example.com"];
        git(&[&user[..], &["tag", "-am", "a release", "v1.0.0"]].concat());
        let tag = git(&["rev-parse", "v1.0.0"]).trim().to_string();
        assert_ne!(tag, sha);
        let resolve = |digits: &str, tag_id| {
            git_resolve_ref(std::slice::from_ref(&repo), Some(digits), tag_id, Online).unwrap()
        };
        assert_eq!(resolve(&tag[..7], TagId::Own), tag);
        assert_eq!(resolve(&sha[..7].to_uppercase(), TagId::Own), sha);
        assert_eq!(resolve(&tag[..7], TagId::Commit), tag[..7]);
    }

    /// The remotes share one scratch clone, so a tag an earlier one left there
    /// must not stop the next from bringing its own of the same name.
    #[test]
    fn test_git_shallow_clone_takes_a_tag_an_earlier_remote_also_has() {
        let tmp = tempfile::tempdir().unwrap();
        let (stale, _) = fixture_repo(tmp.path(), "stale", Some("v1.0.0"));
        let (good, sha) = fixture_repo(tmp.path(), "good", Some("v1.0.0"));
        // Only the tag reaches `sha` now.
        let amended = git_command()
            .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
            .args(["commit", "-q", "--allow-empty", "--amend", "-m", "amended"])
            .current_dir(&good)
            .status()
            .unwrap();
        assert!(amended.success());
        let cache = tmp.path().join("cache");
        let (_, head) =
            crate::git::git_shallow_clone_at(&cache, &[stale, good], &sha, false, Online).unwrap();
        assert_eq!(head, sha);
    }

    /// An annotated tag's id, abbreviated or not, peels to the commit it tags.
    /// A ref that carries a hex name is no object id, though `rev-parse` would
    /// resolve it first. The checkout is found by the whole id from then on.
    #[test]
    fn test_named_id_peels_a_tag_id_but_no_ref() {
        let cache = tempfile::tempdir().unwrap();
        let repo = cache.path().join("checkout");
        std::fs::create_dir(&repo).unwrap();
        let git = |args: &[&str]| {
            let out = git_command()
                .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
                .args(args)
                .current_dir(&repo)
                .output()
                .unwrap();
            assert!(out.status.success(), "git {args:?}");
            String::from_utf8(out.stdout).unwrap().trim().to_string()
        };
        git(&["init", "-q"]);
        git(&["commit", "-q", "--allow-empty", "-m", "one"]);
        git(&["tag", "-a", "v1.0.0", "-m", "v1.0.0"]);
        let head = git(&["rev-parse", "HEAD"]);
        let tag = git(&["rev-parse", "v1.0.0"]);
        let branch = if head.starts_with("abcdef12") {
            "12abcdef"
        } else {
            "abcdef12"
        };
        // As long as a SHA-256 id, which a SHA-1 repository has none of.
        let long = "ab".repeat(32);
        git(&["branch", branch]);
        git(&["branch", &long]);

        let named = |requested: &str| crate::git::named_id(&repo, requested, &head);
        assert_eq!(named(&tag).as_ref(), Some(&tag));
        assert_eq!(named(&tag[..7]).as_ref(), Some(&tag));
        assert_eq!(named(&head[..7]).as_ref(), Some(&head));
        assert_eq!(named(branch), None);
        assert_eq!(named(&long), None);

        // An archive has no tag, and its repository is asked for the id.
        let nowhere = "https://git.example.com/acme/leaf.git";
        for (archived, url) in [(false, nowhere), (true, repo.to_str().unwrap())] {
            let find = |id: &str| crate::git::cached_checkout_at(cache.path(), url, id, None);
            assert!(find(&tag).is_none());
            let checkout = CachedCheckout {
                dir: repo.clone(),
                commit: head.clone(),
                integrity: None,
                archived,
                tag: None,
            };
            let network = aube_util::NetworkMode::Offline;
            let remotes = [url.to_string()];
            let id =
                crate::git::git_full_id_at(cache.path(), &remotes, &tag[..7], &checkout, network);
            assert_eq!(id.as_ref(), Some(&tag));
            for id in [&tag, &tag[..7]] {
                let found = find(id).unwrap();
                assert_eq!((found.commit, found.tag), (head.clone(), Some(tag.clone())));
            }
        }
    }

    /// Of the ids that start with the same digits, a tag's is the one that leads to the
    /// commit at hand.
    #[test]
    fn tag_at_goes_by_the_commit_of_a_tag() {
        let [branch, before, tag] = ["0", "1", "2"].map(|end| format!("abcdef1{end:0>33}"));
        let [old, new] = ["a", "b"].map(|digit| digit.repeat(40));
        let refs = format!(
            "{branch}\trefs/heads/main\n\
             {before}\trefs/tags/v1\n{old}\trefs/tags/v1^{{}}\n\
             {tag}\trefs/tags/v2\n{new}\trefs/tags/v2^{{}}\n"
        );
        assert_eq!(crate::git::tag_at(&refs, "abcdef1", &new), Some(&*tag));
        assert_eq!(crate::git::tag_at(&refs, "abcdef2", &new), None);
        assert_eq!(crate::git::tag_at(&refs, "abcdef1", &branch), None);
    }

    #[test]
    fn test_git_commands_disable_terminal_prompts() {
        let command = git_command();
        let prompt = command
            .get_envs()
            .find(|(name, _)| *name == "GIT_TERMINAL_PROMPT")
            .and_then(|(_, value)| value);
        assert_eq!(prompt, Some(std::ffi::OsStr::new("0")));
    }

    #[test]
    fn test_git_resolve_ref_full_sha_is_offline() {
        // 40-char hex committish short-circuits `ls-remote`. Confirm
        // by handing a non-existent URL — if the fast path regressed
        // into a network call, the test would fail to spawn git.
        let sha = "0123456789ABCDEF0123456789abcdef01234567";
        let resolved = git_resolve_ref(
            &["https://example.invalid/missing.git".to_string()],
            Some(sha),
            TagId::Commit,
            Online,
        )
        .unwrap();
        assert_eq!(resolved, "0123456789abcdef0123456789abcdef01234567");
    }

    #[test]
    fn test_git_commit_matches_prefix() {
        let full = "0b6ea539609031977983f0b2393ebe81ee28c8ec";
        assert!(git_commit_matches(full, full));
        assert!(git_commit_matches(full, "0b6ea53"));
        assert!(!git_commit_matches(full, "0b6ea5"));
        assert!(!git_commit_matches(full, "abc1234"));
        assert!(!git_commit_matches(full, "main"));
    }

    /// Build a minimal codeload-style `.tar.gz`: a wrapper directory
    /// `<wrapper>/` followed by a few file entries inside it. Mirrors
    /// the layout `https://codeload.github.com/<owner>/<repo>/tar.gz/<sha>`
    /// produces in the wild.
    fn build_codeload_tarball(wrapper: &str, files: &[(&str, &[u8])]) -> Vec<u8> {
        let gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        let mut ar = tar::Builder::new(gz);
        let mut dh = tar::Header::new_gnu();
        dh.set_path(format!("{wrapper}/")).unwrap();
        dh.set_size(0);
        dh.set_mode(0o755);
        dh.set_entry_type(tar::EntryType::Directory);
        dh.set_cksum();
        ar.append(&dh, std::io::empty()).unwrap();
        for (path, content) in files {
            let mut h = tar::Header::new_gnu();
            h.set_path(format!("{wrapper}/{path}")).unwrap();
            h.set_size(content.len() as u64);
            h.set_mode(0o644);
            h.set_cksum();
            ar.append(&h, *content).unwrap();
        }
        let gz = ar.into_inner().unwrap();
        gz.finish().unwrap()
    }

    /// `git archive` opens an archive with the commit, in a pax header for all of it.
    fn build_github_archive(commit: &str, files: &[(&str, &[u8])]) -> Vec<u8> {
        let mut comment = format!("52 comment={commit}\n").into_bytes();
        let mut header = tar::Header::new_ustar();
        header.set_path("pax_global_header").unwrap();
        header.set_entry_type(tar::EntryType::XGlobalHeader);
        header.set_size(comment.len() as u64);
        header.set_cksum();
        comment.resize(512, 0);
        let mut archive = [header.as_bytes(), &comment[..]].concat();
        let entries = build_codeload_tarball("wrapper", files);
        let mut entries = flate2::read::GzDecoder::new(&entries[..]);
        std::io::Read::read_to_end(&mut entries, &mut archive).unwrap();
        let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        std::io::Write::write_all(&mut gz, &archive).unwrap();
        gz.finish().unwrap()
    }

    #[test]
    fn extract_codeload_tarball_strips_wrapper_and_caches() {
        // Each test gets its own private cache root via `tempfile`,
        // so the three new codeload tests don't race on a process-wide
        // `XDG_CACHE_HOME` mutation under `cargo test`'s default
        // parallel scheduling. Windows surfaces the race as a
        // PermissionDenied on a sibling test's already-dropped temp
        // dir; Linux happens to schedule us out of it.
        let tmp = tempfile::tempdir().unwrap();
        let sha = "abcdef0123456789abcdef0123456789abcdef01";
        let wrapper = format!("owner-repo-{}", &sha[..7]);
        let bytes = build_codeload_tarball(
            &wrapper,
            &[
                ("package.json", br#"{"name":"x","version":"0.0.1"}"#),
                ("src/index.js", b"module.exports = 1;\n"),
            ],
        );
        let url = "https://github.com/owner/repo.git";
        let (target, head) =
            extract_codeload_tarball_at(tmp.path(), &bytes, url, sha, None).unwrap();
        assert_eq!(head, sha);
        // Wrapper component is stripped — `package.json` lives at the
        // target root, not under `target/<wrapper>/package.json`.
        assert!(target.join("package.json").is_file());
        assert!(target.join("src/index.js").is_file());
        assert!(!target.join(&wrapper).exists());

        // Second call with the same (url, commit) reuses the cached
        // directory rather than re-extracting.
        let (target2, _) = extract_codeload_tarball_at(tmp.path(), &bytes, url, sha, None).unwrap();
        assert_eq!(target, target2);
        assert!(super::git::codeload_integrity_path(&target).is_file());
        assert!(
            super::git::read_codeload_integrity(&target)
                .as_deref()
                .is_some_and(|s| s.starts_with("sha512-"))
        );
    }

    #[test]
    fn a_checkout_that_lost_its_content_is_unpacked_again() {
        let tmp = tempfile::tempdir().unwrap();
        let url = "https://github.com/owner/repo.git";
        let sha = "abcdef0123456789abcdef0123456789abcdef01";
        let bytes = build_codeload_tarball("wrapper", &[("package.json", b"{}")]);
        let unpack = || {
            let unpacked = extract_codeload_tarball_at(tmp.path(), &bytes, url, sha, None);
            unpacked.unwrap().0.join("package.json")
        };
        let is_cached = || crate::git::cached_checkout_at(tmp.path(), url, sha, None).is_some();

        damage(&unpack(), b"");
        assert!(!is_cached());
        assert_eq!(std::fs::read(unpack()).unwrap(), b"{}");
        assert!(is_cached());

        crate::git::forget_checkout_at(tmp.path(), url, sha, Some(TEST_INTEGRITY));
        assert!(!is_cached());
    }

    /// npm's lockfile records a commit without its archive's hash, Bun's
    /// seven digits of it, and pnpm's the hash.
    #[test]
    fn a_commit_is_found_in_the_cache_by_what_a_lockfile_records() {
        let tmp = tempfile::tempdir().unwrap();
        let cache = tmp.path().join("cache");
        let archived = "fedcba9876543210fedcba9876543210fedcba98";
        let bytes = build_codeload_tarball("wrapper", &[("package.json", b"{}")]);
        let hash = sha512_integrity(&bytes);
        let hosted = "https://github.com/owner/repo.git";
        let (local, cloned) = fixture_repo(tmp.path(), "repo", None);
        let find = |url: &str, commit: &str, hash: Option<&str>| {
            crate::git::cached_checkout_at(&cache, url, commit, hash)
                .map(|found| (found.dir, found.commit, found.integrity))
        };
        assert_eq!(find(hosted, archived, None), None);

        let (dir, _) =
            extract_codeload_tarball_at(&cache, &bytes, hosted, archived, Some(&hash)).unwrap();
        let archive = Some((dir, archived.to_string(), Some(hash.clone())));
        assert_eq!(find(hosted, archived, None), archive);
        assert_eq!(find(hosted, &archived[..7], None), archive);
        assert_eq!(find(hosted, archived, Some(&hash)), archive);
        assert_eq!(find(hosted, archived, Some("sha512-b3RoZXI=")), None);
        assert_eq!(
            find("https://github.com/owner/other.git", archived, None),
            None
        );

        // Bun's archive names its commit, whatever id it was asked for by, and its hash
        // is that of no archive GitHub has for the full commit.
        let from_bun = "89abcdef0123456789abcdef0123456789abcdef";
        let bytes = build_github_archive(from_bun, &[("package.json", b"{}")]);
        let hash = sha512_integrity(&bytes);
        let unpacked = extract_bun_archive_at(&cache, &bytes, hosted, "7654321", &hash).unwrap();
        assert!(unpacked.dir.join("package.json").exists());
        let unpacked = Some((unpacked.dir, from_bun.to_string(), None));
        for id in ["7654321", from_bun, &from_bun[..7]] {
            assert_eq!(find(hosted, id, None), unpacked, "{id}");
        }

        // So does the one that a host has for the id of an annotated tag.
        let tag = "7654321098765432109876543210987654321098";
        extract_codeload_tarball_at(&cache, &bytes, hosted, tag, Some(&hash)).unwrap();
        for id in [tag, &tag[..7]] {
            let found = crate::git::cached_checkout_at(&cache, hosted, id, None).unwrap();
            assert_eq!(
                (&*found.commit, found.tag.as_deref()),
                (from_bun, Some(tag))
            );
        }
        assert_eq!(find(hosted, from_bun, None), unpacked);

        let clone = |commit: &str, network| {
            crate::git::git_shallow_clone_at(
                &cache,
                std::slice::from_ref(&local),
                commit,
                false,
                network,
            )
        };
        let (dir, head) = clone(&cloned[..7], Online).unwrap();
        assert_eq!(head, cloned);
        assert_eq!(
            find(&local, &cloned[..7], None),
            Some((dir.clone(), head, None))
        );
        std::fs::remove_dir_all(&local).unwrap();
        assert_eq!(clone(&cloned[..7], Offline).unwrap().0, dir);
        assert_eq!(clone(&cloned, Offline).unwrap().0, dir);
    }

    /// Nub 0.11.7 and earlier wrote no notes beside what they unpacked and cloned: a
    /// lockfile without a hash leads to those entries too, and to no other's.
    #[test]
    fn a_commit_is_found_in_the_cache_of_an_older_version() {
        let tmp = tempfile::tempdir().unwrap();
        let cache = tmp.path().join("cache");
        let find = |url: &str, commit: &str| {
            // The first look leaves a note.
            for entry in std::fs::read_dir(&cache).unwrap() {
                let path = entry.unwrap().path();
                if path.to_string_lossy().contains("-commit-") {
                    std::fs::remove_file(path).unwrap();
                }
            }
            let found = crate::git::cached_checkout_at(&cache, url, commit, None);
            found.map(|found| (found.dir, found.commit, found.integrity))
        };
        let hosted = "https://github.com/owner/repo.git";
        let bytes = build_codeload_tarball("wrapper", &[("package.json", b"{}")]);
        let hash = sha512_integrity(&bytes);
        for (digit, key) in [("a", Some(&hash)), ("b", None)] {
            let commit = digit.repeat(40);
            let key = key.map(String::as_str);
            let (dir, _) =
                extract_codeload_tarball_at(&cache, &bytes, hosted, &commit, key).unwrap();
            let archive = (dir, commit.clone(), Some(hash.clone()));
            assert_eq!(find(hosted, &commit), Some(archive), "{key:?}");
            let same_start = format!("{}{}", &commit[..12], "0".repeat(28));
            assert_eq!(find(hosted, &same_start), None);
            assert_eq!(find("https://github.com/owner/other.git", &commit), None);
        }

        let (local, cloned) = fixture_repo(tmp.path(), "repo", None);
        let remotes = std::slice::from_ref(&local);
        let clone = crate::git::git_shallow_clone_at(&cache, remotes, &cloned, false, Online);
        let clone = Some((clone.unwrap().0, cloned.clone(), None));
        for id in [&cloned[..], &cloned[..7]] {
            assert_eq!(find(&local, id), clone, "{id}");
        }
        assert_eq!(find(hosted, &cloned), None);
    }

    #[test]
    fn codeload_integrity_sidecar_uses_integrity_keyed_cache_path() {
        let tmp = tempfile::tempdir().unwrap();
        let sha = "1234567890abcdef1234567890abcdef12345678";
        let wrapper = format!("owner-repo-{}", &sha[..7]);
        let bytes = build_codeload_tarball(
            &wrapper,
            &[("package.json", br#"{"name":"x","version":"0.0.1"}"#)],
        );
        let url = "https://github.com/owner/repo.git";
        let expected_integrity = "sha512-expected";

        let (target, _) =
            extract_codeload_tarball_at(tmp.path(), &bytes, url, sha, Some(expected_integrity))
                .unwrap();
        let (keyed_target, _) =
            codeload_cache_paths(tmp.path(), url, sha, Some(expected_integrity)).unwrap();
        let (unkeyed_target, _) = codeload_cache_paths(tmp.path(), url, sha, None).unwrap();

        assert_eq!(target, keyed_target);
        assert_ne!(target, unkeyed_target);
        assert!(read_codeload_integrity(&target).is_some());
        assert!(read_codeload_integrity(&unkeyed_target).is_none());
    }

    #[test]
    fn extract_codeload_tarball_backfills_missing_integrity_sidecar() {
        let tmp = tempfile::tempdir().unwrap();
        let sha = "0123456789abcdef0123456789abcdef01234567";
        let wrapper = format!("owner-repo-{}", &sha[..7]);
        let bytes = build_codeload_tarball(
            &wrapper,
            &[("package.json", br#"{"name":"x","version":"0.0.1"}"#)],
        );
        let url = "https://github.com/owner/repo.git";
        let (target, _) = extract_codeload_tarball_at(tmp.path(), &bytes, url, sha, None).unwrap();
        let sidecar = super::git::codeload_integrity_path(&target);
        std::fs::remove_file(&sidecar).unwrap();

        let (target2, _) = extract_codeload_tarball_at(tmp.path(), &bytes, url, sha, None).unwrap();
        assert_eq!(target, target2);
        assert!(
            super::git::read_codeload_integrity(&target2)
                .as_deref()
                .is_some_and(|s| s.starts_with("sha512-"))
        );
    }

    #[test]
    fn codeload_cache_paths_rejects_invalid_inputs() {
        let tmp = tempfile::tempdir().unwrap();
        // Abbreviated SHA — codeload extracts can't be verified for
        // non-full-SHA committishes, so the cache key would be ambiguous.
        assert!(
            codeload_cache_paths(tmp.path(), "https://example.com/r.git", "abc1234", None)
                .is_none()
        );
        // Dash-prefixed URL — `validate_git_positional` rejects.
        assert!(
            codeload_cache_paths(
                tmp.path(),
                "--upload-pack=/tmp/evil",
                "abcdef0123456789abcdef0123456789abcdef01",
                None,
            )
            .is_none()
        );
        // Branch name — not a SHA.
        assert!(
            codeload_cache_paths(tmp.path(), "https://example.com/r.git", "main", None).is_none()
        );
    }

    #[test]
    fn codeload_cache_paths_include_integrity_when_present() {
        let tmp = tempfile::tempdir().unwrap();
        let sha = "abcdef0123456789abcdef0123456789abcdef01";
        let url = "https://example.com/r.git";
        let no_integrity = codeload_cache_paths(tmp.path(), url, sha, None).unwrap();
        let with_integrity = codeload_cache_paths(tmp.path(), url, sha, Some("sha512-a")).unwrap();
        let with_other_integrity =
            codeload_cache_paths(tmp.path(), url, sha, Some("sha512-b")).unwrap();

        assert_ne!(no_integrity.0, with_integrity.0);
        assert_ne!(with_integrity.0, with_other_integrity.0);
        assert_eq!(with_integrity.1, sha);
    }

    /// Git itself can't check them out on Windows, but the archive has them.
    #[test]
    fn a_checkout_may_hold_files_that_windows_has_no_plain_name_for() {
        let tmp = tempfile::tempdir().unwrap();
        let sha = "2222222222222222222222222222222222222222";
        let names = ["lib/a:b.js", "lib/aux.js", "nul/index.js", "dot./index.js"];
        let bytes = build_codeload_tarball("wrapper", &names.map(|name| (name, name.as_bytes())));
        let url = "https://example.com/r.git";
        let (dir, _) = extract_codeload_tarball_at(tmp.path(), &bytes, url, sha, None).unwrap();

        let store = Store::at(tmp.path().join("files"));
        store.ensure_shards_exist().unwrap();
        let index = store.import_directory(&dir).unwrap();
        for name in names {
            let key = match cfg!(windows) {
                true => name.replace(':', "\u{f03a}"),
                false => name.to_string(),
            };
            let stored = index
                .get(&key)
                .unwrap_or_else(|| panic!("{key:?}: {index:?}"));
            assert_eq!(std::fs::read(&stored.store_path).unwrap(), name.as_bytes());
        }
    }

    #[test]
    fn extract_codeload_tarball_rejects_unsafe_paths() {
        let tmp = tempfile::tempdir().unwrap();
        let sha = "1111111111111111111111111111111111111111";
        // The tar crate's safe `set_path` rejects `..` paths up front,
        // so a crafted archive must be assembled with the header name
        // field written directly. This mirrors what a hostile
        // codeload mirror could serve, and verifies our component
        // check catches it before any byte lands on disk.
        let body = b"pwn";
        let mut h = tar::Header::new_gnu();
        h.set_size(body.len() as u64);
        h.set_mode(0o644);
        h.set_entry_type(tar::EntryType::Regular);
        // GNU header `name[100]` — write directly to skip set_path's
        // safety filter.
        let raw = b"wrapper/../escape.txt";
        let name = &mut h.as_gnu_mut().unwrap().name;
        name[..raw.len()].copy_from_slice(raw);
        h.set_cksum();
        let gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        let mut ar = tar::Builder::new(gz);
        ar.append(&h, &body[..]).unwrap();
        let bytes = ar.into_inner().unwrap().finish().unwrap();
        let err =
            extract_codeload_tarball_at(tmp.path(), &bytes, "https://example.com/r.git", sha, None)
                .unwrap_err();
        assert!(
            matches!(err, Error::Tar(ref m) if m.contains("unsafe")),
            "expected Error::Tar with unsafe-path message, got {err:?}",
        );
    }

    #[test]
    fn extract_codeload_tarball_rejects_short_commit() {
        // The cache layout assumes `commit` is the canonical 40-hex
        // SHA, both for the cache key and as the returned head_sha.
        // Branch / tag / abbreviated values must be pinned by an
        // upstream `git ls-remote` before reaching here.
        let tmp = tempfile::tempdir().unwrap();
        let bytes = build_codeload_tarball("wrapper", &[("ok", b"ok")]);
        let err = extract_codeload_tarball_at(
            tmp.path(),
            &bytes,
            "https://example.com/r.git",
            "abc1234",
            None,
        )
        .unwrap_err();
        assert!(matches!(err, Error::Git(ref m) if m.contains("40-char")));
    }

    #[test]
    fn test_git_shallow_clone_rejects_dash_prefixed_url() {
        let err = git_shallow_clone(
            &["--upload-pack=/tmp/evil".to_string()],
            "main",
            false,
            Online,
        )
        .unwrap_err();
        assert!(matches!(err, Error::Git(_)));
    }

    #[test]
    fn test_git_shallow_clone_rejects_dash_prefixed_commit() {
        // `git checkout -- <commit>` treats <commit> as a pathspec,
        // so the `--` separator is unavailable at that call site.
        // The entry-point check is the only defense.
        let err = git_shallow_clone(
            &["https://github.com/u/r.git".to_string()],
            "-X-evil",
            false,
            Online,
        )
        .unwrap_err();
        assert!(matches!(err, Error::Git(_)));
    }

    /// Build a minimal `.tgz` containing a single entry with the
    /// given path / size / content. `set_path` goes through the
    /// public API so the tar crate's own safety checks run.
    fn build_tarball(path: &str, content: &[u8]) -> Vec<u8> {
        let gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        let mut ar = tar::Builder::new(gz);
        let mut h = tar::Header::new_gnu();
        h.set_path(path).unwrap();
        h.set_size(content.len() as u64);
        h.set_mode(0o644);
        h.set_cksum();
        ar.append(&h, content).unwrap();
        ar.into_inner().unwrap().finish().unwrap()
    }

    #[test]
    fn test_import_tarball_accepts_normal_sized_entry() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::at(dir.path().join("files"));
        store.ensure_shards_exist().unwrap();
        let tarball = build_tarball("package/index.js", b"console.log('hi');");
        let index = store.import_tarball(&tarball).unwrap();
        assert_eq!(index.len(), 1);
        assert!(index.contains_key("index.js"));
    }

    #[test]
    fn test_import_tarball_streams_large_entry_into_cas() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::at(dir.path().join("files"));
        store.ensure_shards_exist().unwrap();
        let content: Vec<u8> = (0..(256 << 10)).map(|i| (i % 251) as u8).collect();
        let tarball = build_tarball("package/bin/native", &content);

        let index = store.import_tarball(&tarball).unwrap();
        let stored = &index["bin/native"];

        assert_eq!(stored.hex_hash, blake3_hex(&content));
        assert_eq!(stored.size, Some(content.len() as u64));
        assert_eq!(std::fs::read(&stored.store_path).unwrap(), content);
        assert!(
            std::fs::read_dir(dir.path().join("files"))
                .unwrap()
                .all(|entry| !entry
                    .unwrap()
                    .file_name()
                    .to_string_lossy()
                    .starts_with(".aube-stream-"))
        );
    }

    /// Windows gets the name that npm and Bun give the file there.
    #[test]
    fn a_package_may_hold_a_name_that_windows_forbids() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::at(dir.path().join("files"));
        store.ensure_shards_exist().unwrap();
        let tarball = build_tarball(
            "package/dist/__mocks__/package-json:version.d.ts",
            b"export {};",
        );
        let index = store.import_tarball(&tarball).unwrap();
        let name = if cfg!(windows) {
            "dist/__mocks__/package-json\u{f03a}version.d.ts"
        } else {
            "dist/__mocks__/package-json:version.d.ts"
        };
        assert!(index.contains_key(name), "{:?}", index.keys());
    }

    #[test]
    fn test_import_tarball_rejects_per_entry_cap_exceeded() {
        // A single entry with a declared size past the per-entry cap
        // must be rejected before we allocate or read its contents.
        let dir = tempfile::tempdir().unwrap();
        let store = Store::at(dir.path().join("files"));
        let oversize = (MAX_TARBALL_ENTRY_BYTES + 1) as usize;
        // Small actual content. The declared size in the header is
        // what matters for the fast-path rejection. We craft the
        // header manually to avoid writing a real 512 MiB payload.
        let mut h = tar::Header::new_gnu();
        h.set_path("package/huge.bin").unwrap();
        h.set_size(oversize as u64);
        h.set_mode(0o644);
        h.set_cksum();
        let gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        let mut ar = tar::Builder::new(gz);
        // `append` refuses a size/content mismatch, so we manually
        // emit the header + pad to a 512-byte block without actual
        // content. The per-entry-cap check runs on `header.size()`
        // before any read, so the stream shape past the header does
        // not matter for this test.
        ar.append(&h, &[][..]).ok();
        let tarball = ar.into_inner().unwrap().finish().unwrap();
        let err = store.import_tarball(&tarball).unwrap_err();
        let msg = match err {
            Error::Tar(m) => m,
            other => panic!("expected Error::Tar, got {other:?}"),
        };
        assert!(msg.contains("per-entry cap"), "unexpected error: {msg}");
    }

    #[test]
    fn test_import_tarball_rejects_archive_decompression_cap() {
        // Two entries whose combined decompressed size exceeds the
        // archive cap while each stays under the per-entry cap. The
        // cap is enforced by wrapping the gzip decoder in
        // `Read::take(cap)`, so the wrapped reader hits EOF mid-way
        // through the second entry and the archive iteration errors.
        //
        // `MAX_TARBALL_DECOMPRESSED_BYTES` and `MAX_TARBALL_ENTRY_BYTES`
        // are both reduced under `cfg(test)` so this test builds
        // only a couple of MiB of payload and stays CI-fast.
        let dir = tempfile::tempdir().unwrap();
        let store = Store::at(dir.path().join("files"));
        store.ensure_shards_exist().unwrap();

        let half = ((MAX_TARBALL_DECOMPRESSED_BYTES / 2) + 1024) as usize;
        let chunk = vec![0u8; half];
        let gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        let mut ar = tar::Builder::new(gz);
        for i in 0..2 {
            let mut h = tar::Header::new_gnu();
            h.set_path(format!("package/chunk{i}.bin")).unwrap();
            h.set_size(chunk.len() as u64);
            h.set_mode(0o644);
            h.set_cksum();
            ar.append(&h, &chunk[..]).unwrap();
        }
        let tarball = ar.into_inner().unwrap().finish().unwrap();

        let err = store.import_tarball(&tarball).unwrap_err();
        assert!(matches!(err, Error::Tar(_)));
    }

    #[test]
    fn test_import_tarball_rejects_entry_count_cap() {
        // `MAX_TARBALL_ENTRIES` is reduced under `cfg(test)` so this
        // test only appends a few dozen empty entries.
        let dir = tempfile::tempdir().unwrap();
        let store = Store::at(dir.path().join("files"));
        store.ensure_shards_exist().unwrap();

        let gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        let mut ar = tar::Builder::new(gz);
        for i in 0..=MAX_TARBALL_ENTRIES {
            let mut h = tar::Header::new_gnu();
            h.set_path(format!("package/f{i}.txt")).unwrap();
            h.set_size(0);
            h.set_mode(0o644);
            h.set_cksum();
            ar.append(&h, &[][..]).unwrap();
        }
        let tarball = ar.into_inner().unwrap().finish().unwrap();

        let err = store.import_tarball(&tarball).unwrap_err();
        let msg = match err {
            Error::Tar(m) => m,
            other => panic!("expected Error::Tar, got {other:?}"),
        };
        assert!(msg.contains("entry cap"), "unexpected error: {msg}");
    }

    // ---------------------------------------------------------------
    // Path traversal / zip-slip defences.
    //
    // A malicious tarball can try to write files outside the package
    // directory at install time by crafting entry paths with `..`,
    // absolute roots, Windows drive prefixes, or smuggled separators
    // inside a single component. `normalize_tar_entry_path` must
    // refuse every such shape before the key enters the
    // `PackageIndex`. Link and device entries are skipped, whatever
    // their path or target.
    // ---------------------------------------------------------------

    fn build_raw_named_tarball(entries: &[(&str, &[u8])]) -> Vec<u8> {
        // The `tar` crate's `Builder::append` refuses to write `..`
        // paths and other malformed shapes, which is precisely what
        // this test suite needs to construct. Write the header
        // `name` field raw to bypass the safety check — a real
        // attacker uploading a `.tgz` to a registry has no such
        // guard.
        let gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        let mut ar = tar::Builder::new(gz);
        for (path, data) in entries {
            let mut h = tar::Header::new_gnu();
            h.set_path("placeholder").unwrap();
            let name = &mut h.as_old_mut().name;
            name.fill(0);
            let bytes = path.as_bytes();
            assert!(bytes.len() < 100, "path too long for ustar name field");
            name[..bytes.len()].copy_from_slice(bytes);
            h.set_size(data.len() as u64);
            h.set_mode(0o644);
            h.set_cksum();
            ar.append(&h, *data).unwrap();
        }
        ar.into_inner().unwrap().finish().unwrap()
    }

    #[test]
    fn normalize_tar_entry_path_accepts_plain_keys() {
        assert_eq!(
            normalize_tar_entry_path(Path::new("package/index.js")).unwrap(),
            Some("index.js".to_string())
        );
        assert_eq!(
            normalize_tar_entry_path(Path::new("package/lib/util/a.js")).unwrap(),
            Some("lib/util/a.js".to_string())
        );
    }

    #[test]
    fn normalize_tar_entry_path_skips_wrapper_only_entry() {
        assert_eq!(
            normalize_tar_entry_path(Path::new("package")).unwrap(),
            None
        );
        assert_eq!(
            normalize_tar_entry_path(Path::new("package/")).unwrap(),
            None
        );
    }

    #[test]
    fn normalize_tar_entry_path_collapses_cur_dir() {
        assert_eq!(
            normalize_tar_entry_path(Path::new("package/./foo.js")).unwrap(),
            Some("foo.js".to_string())
        );
    }

    #[test]
    fn normalize_tar_entry_path_rejects_parent_dir() {
        let err = normalize_tar_entry_path(Path::new("package/../etc/passwd")).unwrap_err();
        assert!(matches!(err, Error::Tar(_)));
    }

    #[test]
    fn normalize_tar_entry_path_rejects_parent_dir_after_leading_cur_dir() {
        // `./../file` must be rejected. An earlier version of the
        // validator ran the ParentDir check against the raw first
        // component, so the `.` passed it and the `..` was then
        // silently consumed as the wrapper directory.
        let err = normalize_tar_entry_path(Path::new("./../file")).unwrap_err();
        assert!(matches!(err, Error::Tar(_)));
        let err = normalize_tar_entry_path(Path::new("././../etc/passwd")).unwrap_err();
        assert!(matches!(err, Error::Tar(_)));
    }

    #[test]
    fn normalize_tar_entry_path_rejects_absolute_path() {
        let err = normalize_tar_entry_path(Path::new("/etc/passwd")).unwrap_err();
        assert!(matches!(err, Error::Tar(_)));
    }

    #[test]
    fn normalize_tar_entry_path_rejects_smuggled_backslash() {
        // On unix `Path::components` leaves `a\b` as one Normal
        // component with a literal backslash inside. Reject.
        let err = normalize_tar_entry_path(Path::new("package/a\\..\\etc")).unwrap_err();
        assert!(matches!(err, Error::Tar(_)));
    }

    #[test]
    fn normalize_tar_entry_path_rejects_nul() {
        let err = normalize_tar_entry_path(Path::new("package/a\0b")).unwrap_err();
        assert!(matches!(err, Error::Tar(_)));
    }

    #[test]
    fn test_import_tarball_rejects_parent_dir_escape() {
        // End-to-end: the crafted tarball that the prior zip-slip
        // reproducer used. `import_tarball` must refuse it and
        // produce no `PackageIndex` entries.
        let dir = tempfile::tempdir().unwrap();
        let store = Store::at(dir.path().join("files"));
        store.ensure_shards_exist().unwrap();
        let tarball = build_raw_named_tarball(&[
            ("package/package.json", b"{}"),
            ("package/../../../etc/cron.d/evil", b"* * * * * root id\n"),
        ]);
        let err = store.import_tarball(&tarball).unwrap_err();
        assert!(matches!(err, Error::Tar(_)));
    }

    #[test]
    fn test_import_tarball_rejects_absolute_entry() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::at(dir.path().join("files"));
        store.ensure_shards_exist().unwrap();
        let tarball = build_raw_named_tarball(&[
            ("package/package.json", b"{}"),
            ("/etc/passwd", b"root:x:0:0\n"),
        ]);
        let err = store.import_tarball(&tarball).unwrap_err();
        assert!(matches!(err, Error::Tar(_)));
    }

    /// An archive whose link entries try to reach outside the package: a
    /// relative and an absolute symlink, one that climbs out past another
    /// link, a file written through the absolute one's path (the node-tar
    /// CVE-2021-37701 shape), a hardlink and a fifo. Two more links stay
    /// inside. `outside` is the directory the absolute link names.
    fn link_entry_tarball(wrapper: &str, outside: &Path) -> Vec<u8> {
        let gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        let mut ar = tar::Builder::new(gz);
        let mut append = |path: &str, kind: tar::EntryType, link: Option<&Path>, body: &[u8]| {
            let mut h = tar::Header::new_gnu();
            h.set_path(format!("{wrapper}/{path}")).unwrap();
            h.set_size(body.len() as u64);
            h.set_mode(0o644);
            h.set_entry_type(kind);
            if let Some(link) = link {
                h.set_link_name(link).unwrap();
            }
            h.set_cksum();
            ar.append(&h, body).unwrap();
        };
        append("package.json", tar::EntryType::Regular, None, b"{}");
        let up = Path::new("../../x");
        append("up", tar::EntryType::Symlink, Some(up), b"");
        append("abs", tar::EntryType::Symlink, Some(outside), b"");
        let past = Path::new("docs/top/../x");
        append("past", tar::EntryType::Symlink, Some(past), b"");
        let top = Path::new("..");
        append("docs/top", tar::EntryType::Symlink, Some(top), b"");
        let manifest = Path::new("./top/package.json");
        append("docs/main", tar::EntryType::Symlink, Some(manifest), b"");
        append("abs/evil", tar::EntryType::Regular, None, b"pwn");
        let target = format!("{wrapper}/package.json");
        append("hard", tar::EntryType::Link, Some(Path::new(&target)), b"");
        append("fifo", tar::EntryType::Fifo, None, b"");
        ar.into_inner().unwrap().finish().unwrap()
    }

    #[test]
    fn test_import_tarball_skips_link_and_device_entries() {
        // npm extracts only file entries, so a package that ships a link
        // installs without it rather than failing.
        let dir = tempfile::tempdir().unwrap();
        let store = Store::at(dir.path().join("files"));
        store.ensure_shards_exist().unwrap();
        let tarball = link_entry_tarball("package", &dir.path().join("outside"));
        let index = store
            .import_tarball(&tarball)
            .expect("a tarball holding links installs without them");
        let mut keys: Vec<&str> = index.keys().map(String::as_str).collect();
        keys.sort_unstable();
        assert_eq!(keys, ["abs/evil", "package.json"]);
    }

    #[test]
    fn a_github_checkout_keeps_the_links_that_stay_inside_it() {
        let tmp = tempfile::tempdir().unwrap();
        let outside = tmp.path().join("outside");
        std::fs::create_dir(&outside).unwrap();
        let sha = "2222222222222222222222222222222222222222";
        let bytes = link_entry_tarball("owner-repo-2222222", &outside);
        let (target, _) = extract_codeload_tarball_at(
            &tmp.path().join("cache"),
            &bytes,
            "https://example.com/r.git",
            sha,
            None,
        )
        .expect("a link that leaves the repository is skipped, not refused");
        fn walk(dir: &Path, root: &Path, found: &mut Vec<(PathBuf, Option<PathBuf>)>) {
            for entry in std::fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                let kind = std::fs::symlink_metadata(&path).unwrap().file_type();
                if kind.is_dir() {
                    walk(&path, root, found);
                } else {
                    let link = kind
                        .is_symlink()
                        .then(|| std::fs::read_link(&path).unwrap());
                    found.push((path.strip_prefix(root).unwrap().to_owned(), link));
                }
            }
        }
        let mut found = Vec::new();
        walk(&target, &target, &mut found);
        found.sort();
        let mut expected = vec![("abs/evil", None), ("package.json", None)];
        if cfg!(unix) {
            expected.push(("docs/main", Some("./top/package.json")));
            expected.push(("docs/top", Some("..")));
            let read = std::fs::read_to_string(target.join("docs/main")).unwrap();
            assert_eq!(read, "{}", "a link reads what it names");
        }
        expected.sort();
        let expected: Vec<_> = expected
            .into_iter()
            .map(|(path, link)| (PathBuf::from(path), link.map(PathBuf::from)))
            .collect();
        assert_eq!(found, expected);
        assert_eq!(std::fs::read_dir(&outside).unwrap().count(), 0);
    }

    #[test]
    fn test_import_tarball_skips_pax_global_header() {
        // GitHub-generated tarballs (e.g. `imap@0.8.19`) start with a
        // PAX global header carrying the source git blob SHA in a
        // `comment=...` record. The entry is metadata-only and has no
        // file content; npm/pnpm/bun skip it silently. The extractor
        // must not reject the tarball on sight.
        let gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        let mut ar = tar::Builder::new(gz);

        let pax_body = b"52 comment=867aa88a335a266b904e0b5d1a3b0b5d1a3b0b5d1\n";
        let mut gh = tar::Header::new_ustar();
        gh.set_path("pax_global_header").unwrap();
        gh.set_size(pax_body.len() as u64);
        gh.set_mode(0o644);
        gh.set_entry_type(tar::EntryType::XGlobalHeader);
        gh.set_cksum();
        ar.append(&gh, &pax_body[..]).unwrap();

        let body = b"// ok";
        let mut fh = tar::Header::new_gnu();
        fh.set_path("package/index.js").unwrap();
        fh.set_size(body.len() as u64);
        fh.set_mode(0o644);
        fh.set_cksum();
        ar.append(&fh, &body[..]).unwrap();

        let tarball = ar.into_inner().unwrap().finish().unwrap();

        let dir = tempfile::tempdir().unwrap();
        let store = Store::at(dir.path().join("files"));
        store.ensure_shards_exist().unwrap();
        let index = store.import_tarball(&tarball).unwrap();
        assert!(index.contains_key("index.js"));
        assert!(!index.contains_key("pax_global_header"));
    }

    #[test]
    fn test_import_tarball_still_accepts_normal_nested_paths() {
        // Regression guard: the validator must not refuse legitimate
        // deep paths that top-1000 packages actually ship.
        let dir = tempfile::tempdir().unwrap();
        let store = Store::at(dir.path().join("files"));
        store.ensure_shards_exist().unwrap();
        let tarball = build_tarball("package/lib/sub/a.js", b"// hi");
        let index = store.import_tarball(&tarball).unwrap();
        assert!(index.contains_key("lib/sub/a.js"));
    }

    #[test]
    fn test_capped_reader_surfaces_exhaustion_as_error() {
        // Regression: `Read::take(cap)` returns a clean EOF when the
        // limit is reached, which in the tar case can land on a
        // block boundary and let an archive silently truncate into
        // a partial index. `CappedReader` must produce an error
        // instead so `tar::Archive` surfaces it to the caller.
        use std::io::Read;
        let mut r = CappedReader::new(&b"hello world"[..], 5);
        let mut first = [0u8; 5];
        r.read_exact(&mut first).unwrap();
        assert_eq!(&first, b"hello");
        let mut rest = Vec::new();
        let err = r.read_to_end(&mut rest).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
    }

    #[test]
    fn test_capped_reader_does_not_error_below_cap() {
        // Normal reads under the cap behave identically to the
        // inner reader. Only hitting `remaining == 0` errors.
        use std::io::Read;
        let mut r = CappedReader::new(&b"hi"[..], 10);
        let mut buf = Vec::new();
        r.read_to_end(&mut buf).unwrap();
        assert_eq!(&buf, b"hi");
    }

    #[test]
    fn test_capped_reader_empty_buf_is_ok_past_cap() {
        // `Read::read(&mut [])` is a no-op per contract. Even with
        // the cap exhausted, it must return Ok(0) and not error.
        use std::io::Read;
        let mut r = CappedReader::new(&b"abcd"[..], 4);
        let mut buf = [0u8; 4];
        r.read_exact(&mut buf).unwrap();
        assert_eq!(r.read(&mut []).unwrap(), 0);
    }

    #[test]
    fn test_capped_reader_at_exact_boundary_still_errors() {
        // A read that drains exactly to the cap leaves `remaining`
        // at 0. The next read must error, which is the scenario
        // that motivated dropping `Read::take`. A tar block ending
        // on the cap would otherwise EOF silently.
        use std::io::Read;
        let mut r = CappedReader::new(&b"abcd"[..], 4);
        let mut buf = [0u8; 4];
        r.read_exact(&mut buf).unwrap();
        assert_eq!(&buf, b"abcd");
        let mut rest = Vec::new();
        let err = r.read_to_end(&mut rest).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
    }

    #[test]
    fn test_import_tarball_declared_size_does_not_overallocate() {
        // A malicious header can declare a size near the per-entry
        // cap while shipping almost no actual content. The per-entry
        // `Vec::with_capacity` is clamped to `VEC_PREALLOC_CEILING`
        // so a lying header cannot force a 512 MiB reservation
        // before any byte has been read.
        let dir = tempfile::tempdir().unwrap();
        let store = Store::at(dir.path().join("files"));
        store.ensure_shards_exist().unwrap();

        // Under `cfg(test)` `MAX_TARBALL_ENTRY_BYTES` is 1 MiB, so
        // we declare an entry right at that cap but with only a few
        // content bytes. Import should succeed with no OOM, and the
        // stored content length should match the actual bytes.
        let declared_near_cap = MAX_TARBALL_ENTRY_BYTES;
        let actual_content = b"tiny";
        let mut h = tar::Header::new_gnu();
        h.set_path("package/lying.bin").unwrap();
        h.set_size(declared_near_cap);
        h.set_mode(0o644);
        h.set_cksum();
        let gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        let mut ar = tar::Builder::new(gz);
        // Size mismatch is intentional. `append` will not refuse
        // when we stamp the header manually via `append`.
        ar.append(&h, &actual_content[..]).ok();
        let tarball = ar.into_inner().unwrap().finish().unwrap();

        // The per-entry cap check rejects `declared == cap` values
        // that exceed it; values at exactly the cap pass. Whichever
        // branch fires, the process must not OOM.
        let _ = store.import_tarball(&tarball);
    }
}
