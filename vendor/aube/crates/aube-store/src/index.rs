use crate::{
    Error, Store, cas_file_matches_len, cas_file_matches_name, integrity_to_hex,
    validate_and_encode_name, validate_version,
};
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// Metadata about a file stored in the CAS.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StoredFile {
    /// The hex hash of the file content.
    pub hex_hash: String,
    /// The path within the store.
    #[serde(with = "stored_path")]
    pub store_path: PathBuf,
    /// Whether the file is executable.
    pub executable: bool,
    /// File size in bytes when the entry was imported.
    #[serde(default)]
    pub size: Option<u64>,
}

mod stored_path {
    use serde::{Deserialize, Deserializer, Serialize, Serializer, de};
    use std::path::{Path, PathBuf};

    #[derive(Serialize, Deserialize)]
    #[serde(rename_all = "camelCase")]
    enum NativePath {
        UnixBytes(Vec<u8>),
        WindowsWide(Vec<u16>),
    }

    #[derive(Deserialize)]
    #[serde(untagged)]
    enum StoredPath {
        Utf8(String),
        Native(NativePath),
    }

    pub(super) fn serialize<S>(path: &Path, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        if let Some(path) = path.to_str() {
            return serializer.serialize_str(path);
        }

        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStrExt;
            NativePath::UnixBytes(path.as_os_str().as_bytes().to_vec()).serialize(serializer)
        }
        #[cfg(windows)]
        {
            use std::os::windows::ffi::OsStrExt;
            NativePath::WindowsWide(path.as_os_str().encode_wide().collect()).serialize(serializer)
        }
        #[cfg(not(any(unix, windows)))]
        {
            Err(serde::ser::Error::custom(
                "path contains characters unsupported by this platform",
            ))
        }
    }

    pub(super) fn deserialize<'de, D>(deserializer: D) -> Result<PathBuf, D::Error>
    where
        D: Deserializer<'de>,
    {
        match StoredPath::deserialize(deserializer)? {
            StoredPath::Utf8(path) => Ok(PathBuf::from(path)),
            StoredPath::Native(NativePath::UnixBytes(bytes)) => {
                #[cfg(unix)]
                {
                    use std::os::unix::ffi::OsStringExt;
                    Ok(PathBuf::from(std::ffi::OsString::from_vec(bytes)))
                }
                #[cfg(not(unix))]
                {
                    let _ = bytes;
                    Err(de::Error::custom("Unix path cache read on a non-Unix host"))
                }
            }
            StoredPath::Native(NativePath::WindowsWide(wide)) => {
                #[cfg(windows)]
                {
                    use std::os::windows::ffi::OsStringExt;
                    Ok(PathBuf::from(std::ffi::OsString::from_wide(&wide)))
                }
                #[cfg(not(windows))]
                {
                    let _ = wide;
                    Err(de::Error::custom(
                        "Windows path cache read on a non-Windows host",
                    ))
                }
            }
        }
    }
}

/// Index of all files in a package, keyed by relative path within the package.
///
/// Backed by `FxMap` (foldhash) rather than `BTreeMap`: the linker
/// iterates this map per package and only two non-hot call sites do
/// keyed lookups (`ignored_builds` checks for `"package.json"` and
/// `"binding.gyp"`). Hash-based lookup is O(1) for those, and the
/// flat-bucket layout deserializes/clones with one allocation
/// instead of one per entry. Iteration order is no longer
/// lexicographic — cache JSON files now ship in hash order, which
/// doesn't affect any caller (caches are keyed by tarball path, not
/// file content).
pub type PackageIndex = aube_util::collections::FxMap<String, StoredFile>;

/// Deterministic content fingerprint of a materialized package.
///
/// Hashes the package's full file set — every relative path plus its
/// CAS content hash and executable bit — in sorted order, so two
/// imports with byte-identical trees produce the same fingerprint and
/// two imports that differ in any file (presence, contents, or mode)
/// produce different fingerprints.
///
/// Used by the global virtual store to disambiguate source-backed
/// dependencies (git / remote tarball) whose lockfile coordinate is
/// identical but whose materialized bytes are not — e.g. the same git
/// commit installed once normally (its `prepare` script built `dist/`)
/// and once under `--ignore-scripts` (raw checkout, no `dist/`). The
/// graph hash folds this in so the two land at distinct GVS paths
/// instead of the first writer's tree leaking into the second project.
///
/// `PackageIndex` is an `FxMap` with non-deterministic iteration order,
/// so the entries are collected and sorted by path before hashing.
pub fn index_content_fingerprint(index: &PackageIndex) -> String {
    let mut entries: Vec<(&str, &str, bool)> = index
        .iter()
        .map(|(path, file)| (path.as_str(), file.hex_hash.as_str(), file.executable))
        .collect();
    entries.sort_unstable();
    let mut hasher = blake3::Hasher::new();
    for (path, hex_hash, executable) in entries {
        hasher.update(path.as_bytes());
        hasher.update(b"\0");
        hasher.update(hex_hash.as_bytes());
        hasher.update(if executable { b"\x01" } else { b"\x00" });
    }
    hasher.finalize().to_hex().to_string()
}

/// How closely the files of a package are looked at when its index is read.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Look {
    /// The size of one file. That tells a store that lost its files, or that a
    /// power cut left full of empty ones, and reads nothing else.
    FirstSize,
    EverySize,
    Contents,
}

impl Look {
    fn finds_whole(self, index: &PackageIndex) -> bool {
        let mut files = index.values();
        match self {
            Self::FirstSize => files.next().is_none_or(has_its_size),
            Self::EverySize => files.all(has_its_size),
            Self::Contents => {
                let files: Vec<_> = files.collect();
                files
                    .into_par_iter()
                    .all(|file| has_its_size(file) && cas_file_matches_name(&file.store_path))
            }
        }
    }
}

fn has_its_size(file: &StoredFile) -> bool {
    file.size
        .map(|size| cas_file_matches_len(&file.store_path, size))
        .unwrap_or_else(|| file.store_path.exists())
}

/// Not `json`: every such file in the index dir is read as an index.
const CHECKOUT_ARCHIVE_EXTENSION: &str = "tgz";

impl Store {
    /// Load a cached package index, if it exists.
    ///
    /// `integrity`, when `Some`, is the registry-advertised SRI
    /// digest (`sha512-`, or legacy `sha1-` / `sha256-` / `sha384-`)
    /// of the tarball these cache files came from —
    /// part of the cache key so the same `(name, version)` resolved
    /// from different sources (npm registry vs. github codeload vs. a
    /// proxy that served different bytes) can't alias on disk and
    /// return each other's file lists to the linker. `None` falls
    /// back to an unsuffixed `<name>@<version>.json` key so packages
    /// fetched through a registry proxy that strips `dist.integrity`
    /// can still warm-install — an integrity-less setup is already a
    /// degraded mode the user opted into via `strict-store-integrity=false`.
    ///
    /// This looks at one of the package's files, and once at all of them
    /// (see [`Self::outlived_a_start`]).
    pub fn load_index(
        &self,
        name: &str,
        version: &str,
        integrity: Option<&str>,
    ) -> Option<PackageIndex> {
        self.load_index_inner(name, version, integrity, Look::FirstSize)
    }

    /// Load a package index, optionally verifying that all store files still exist.
    /// The verified variant is slower (stat per file) but detects a corrupted store.
    pub fn load_index_verified(
        &self,
        name: &str,
        version: &str,
        integrity: Option<&str>,
    ) -> Option<PackageIndex> {
        self.load_index_inner(name, version, integrity, Look::EverySize)
    }

    /// [`Self::load_index`] that reads every file and compares it with its hash.
    pub fn load_index_with_contents(
        &self,
        name: &str,
        version: &str,
        integrity: Option<&str>,
    ) -> Option<PackageIndex> {
        self.load_index_inner(name, version, integrity, Look::Contents)
    }

    /// Read a cached package index as written, without checking its
    /// files or touching the store: for a reader that opens one file
    /// through it and falls back when that open fails.
    pub fn peek_index(
        &self,
        name: &str,
        version: &str,
        integrity: Option<&str>,
    ) -> Option<PackageIndex> {
        let buf = xx::file::read(self.index_path(name, version, integrity)?).ok()?;
        sonic_rs::from_slice(&buf).ok()
    }

    /// Whether a package index is cached, without reading it.
    pub fn has_index(&self, name: &str, version: &str, integrity: Option<&str>) -> bool {
        self.index_path(name, version, integrity)
            .is_some_and(|path| path.exists())
    }

    fn load_index_inner(
        &self,
        name: &str,
        version: &str,
        integrity: Option<&str>,
        look: Look,
    ) -> Option<PackageIndex> {
        let index_path = self.index_path(name, version, integrity)?;
        let buf = xx::file::read(&index_path).ok()?;
        // The index of a store that is only read from isn't this one's to change.
        let is_own = index_path.starts_with(self.index_dir());
        let is_whole = |index: &PackageIndex| {
            let stored = index.values().map(|file| (&file.store_path, file));
            look.finds_whole(index)
                && (look != Look::FirstSize
                    || !is_own
                    || self.outlived_a_start(&index_path, || stored.collect()))
        };
        // One that says nothing goes too: while it's there, the package counts
        // as one that the store has.
        let index: Option<PackageIndex> = sonic_rs::from_slice(&buf).ok();
        let Some(index) = index.filter(is_whole) else {
            trace!("cache stale: {name}@{version}");
            // A stale entry served by the read fallback is not ours to
            // delete; the re-fetch this miss triggers saves a fresh index
            // into this store, which then shadows it.
            if is_own && self.prepare_for_write().is_ok() {
                let _ = xx::file::remove_file(&index_path);
            }
            return None;
        };
        trace!("cache hit: {name}@{version}");
        Some(index)
    }

    /// Delete the cached package index for `(name, version, integrity)` if
    /// it exists. Used as a recovery hatch when the linker discovers a
    /// CAS shard referenced by the index has gone missing — the cached
    /// JSON points at a dead `store_path`, so the next install must
    /// re-derive the index by re-importing the tarball.
    ///
    /// `Ok(true)` when an entry was removed; `Ok(false)` when there
    /// was nothing to remove (or the coordinate was invalid). Errors
    /// surface only on real I/O failure, not on the missing-file case.
    /// Only this store's own entry is touched: a copy in the read
    /// fallback is left alone and is shadowed by the next `save_index`.
    pub fn invalidate_cached_index(
        &self,
        name: &str,
        version: &str,
        integrity: Option<&str>,
    ) -> Result<bool, Error> {
        self.prepare_for_write()?;
        let Some(index_path) = self.index_write_path(name, version, integrity) else {
            return Ok(false);
        };
        match std::fs::remove_file(&index_path) {
            Ok(()) => Ok(true),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(Error::Io(index_path, e)),
        }
    }

    /// Save a package index to the cache. A package that had none was fetched
    /// because the store has never had it, or no longer had it whole. Copies
    /// that were made of it before are replaced then.
    ///
    /// See [`load_index`](Self::load_index) for the semantics of
    /// `integrity` and the integrity-less fallback.
    pub fn save_index(
        &self,
        name: &str,
        version: &str,
        integrity: Option<&str>,
        index: &PackageIndex,
    ) -> Result<(), Error> {
        self.prepare_for_write()?;
        let index_path = self.index_write_path(name, version, integrity).ok_or_else(|| {
            Error::Tar(format!(
                "refusing to cache: invalid coordinate {name:?}@{version:?} or integrity {integrity:?}"
            ))
        })?;
        let json = sonic_rs::to_vec(index).map_err(|e| Error::Tar(format!("serialize: {e}")))?;
        self.replace_copies_on_import(name, version, || index_path.exists());
        xx::file::write(&index_path, json).map_err(|e| Error::Xx(e.to_string()))?;
        trace!("cached index: {name}@{version}");
        Ok(())
    }

    /// [`save_index`](Self::save_index) for a git checkout's archive. An
    /// index lists files alone, so an archive with links in it is kept beside
    /// the index, for a build that reads through them once the extracted
    /// checkout is gone. It is written first, so an index with no archive
    /// beside it had no links.
    pub fn save_checkout_index(
        &self,
        name: &str,
        version: &str,
        integrity: &str,
        index: &PackageIndex,
        archive: &[u8],
    ) -> Result<(), Error> {
        // Elsewhere a checkout goes without its links.
        if cfg!(unix)
            && crate::archive_has_links(archive)?
            && let Some(index_path) = self.index_write_path(name, version, Some(integrity))
        {
            self.prepare_for_write()?;
            let path = index_path.with_extension(CHECKOUT_ARCHIVE_EXTENSION);
            aube_util::fs_atomic::atomic_write(&path, archive).map_err(|e| Error::Io(path, e))?;
        }
        self.save_index(name, version, Some(integrity), index)
    }

    /// The archive [`save_checkout_index`](Self::save_checkout_index) kept
    /// beside the index: `None` when it held no link, or no longer has that hash.
    pub fn load_checkout_archive(
        &self,
        name: &str,
        version: &str,
        integrity: &str,
    ) -> Option<Vec<u8>> {
        let index_path = self.index_path(name, version, Some(integrity))?;
        let archive = index_path.with_extension(CHECKOUT_ARCHIVE_EXTENSION);
        let archive = std::fs::read(archive).ok()?;
        crate::verify_integrity(&archive, integrity)
            .is_ok()
            .then_some(archive)
    }

    /// Build the on-disk path for a cached index.
    ///
    /// Layout:
    /// - With integrity: `index/<16 hex>/<name>@<version>.json`. The
    ///   integrity hex lives in a subdirectory (not as part of the
    ///   filename) so a version whose semver build metadata happens
    ///   to be 16 lowercase hex chars (e.g. `1.0.0+a1b2c3d4e5f6a7b8`)
    ///   can never collide with an integrity-keyed entry for
    ///   `1.0.0` — they land in distinct directories by construction.
    /// - Without integrity: `index/<name>@<version>.json` at the
    ///   index dir root. Used for registry proxies that strip
    ///   `dist.integrity`; the user has already opted out of
    ///   cross-source integrity enforcement.
    ///
    /// Returns `None` when any component is invalid (including an
    /// integrity string we can't hex-decode).
    pub(crate) fn index_path(
        &self,
        name: &str,
        version: &str,
        integrity: Option<&str>,
    ) -> Option<PathBuf> {
        let rel = self.index_rel(name, version, integrity)?;
        let primary = self.index_dir().join(&rel);
        Some(self.read_through(primary, &PathBuf::from(crate::INDEX_SUBDIR).join(rel)))
    }

    /// The index of a tarball whose version isn't known: bun.lock records its URL
    /// there. The bytes say which package it is.
    fn index_rel_of_bytes(&self, safe_name: &str, integrity: &str) -> Option<PathBuf> {
        let prefix = format!("{safe_name}@");
        let dir = integrity_dir(integrity)?;
        let indexes = |store: &Path| {
            let mut entries = std::fs::read_dir(store.join(&dir)).ok()?.flatten();
            entries.find_map(|entry| {
                let file = entry.file_name().into_string().ok()?;
                (file.starts_with(&prefix) && file.ends_with(".json")).then(|| dir.join(file))
            })
        };
        indexes(&self.index_dir()).or_else(|| {
            let fallback = self.read_fallback.as_deref()?;
            indexes(
                &fallback
                    .parent()
                    .unwrap_or(fallback)
                    .join(crate::INDEX_SUBDIR),
            )
        })
    }

    /// Where `save_index` writes and `invalidate_cached_index` deletes:
    /// this store's own index dir, never the read fallback's.
    fn index_write_path(
        &self,
        name: &str,
        version: &str,
        integrity: Option<&str>,
    ) -> Option<PathBuf> {
        Some(
            self.index_dir()
                .join(self.index_rel(name, version, integrity)?),
        )
    }

    fn index_rel(&self, name: &str, version: &str, integrity: Option<&str>) -> Option<PathBuf> {
        let safe_name = validate_and_encode_name(name)?;
        if !validate_version(version) {
            return self.index_rel_of_bytes(&safe_name, integrity?);
        }
        let filename = format!("{safe_name}@{version}.json");
        let rel = match integrity {
            Some(i) => integrity_dir(i)?.join(filename),
            None => PathBuf::from(filename),
        };
        Some(rel)
    }
}

/// 16 hex chars = 64 bits of tarball SHA-512 prefix. Two tarballs whose
/// SHA-512 prefixes collide would both have to be valid registry responses
/// for the same package *and* survive `verify_integrity` on fetch, so
/// birthday-bound collisions aren't a correctness risk; 16 chars is plenty.
fn integrity_dir(integrity: &str) -> Option<PathBuf> {
    let hex = integrity_to_hex(integrity)?;
    Some(PathBuf::from(&hex[..16.min(hex.len())]))
}

#[cfg(all(test, unix))]
mod tests {
    use super::StoredFile;
    use std::os::unix::ffi::OsStringExt;

    #[test]
    fn stored_file_round_trips_non_utf8_store_path() {
        let stored = StoredFile {
            hex_hash: "abc123".into(),
            store_path: std::path::PathBuf::from(std::ffi::OsString::from_vec(
                b"/store/path-\xff".to_vec(),
            )),
            executable: false,
            size: Some(3),
        };

        let json = serde_json::to_string(&stored).unwrap();
        let decoded: StoredFile = serde_json::from_str(&json).unwrap();

        assert_eq!(decoded.store_path, stored.store_path);
        assert!(json.contains("unixBytes"));
    }
}
