use crate::diagnostic::IntoDiagnostic;
use aube_util::tree_lock::{Attempt, TreeLock};
use miette::{Context, miette};
use rayon::prelude::*;
use sha2::Digest;

/// True for `.<tool>-side-effects-cache` under ANY brand, which the hash of a
/// directory leaves out. It is [`content_hash_file`] in a cached build, and in a
/// package a LEGACY marker, as an earlier build put there. Markers now live
/// beside the package.
fn is_side_effects_marker_name(name: &str) -> bool {
    name.starts_with('.') && name.ends_with("-side-effects-cache")
}

/// Where a cached build says which content it was saved with. Its files can lose that to a
/// power cut, or to a tool that changes them in a project, which has hard links to them.
fn content_hash_file(build: &std::path::Path) -> std::path::PathBuf {
    build.join(format!(".{}-side-effects-cache", aube_util::prog()))
}

/// The hash of the names and contents in `build`. Not of the modes: a project that links a
/// command makes its file executable, through a hard link here too.
fn content_hash(build: &std::path::Path) -> miette::Result<String> {
    let mut hasher = blake3::Hasher::new();
    let mut files = Vec::new();
    hash_dir(build, false, &mut |part| {
        match part {
            HashPart::Bytes(bytes) => {
                hasher.update(bytes);
            }
            HashPart::File(path) => files.push(path.to_path_buf()),
        }
        Ok(())
    })?;
    // A build can have thousands of files.
    let contents: Vec<_> = files
        .par_iter()
        .map(|file| Ok(blake3::hash(&read_for_hash(file)?)))
        .collect::<miette::Result<_>>()?;
    for content in contents {
        hasher.update(content.as_bytes());
    }
    Ok(hasher.finalize().to_hex().to_string())
}

/// Whether the cached build at `dir`, or a copy of one, is as it was saved.
fn is_intact(dir: &std::path::Path) -> bool {
    std::fs::read_to_string(content_hash_file(dir))
        .is_ok_and(|saved| content_hash(dir).is_ok_and(|hash| hash == saved))
}

const SIDE_EFFECTS_CACHE_TMP_PREFIX: &str = ".tmp-side-effects-";
const SIDE_EFFECTS_CACHE_TMP_STALE_AFTER: std::time::Duration =
    std::time::Duration::from_secs(60 * 60);

/// Where cache entries live, paired with the Node the lifecycle
/// scripts run under. The two travel together so no call site can name
/// a root without also naming the engine: an entry holds *post-build*
/// artifacts — a native addon's `build/Release/*.node` among them — and
/// those are only loadable by the ABI that compiled them.
///
/// `node_version` is `None` only when the version could not be
/// resolved at all.
#[derive(Debug, Clone, Copy)]
pub(crate) struct SideEffectsCacheLocation<'a> {
    pub(crate) root: &'a std::path::Path,
    pub(crate) node_version: Option<&'a str>,
}

/// Every build leaves its marker beside the package, with the cache disabled
/// too: the marker is also how a later install knows that the package is built.
#[derive(Debug, Clone, Copy)]
pub(crate) enum SideEffectsCacheConfig<'a> {
    Disabled {
        node_version: Option<&'a str>,
    },
    RestoreOnly(SideEffectsCacheLocation<'a>),
    RestoreAndSave(SideEffectsCacheLocation<'a>),
    SaveOnlyOverwrite(SideEffectsCacheLocation<'a>),
    /// [`Self::SaveOnlyOverwrite`] without a cache to write.
    RunAgain {
        node_version: Option<&'a str>,
    },
}

impl<'a> SideEffectsCacheConfig<'a> {
    fn root(self) -> Option<&'a std::path::Path> {
        match self {
            Self::Disabled { .. } | Self::RunAgain { .. } => None,
            Self::RestoreOnly(loc) | Self::RestoreAndSave(loc) | Self::SaveOnlyOverwrite(loc) => {
                Some(loc.root)
            }
        }
    }

    fn node_version(self) -> Option<&'a str> {
        match self {
            Self::Disabled { node_version } | Self::RunAgain { node_version } => node_version,
            Self::RestoreOnly(loc) | Self::RestoreAndSave(loc) | Self::SaveOnlyOverwrite(loc) => {
                loc.node_version
            }
        }
    }

    /// Whether scripts run again over a package that is built already.
    pub(super) fn runs_again(self) -> bool {
        matches!(self, Self::SaveOnlyOverwrite(_) | Self::RunAgain { .. })
    }

    pub(super) fn should_save(self) -> bool {
        matches!(self, Self::RestoreAndSave(_) | Self::SaveOnlyOverwrite(_))
    }
}

/// Where the build of one package is recorded and cached.
#[derive(Debug, Clone)]
pub(super) struct BuildRecord {
    engine: String,
    /// Kept because only the install's own tasks can ask which shell its scripts run
    /// in. A blocking thread gets the default one.
    shell_id: String,
    marker_path: std::path::PathBuf,
    /// Cached builds of this package for this engine. `None` when the cache is off.
    cache_dir: Option<std::path::PathBuf>,
    /// What the package is linked to, all the way down. See [`super::GraphHashing`].
    graph_hash: String,
}

pub(super) enum BuildTurn {
    /// `None` on a file system without locks.
    Ours(Option<TreeLock>),
    /// The run that builds this package waits for the script we are in.
    OfAncestor,
}

#[derive(Debug, Clone)]
pub(super) struct SideEffectsCacheEntry {
    record: BuildRecord,
    already_applied: bool,
    input_hash: String,
    /// The marker of a build that is in place, but for another engine.
    other_build: Option<SideEffectsMarker>,
}

#[derive(Debug, Clone)]
struct SideEffectsMarker {
    engine: String,
    input_hash: String,
    output_hash: String,
}

use aube_scripts::UNKEYED_SHELL_ID;

/// Add the lifecycle shell to the engine key. A build run under a different
/// shell can be WRONG, not merely stale: `cmd.exe` exits 0 while writing an
/// unexpanded `${VAR:-default}` literally, so a Windows tree cached under
/// `cmd.exe` must be rebuilt, not restored, once scripts run under POSIX `sh`.
///
/// `sh` adds no segment on macOS and Linux. Every entry written before the shell
/// was keyed was built by it, so those entries stay valid, and an upgrade does
/// not rebuild every cached native addon there.
fn keyed_on_shell(engine: String, shell_id: &str) -> String {
    if shell_id == UNKEYED_SHELL_ID {
        engine
    } else {
        format!("{engine}-{shell_id}")
    }
}

pub(super) enum SideEffectsCacheRestore {
    Miss,
    Restored,
    AlreadyApplied,
}

impl BuildRecord {
    pub(super) fn new(
        config: SideEffectsCacheConfig<'_>,
        name: &str,
        version: &str,
        graph_hash: &str,
        package_dir: &std::path::Path,
    ) -> Self {
        // `input_hash` fingerprints the package *before* its scripts run,
        // so it can never stand in for the engine. Reuse the virtual
        // store's own engine name rather than a second spelling of it, so
        // the two caches segregate on identical axes.
        let engine = aube_lockfile::graph_hash::engine_name(config.node_version()).0;
        let shell_id = aube_scripts::resolved_shell_id();
        let engine = keyed_on_shell(engine, &shell_id);
        let safe_name = name.replace('/', "__");
        Self {
            marker_path: aube_linker::build_marker_path(package_dir, name),
            cache_dir: config
                .root()
                .map(|root| root.join(format!("{safe_name}@{version}")).join(&engine)),
            engine,
            shell_id,
            graph_hash: graph_hash.to_owned(),
        }
    }

    /// Whether the package is built, asked without a turn. A marker is there only
    /// while nobody works on the package, so one that matches settles it.
    pub(super) fn is_built(&self, package_dir: &std::path::Path) -> bool {
        read_valid_side_effects_marker(&self.marker_path)
            .filter(|marker| marker.engine == self.engine)
            .is_some_and(|marker| {
                hash_dir_for_side_effects_cache(package_dir)
                    .is_ok_and(|hash| hash == marker.output_hash)
            })
    }

    /// Whether the build ended after `linked_at`, when bins were linked to what the
    /// package held before. File times trail the clock by a tick, hence the margin.
    pub(super) fn built_since(&self, linked_at: Option<std::time::SystemTime>) -> bool {
        let marked = std::fs::metadata(&self.marker_path).and_then(|meta| meta.modified());
        match (marked, linked_at) {
            (Ok(marked), Some(linked_at)) => {
                marked + std::time::Duration::from_secs(1) >= linked_at
            }
            _ => false,
        }
    }

    /// Wait until no other run builds this package. Every project that uses an
    /// entry of the shared store builds in the same directory.
    pub(super) async fn take_turn(&self, spec: &str) -> BuildTurn {
        let lock_path = beside_marker(&self.marker_path, "lock");
        let token = aube_scripts::lock_token();
        let mut told = false;
        loop {
            match token.try_lock(&lock_path) {
                Ok(Attempt::Acquired(lock)) => return BuildTurn::Ours(Some(lock)),
                Ok(Attempt::HeldByAncestor) => return BuildTurn::OfAncestor,
                Ok(Attempt::Busy) => {
                    if !std::mem::replace(&mut told, true) {
                        eprintln!(
                            "Waiting for another {} process to build {spec}...",
                            aube_util::embedder().name
                        );
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                }
                Err(e) => {
                    tracing::debug!("cannot lock {}: {e}", lock_path.display());
                    return BuildTurn::Ours(None);
                }
            }
        }
    }

    /// The package as it was before its build. It is there from the moment the
    /// package is no longer that until the marker vouches for the result, so a
    /// build that was cut short or failed never becomes the input of the next.
    fn unbuilt_dir(&self) -> std::path::PathBuf {
        beside_marker(&self.marker_path, "unbuilt")
    }

    /// Read what the package holds now, after putting back what a build that did
    /// not finish has changed. Only for whoever has the turn.
    pub(super) fn open(
        self,
        package_dir: &std::path::Path,
    ) -> miette::Result<SideEffectsCacheEntry> {
        let unbuilt = self.unbuilt_dir();
        let marker = read_valid_side_effects_marker(&self.marker_path);
        if unbuilt.exists() {
            if marker.is_some() {
                let _ = aube_linker::remove_published_dir(&unbuilt);
            } else {
                if package_dir.exists() {
                    aube_linker::remove_published_dir(package_dir)
                        .into_diagnostic()
                        .wrap_err_with(|| format!("failed to clear {}", package_dir.display()))?;
                }
                rename_dir(&unbuilt, package_dir)?;
            }
        }
        let current_hash = hash_dir_for_side_effects_cache(package_dir)?;
        // A marker naming a different engine cannot authorize the
        // already-applied skip: the tree it describes was built against
        // another Node ABI, so its `.node` files would fail at load time with
        // a `NODE_MODULE_VERSION` mismatch. Dropping it degrades to a restore
        // or a rebuild, never to a silent skip.
        let (marker, other_build) = match marker {
            Some(marker) if marker.engine != self.engine => (None, Some(marker)),
            marker => (marker, None),
        };
        let other_build = other_build.filter(|marker| marker.output_hash == current_hash);
        let already_applied = marker
            .as_ref()
            .is_some_and(|marker| marker.output_hash == current_hash);
        let input_hash = match marker {
            Some(marker) if already_applied || marker.input_hash == current_hash => {
                marker.input_hash
            }
            _ => current_hash,
        };
        Ok(SideEffectsCacheEntry {
            record: self,
            already_applied,
            input_hash,
            other_build,
        })
    }

    /// A build for `engine` of what `input_hash` names, in the cache or in the shared store.
    /// It is from a version of Nub that filed builds under that alone.
    fn build_for(
        &self,
        engine: &str,
        package_dir: &std::path::Path,
        input_hash: &str,
    ) -> Option<std::path::PathBuf> {
        let named = |dir: &std::path::Path, end: char| {
            let (name, _) = dir.file_name()?.to_str()?.rsplit_once(end)?;
            Some(name.to_owned())
        };
        let cached = || {
            let package = self.cache_dir.as_ref()?.parent()?;
            let name = named(package, '@')?;
            // Whatever the version: a local package's is another one in the lockfile than
            // in its `package.json`, and the hash settles which content it is.
            directories_in(package.parent()?)
                .into_iter()
                .filter(|other| named(other, '@').as_ref() == Some(&name))
                .map(|other| other.join(engine).join(input_hash))
                .find(|build| {
                    build.is_dir() && (is_intact(build) || !content_hash_file(build).exists())
                })
        };
        if let Some(build) = cached() {
            let _ = aube_util::fs::record_use(&build);
            return Some(build);
        }
        // An entry's hash follows the last `-`.
        let package_of =
            |entry: &std::path::Path| named(entry, '-').filter(|package| package.contains('@'));
        let modules = package_dir
            .ancestors()
            .find(|dir| dir.file_name().is_some_and(|name| name == "node_modules"))?;
        let entry = modules.parent()?;
        let package = package_of(entry)?;
        directories_in(entry.parent()?)
            .into_iter()
            .filter(|other| package_of(other).as_ref() == Some(&package))
            .find_map(|other| {
                let there =
                    |path: &std::path::Path| Some(other.join(path.strip_prefix(entry).ok()?));
                let marker = read_valid_side_effects_marker(&there(&self.marker_path)?)?;
                let build = there(package_dir)?;
                (marker.engine == engine
                    && marker.input_hash == input_hash
                    && hash_dir_for_side_effects_cache(&build).ok()? == marker.output_hash)
                    .then_some(build)
            })
    }

    /// Leave a marker that says a build was tried and the install went on
    /// without it. It vouches for nothing, so an install that has this package
    /// to build tries again, and the next one here does not.
    pub(super) fn record_failed(&self) {
        let _ = aube_util::fs_atomic::atomic_write(&self.marker_path, b"failed\n");
    }
}

impl SideEffectsCacheEntry {
    /// The cached build, `None` when the cache is off.
    ///
    /// Its name covers the package as it was before the build, and what it is linked to:
    /// a script can load any of that. The marker says nothing of the links. Where those of
    /// an isolated package change, its directory is replaced or loses the marker. In a
    /// hoisted tree the package stays, and so does its build, as under npm and pnpm.
    fn path(&self) -> Option<std::path::PathBuf> {
        let mut hasher = sha2::Sha512::new();
        hasher.update(&self.input_hash);
        hasher.update(&self.record.graph_hash);
        let name = hex::encode(hasher.finalize());
        Some(self.record.cache_dir.as_ref()?.join(name))
    }

    /// Keep a copy of the package for as long as its scripts work on it.
    pub(super) fn begin_build(&self, package_dir: &std::path::Path) -> miette::Result<()> {
        // One name will do: the lock admits one builder, and a copy that was cut
        // short is replaced here.
        let staged = beside_marker(&self.record.marker_path, "copying");
        copy_dir(package_dir, &staged, CopyMode::Copy)?;
        self.set_aside(&staged)
    }

    /// Make `dir` the copy of the package before its build. The marker goes
    /// first: with one there, the copy would be taken for a finished build's.
    fn set_aside(&self, dir: &std::path::Path) -> miette::Result<()> {
        match std::fs::remove_file(&self.record.marker_path) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                return Err(e).into_diagnostic().wrap_err_with(|| {
                    format!("failed to remove {}", self.record.marker_path.display())
                });
            }
            _ => {}
        }
        rename_dir(dir, &self.record.unbuilt_dir())
    }

    pub(super) fn restore_if_available(
        &self,
        package_dir: &std::path::Path,
    ) -> miette::Result<SideEffectsCacheRestore> {
        // The installer-owned marker sits outside package content and records
        // both the pre-build input and post-build output hashes. A swept
        // reusable cache therefore does not invalidate an intact build, while
        // missing or modified generated output still forces restore/rebuild.
        if self.already_applied {
            tracing::debug!(
                "side-effects-cache: already applied {}",
                package_dir.display()
            );
            return Ok(SideEffectsCacheRestore::AlreadyApplied);
        }
        let Some(path) = self.path().filter(|path| path.is_dir()) else {
            return Ok(SideEffectsCacheRestore::Miss);
        };
        // Also where the cache is only read from: what is restored every day is in use.
        let _ = aube_util::fs::record_use(&path);
        // Copied beside the package and renamed in: other projects read this
        // directory of the shared store meanwhile, and must find it whole.
        let staged = beside_marker(&self.record.marker_path, "restoring");
        let copied = copy_dir(&path, &staged, CopyMode::HardlinkOrCopy);
        // A `store prune` for another store of the same cache keeps no install out. The
        // entry's name goes first, so with it gone the copy may lack anything.
        if !path.is_dir() {
            let _ = crate::commands::remove_existing(&staged);
            return Ok(SideEffectsCacheRestore::Miss);
        }
        copied.wrap_err_with(|| {
            format!(
                "failed to restore side effects cache from {}",
                path.display()
            )
        })?;
        // The copy is what goes on, so it is what has to be right.
        if !is_intact(&staged) {
            tracing::debug!("side-effects-cache: damaged {}", path.display());
            let _ = crate::commands::remove_existing(&staged);
            return Ok(SideEffectsCacheRestore::Miss);
        }
        let _ = std::fs::remove_file(content_hash_file(&staged));
        // Build output is locally compiled, so on macOS it is ad-hoc
        // signed at best and Gatekeeper refuses it outright once
        // quarantined. Both restore modes carry the attribute in: a
        // hardlink shares the cache entry's inode and therefore its
        // xattrs, and the `fs::copy` fallback is `fcopyfile` with
        // `COPYFILE_ALL`. The copy also mints a new inode, which a
        // quarantine-enabled process has stamped whatever the source
        // was — so this belongs after the restore rather than once when
        // the entry is written. Walk-driven because this output was
        // never in a package index. No-op off macOS.
        aube_linker::strip_quarantine_from_tree(&staged);
        self.set_aside(package_dir)?;
        rename_dir(&staged, package_dir)?;
        self.record_built(package_dir)?;
        tracing::debug!("side-effects-cache: restored {}", path.display());
        Ok(SideEffectsCacheRestore::Restored)
    }

    /// After a build that failed: put one for `engine_before` in place, if there is one.
    /// It doesn't count as built, so the next install tries again.
    ///
    /// Every build from before the number in the
    /// [engine's name](aube_lockfile::graph_hash::engine_name) is made again. Where that
    /// fails, say without a network, the project keeps what it had.
    pub(super) fn keep_earlier_build(
        &self,
        engine_before: String,
        package_dir: &std::path::Path,
    ) -> miette::Result<bool> {
        let engine_before = keyed_on_shell(engine_before, &self.record.shell_id);
        let unbuilt = self.record.unbuilt_dir();
        let put_in_place = |build: &std::path::Path| {
            aube_linker::remove_published_dir(package_dir)
                .into_diagnostic()
                .wrap_err_with(|| format!("failed to clear {}", package_dir.display()))?;
            rename_dir(build, package_dir)
        };
        if let Some(marker) = &self.other_build
            && marker.engine == engine_before
        {
            // The scripts worked on that build, so it is what was set aside.
            put_in_place(&unbuilt)?;
            write_side_effects_marker(
                &self.record.marker_path,
                &marker.engine,
                &marker.input_hash,
                &marker.output_hash,
            )?;
            return Ok(true);
        }
        let build = self
            .record
            .build_for(&engine_before, package_dir, &self.input_hash);
        let Some(build) = build else {
            return Ok(false);
        };
        let staged = beside_marker(&self.record.marker_path, "restoring");
        copy_dir(&build, &staged, CopyMode::Copy)?;
        let _ = std::fs::remove_file(content_hash_file(&staged));
        aube_linker::strip_quarantine_from_tree(&staged);
        put_in_place(&staged)?;
        // The copy from before the build stays, and is what the next one starts from.
        self.record.record_failed();
        Ok(true)
    }

    pub(super) fn save(
        &self,
        package_dir: &std::path::Path,
        overwrite_existing: bool,
    ) -> miette::Result<()> {
        self.record_built(package_dir)?;
        let Some(path) = self.path() else {
            return Ok(());
        };
        if path.is_dir() {
            if !overwrite_existing && is_intact(&path) {
                return Ok(());
            }
            aube_linker::remove_published_dir(&path)
                .into_diagnostic()
                .wrap_err_with(|| format!("failed to remove {}", path.display()))?;
        }
        let parent = path.parent().ok_or_else(|| {
            miette!(
                "invalid side effects cache path has no parent: {}",
                path.display()
            )
        })?;
        std::fs::create_dir_all(parent)
            .into_diagnostic()
            .wrap_err_with(|| format!("failed to create {}", parent.display()))?;
        sweep_stale_side_effects_tmp_dirs(parent);

        let tmp = parent.join(format!(
            "{SIDE_EFFECTS_CACHE_TMP_PREFIX}{}",
            aube_util::fs_atomic::unique_token()
        ));
        copy_dir(package_dir, &tmp, CopyMode::Copy)
            .and_then(|()| content_hash(&tmp))
            .and_then(|hash| std::fs::write(content_hash_file(&tmp), hash).into_diagnostic())
            .wrap_err_with(|| {
                format!("failed to write side effects cache into {}", path.display())
            })?;
        match aube_util::fs_atomic::rename_with_retry(&tmp, &path) {
            Ok(()) => {
                tracing::debug!("side-effects-cache: saved {}", path.display());
                Ok(())
            }
            Err(e) if path.is_dir() => {
                tracing::debug!(
                    "side-effects-cache: cache appeared while saving {}: {e}",
                    path.display()
                );
                let _ = std::fs::remove_dir_all(&tmp);
                Ok(())
            }
            Err(e) => {
                let _ = std::fs::remove_dir_all(&tmp);
                Err(e)
                    .into_diagnostic()
                    .wrap_err_with(|| format!("failed to publish {}", path.display()))
            }
        }
    }

    /// Leave the marker that says this package is built.
    pub(super) fn record_built(&self, package_dir: &std::path::Path) -> miette::Result<()> {
        let output_hash = hash_dir_for_side_effects_cache(package_dir)?;
        write_side_effects_marker(
            &self.record.marker_path,
            &self.record.engine,
            &self.input_hash,
            &output_hash,
        )?;
        let unbuilt = self.record.unbuilt_dir();
        if unbuilt.exists() {
            let _ = aube_linker::remove_published_dir(&unbuilt);
        }
        Ok(())
    }
}

/// Drop the copy of a package whose directory the linker has filled anew. It is
/// of whatever version was there before.
pub(super) fn forget_unbuilt(package_dir: &std::path::Path, name: &str) {
    let marker = aube_linker::build_marker_path(package_dir, name);
    let _ = aube_linker::remove_published_dir(&beside_marker(&marker, "unbuilt"));
}

/// Where a package can be read: the copy from before its build while a build is
/// at work on it, or was cut short. A build may begin or end between two looks.
pub(super) fn readable_dir(
    package_dir: &std::path::Path,
    name: &str,
) -> Option<std::path::PathBuf> {
    let marker = aube_linker::build_marker_path(package_dir, name);
    let unbuilt = beside_marker(&marker, "unbuilt");
    [&unbuilt, package_dir, &unbuilt]
        .into_iter()
        .find(|dir| dir.exists())
        .map(std::path::Path::to_path_buf)
}

fn beside_marker(marker_path: &std::path::Path, what: &str) -> std::path::PathBuf {
    let mut path = marker_path.as_os_str().to_owned();
    path.push(".");
    path.push(what);
    path.into()
}

fn rename_dir(from: &std::path::Path, to: &std::path::Path) -> miette::Result<()> {
    aube_linker::rename_dir(from, to)
        .into_diagnostic()
        .wrap_err_with(|| format!("failed to rename {} to {}", from.display(), to.display()))
}

/// Whether the build of a package ended, however it ended. A package that was
/// put in place again, after the shared store lost it or the project moved, has
/// no marker and still needs its build.
pub(crate) fn build_ended(package_dir: &std::path::Path, name: &str) -> bool {
    aube_linker::build_marker_path(package_dir, name).exists()
}

fn sweep_stale_side_effects_tmp_dirs(parent: &std::path::Path) {
    let Ok(entries) = std::fs::read_dir(parent) else {
        return;
    };
    for entry in entries.flatten() {
        if should_remove_side_effects_tmp_dir(&entry) {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
}

fn should_remove_side_effects_tmp_dir(entry: &std::fs::DirEntry) -> bool {
    if !entry
        .file_name()
        .to_string_lossy()
        .starts_with(SIDE_EFFECTS_CACHE_TMP_PREFIX)
    {
        return false;
    }
    entry
        .metadata()
        .and_then(|m| m.modified())
        .and_then(|modified| modified.elapsed().map_err(std::io::Error::other))
        .is_ok_and(|age| age >= SIDE_EFFECTS_CACHE_TMP_STALE_AFTER)
}

fn directories_in(dir: &std::path::Path) -> Vec<std::path::PathBuf> {
    std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| aube_util::fs::is_real_dir(path))
        .collect()
}

/// The builds cached under `root`, each with when it was last saved or restored.
pub(crate) fn cached_builds(
    root: &std::path::Path,
) -> Vec<(std::path::PathBuf, std::time::SystemTime)> {
    directories_in(root)
        .iter()
        .flat_map(|package| directories_in(package))
        .flat_map(|engine| directories_in(&engine))
        .filter(|build| {
            build
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(is_side_effects_cache_hash)
        })
        .filter_map(|build| {
            let used = last_use(&build)?;
            Some((build, used))
        })
        .collect()
}

fn last_use(build: &std::path::Path) -> Option<std::time::SystemTime> {
    std::fs::metadata(build).and_then(|m| m.modified()).ok()
}

pub(crate) fn unused_for(used: std::time::SystemTime, age: std::time::Duration) -> bool {
    used.elapsed().is_ok_and(|elapsed| elapsed >= age)
}

/// Remove those of `builds` that are still unused for `age` from the cache at `root`,
/// and what an interrupted save or removal left anywhere in it. Whatever can't be
/// removed stays for the next time.
pub(crate) fn remove_cached_builds(
    root: &std::path::Path,
    builds: &[std::path::PathBuf],
    age: std::time::Duration,
) {
    for build in builds {
        // An install may have restored it since it was chosen.
        if last_use(build).is_some_and(|used| unused_for(used, age)) {
            let _ = aube_linker::remove_published_dir(build);
        }
    }
    for package in directories_in(root) {
        for engine in directories_in(&package) {
            aube_linker::sweep_stale_tmp_dirs(&engine);
            sweep_stale_side_effects_tmp_dirs(&engine);
            // Only when that emptied it.
            let _ = std::fs::remove_dir(&engine);
        }
        let _ = std::fs::remove_dir(&package);
    }
}

pub(crate) fn side_effects_cache_root(store: &aube_store::Store) -> std::path::PathBuf {
    let virtual_store_dir = store.virtual_store_dir();
    let virtual_store_root = if virtual_store_dir.file_name()
        == Some(std::ffi::OsStr::new(
            crate::commands::settings_context::GVS_REGISTRY_NAMESPACE_VERSION,
        )) {
        virtual_store_dir
            .parent()
            .unwrap_or(virtual_store_dir.as_path())
    } else {
        virtual_store_dir.as_path()
    };
    virtual_store_root
        .parent()
        .unwrap_or_else(|| store.root())
        .join("side-effects-v1")
}

/// Parsed marker contents. `engine` is compared, never joined into a path —
/// the engine a lookup keys on comes from the install's own resolved Node.
/// Only `v2` is accepted: the engine-less `v1` form cannot rule out an
/// ABI mismatch, so it degrades to a restore or a rebuild.
fn read_valid_side_effects_marker(marker_path: &std::path::Path) -> Option<SideEffectsMarker> {
    let marker = std::fs::read_to_string(marker_path).ok()?;
    let mut lines = marker.lines();
    let version = lines.next()?;
    let engine = lines.next()?;
    let input_hash = lines.next()?;
    let output_hash = lines.next()?;
    if version != "v2"
        || engine.is_empty()
        || lines.next().is_some()
        || !is_side_effects_cache_hash(input_hash)
        || !is_side_effects_cache_hash(output_hash)
    {
        return None;
    }
    Some(SideEffectsMarker {
        engine: engine.to_owned(),
        input_hash: input_hash.to_ascii_lowercase(),
        output_hash: output_hash.to_ascii_lowercase(),
    })
}

fn is_side_effects_cache_hash(value: &str) -> bool {
    value.len() == 128 && value.bytes().all(|b| b.is_ascii_hexdigit())
}

fn write_side_effects_marker(
    marker_path: &std::path::Path,
    engine: &str,
    input_hash: &str,
    output_hash: &str,
) -> miette::Result<()> {
    aube_util::fs_atomic::atomic_write(
        marker_path,
        format!("v2\n{engine}\n{input_hash}\n{output_hash}\n").as_bytes(),
    )
    .into_diagnostic()
    .wrap_err_with(|| {
        format!(
            "failed to write side effects cache marker {}",
            marker_path.display()
        )
    })
}

fn hash_dir_for_side_effects_cache(package_dir: &std::path::Path) -> miette::Result<String> {
    let mut hasher = sha2::Sha512::new();
    hash_dir(package_dir, true, &mut |part| {
        match part {
            HashPart::Bytes(bytes) => hasher.update(bytes),
            HashPart::File(path) => hasher.update(read_for_hash(path)?),
        }
        Ok(())
    })?;
    Ok(hex::encode(hasher.finalize()))
}

enum HashPart<'a> {
    Bytes(&'a [u8]),
    /// A file whose content comes here.
    File(&'a std::path::Path),
}

fn read_for_hash(path: &std::path::Path) -> miette::Result<Vec<u8>> {
    std::fs::read(path)
        .into_diagnostic()
        .wrap_err_with(|| format!("failed to read {}", path.display()))
}

fn hash_dir(
    dir: &std::path::Path,
    with_modes: bool,
    hash: &mut dyn FnMut(HashPart) -> miette::Result<()>,
) -> miette::Result<()> {
    let dir = &aube_util::path::with_literal_names(dir);
    hash_dir_inner(dir, dir, with_modes, hash)
}

fn hash_dir_inner(
    base: &std::path::Path,
    current: &std::path::Path,
    with_modes: bool,
    hash: &mut dyn FnMut(HashPart) -> miette::Result<()>,
) -> miette::Result<()> {
    let mut entries: Vec<_> = std::fs::read_dir(current)
        .into_diagnostic()
        .wrap_err_with(|| format!("failed to read {}", current.display()))?
        .collect::<Result<Vec<_>, _>>()
        .into_diagnostic()
        .wrap_err_with(|| format!("failed to read {}", current.display()))?;
    entries.sort_by_key(|e| e.path());

    for entry in entries {
        let path = entry.path();
        // A tree installed by an earlier build carries one, and folding that
        // file into the hash would invalidate every cached entry exactly once,
        // for a file this cache wrote itself.
        if path
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(is_side_effects_marker_name)
        {
            continue;
        }
        let rel = path
            .strip_prefix(base)
            .into_diagnostic()
            .wrap_err_with(|| format!("failed to relativize {}", path.display()))?
            .to_string_lossy()
            .replace('\\', "/");
        // Nub's own links to the commands of bundled packages, which come and
        // go without the package changing.
        if rel == "node_modules/.bin" {
            continue;
        }
        let meta = std::fs::symlink_metadata(&path)
            .into_diagnostic()
            .wrap_err_with(|| format!("failed to stat {}", path.display()))?;
        hash(HashPart::Bytes(rel.as_bytes()))?;
        if meta.file_type().is_symlink() {
            hash(HashPart::Bytes(b"\0symlink\0"))?;
            let target = std::fs::read_link(&path)
                .into_diagnostic()
                .wrap_err_with(|| format!("failed to read symlink {}", path.display()))?;
            hash(HashPart::Bytes(target.to_string_lossy().as_bytes()))?;
        } else if meta.is_dir() {
            hash(HashPart::Bytes(b"\0dir\0"))?;
            hash_dir_inner(base, &path, with_modes, hash)?;
        } else if meta.is_file() {
            hash(HashPart::Bytes(b"\0file\0"))?;
            #[cfg(unix)]
            if with_modes {
                use std::os::unix::fs::PermissionsExt;
                let mode = (meta.permissions().mode() & 0o7777).to_le_bytes();
                hash(HashPart::Bytes(&mode))?;
            }
            hash(HashPart::File(&path))?;
        }
    }
    Ok(())
}

#[derive(Clone, Copy)]
pub(super) enum CopyMode {
    Copy,
    HardlinkOrCopy,
}

pub(super) fn copy_dir(
    src: &std::path::Path,
    dst: &std::path::Path,
    mode: CopyMode,
) -> miette::Result<()> {
    crate::commands::remove_existing(dst)?;
    std::fs::create_dir_all(dst)
        .into_diagnostic()
        .wrap_err_with(|| format!("failed to create {}", dst.display()))?;
    let (src, dst) = (
        &aube_util::path::with_literal_names(src),
        &aube_util::path::with_literal_names(dst),
    );
    copy_dir_inner(src, src, dst, mode)
}

fn copy_dir_inner(
    base: &std::path::Path,
    current: &std::path::Path,
    dst_root: &std::path::Path,
    mode: CopyMode,
) -> miette::Result<()> {
    let mut entries: Vec<_> = std::fs::read_dir(current)
        .into_diagnostic()
        .wrap_err_with(|| format!("failed to read {}", current.display()))?
        .collect::<Result<Vec<_>, _>>()
        .into_diagnostic()
        .wrap_err_with(|| format!("failed to read {}", current.display()))?;
    entries.sort_by_key(|e| e.path());

    for entry in entries {
        let path = entry.path();
        let rel = path
            .strip_prefix(base)
            .into_diagnostic()
            .wrap_err_with(|| format!("failed to relativize {}", path.display()))?;
        let dst = dst_root.join(rel);
        let meta = std::fs::symlink_metadata(&path)
            .into_diagnostic()
            .wrap_err_with(|| format!("failed to stat {}", path.display()))?;
        if meta.file_type().is_symlink() {
            if let Some(parent) = dst.parent() {
                std::fs::create_dir_all(parent)
                    .into_diagnostic()
                    .wrap_err_with(|| format!("failed to create {}", parent.display()))?;
            }
            create_symlink_like(&path, &dst, meta.file_type())?;
        } else if meta.is_dir() {
            std::fs::create_dir_all(&dst)
                .into_diagnostic()
                .wrap_err_with(|| format!("failed to create {}", dst.display()))?;
            copy_dir_inner(base, &path, dst_root, mode)?;
        } else if meta.is_file() {
            if let Some(parent) = dst.parent() {
                std::fs::create_dir_all(parent)
                    .into_diagnostic()
                    .wrap_err_with(|| format!("failed to create {}", parent.display()))?;
            }
            match mode {
                CopyMode::Copy => {
                    std::fs::copy(&path, &dst)
                        .into_diagnostic()
                        .wrap_err_with(|| format!("failed to copy {}", dst.display()))?;
                }
                CopyMode::HardlinkOrCopy => {
                    if let Err(e) = std::fs::hard_link(&path, &dst) {
                        tracing::debug!(
                            "side-effects-cache: hardlink failed for {} -> {}: {e}; copying",
                            path.display(),
                            dst.display()
                        );
                        std::fs::copy(&path, &dst)
                            .into_diagnostic()
                            .wrap_err_with(|| format!("failed to copy {}", dst.display()))?;
                    }
                }
            }
        }
    }
    Ok(())
}

#[cfg(unix)]
fn create_symlink_like(
    src: &std::path::Path,
    dst: &std::path::Path,
    _file_type: std::fs::FileType,
) -> miette::Result<()> {
    let target = std::fs::read_link(src)
        .into_diagnostic()
        .wrap_err_with(|| format!("failed to read symlink {}", src.display()))?;
    std::os::unix::fs::symlink(&target, dst)
        .into_diagnostic()
        .wrap_err_with(|| format!("failed to symlink {}", dst.display()))
}

#[cfg(windows)]
fn create_symlink_like(
    src: &std::path::Path,
    dst: &std::path::Path,
    file_type: std::fs::FileType,
) -> miette::Result<()> {
    use std::os::windows::fs::FileTypeExt;

    let target = std::fs::read_link(src)
        .into_diagnostic()
        .wrap_err_with(|| format!("failed to read symlink {}", src.display()))?;
    if file_type.is_symlink_dir() {
        aube_linker::create_dir_link(&target, dst)
    } else {
        std::os::windows::fs::symlink_file(&target, dst)
    }
    .into_diagnostic()
    .wrap_err_with(|| format!("failed to symlink {}", dst.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(
        root: &std::path::Path,
        package_dir: &std::path::Path,
        node_version: Option<&str>,
    ) -> SideEffectsCacheEntry {
        record(root, package_dir, node_version)
            .open(package_dir)
            .unwrap()
    }

    fn record(
        root: &std::path::Path,
        package_dir: &std::path::Path,
        node_version: Option<&str>,
    ) -> BuildRecord {
        let cache =
            SideEffectsCacheConfig::RestoreAndSave(SideEffectsCacheLocation { root, node_version });
        BuildRecord::new(cache, "p", "1.0.0", "links", package_dir)
    }

    fn entry_path(
        root: &std::path::Path,
        package_dir: &std::path::Path,
        node_version: Option<&str>,
    ) -> std::path::PathBuf {
        entry(root, package_dir, node_version).path().unwrap()
    }

    fn package_fixture(root: &std::path::Path) -> std::path::PathBuf {
        let pkg = root.join("pkg");
        std::fs::create_dir_all(&pkg).unwrap();
        std::fs::write(pkg.join("package.json"), "{\"name\":\"p\"}\n").unwrap();
        pkg
    }

    #[test]
    fn cache_root_is_a_sibling_of_the_versioned_virtual_store_root() {
        let dir = tempfile::tempdir().unwrap();
        let cache_dir = dir.path().join("cache");
        let store = aube_store::Store::with_dirs(dir.path().join("store/files"), cache_dir.clone())
            .with_virtual_store_dir(cache_dir.join("virtual-store/v1"));

        assert_eq!(
            side_effects_cache_root(&store),
            cache_dir.join("side-effects-v1")
        );
    }

    #[test]
    fn cache_path_segregates_by_platform() {
        let dir = tempfile::tempdir().unwrap();
        let pkg = package_fixture(dir.path());
        let s = entry_path(dir.path(), &pkg, Some("22.15.0"))
            .to_string_lossy()
            .into_owned();
        let segment = aube_lockfile::graph_hash::platform_name();
        assert!(
            s.contains(&segment),
            "cache path lacks platform segment {segment}: {s}"
        );
    }

    #[test]
    fn cache_path_segregates_by_node_major() {
        let dir = tempfile::tempdir().unwrap();
        let pkg = package_fixture(dir.path());
        let node22 = entry_path(dir.path(), &pkg, Some("22.15.0"));
        let node26 = entry_path(dir.path(), &pkg, Some("26.5.0"));
        let unknown = entry_path(dir.path(), &pkg, None);
        assert_ne!(
            node22, node26,
            "a native build under one Node major must not be restorable into another"
        );
        assert_eq!(
            node22,
            entry_path(dir.path(), &pkg, Some("22.16.0")),
            "NODE_MODULE_VERSION tracks the major, so a minor bump must stay a cache hit"
        );
        assert_ne!(
            unknown, node22,
            "an unresolved Node version must not collide with a known engine"
        );
        assert_ne!(unknown, node26);
        assert!(
            unknown
                .to_string_lossy()
                .contains(&aube_lockfile::graph_hash::platform_name()),
            "unresolved Node version should still key on the platform: {}",
            unknown.display()
        );
    }

    #[test]
    fn a_non_default_lifecycle_shell_gets_its_own_cache_key() {
        let engine = "win32-x64-node26".to_string();
        assert_eq!(
            keyed_on_shell(engine.clone(), UNKEYED_SHELL_ID),
            engine,
            "entries from before the shell was keyed must keep their existing key"
        );
        let other = if cfg!(windows) { "sh" } else { "bash" };
        assert_eq!(
            keyed_on_shell(engine.clone(), other),
            format!("{engine}-{other}"),
            "a build from another shell must not be restorable under the default shell"
        );
    }

    #[test]
    fn side_effects_marker_accepts_only_sha512_hex() {
        let dir = tempfile::tempdir().unwrap();
        let marker_path = dir.path().join("marker");

        std::fs::write(&marker_path, "../../evil").unwrap();
        assert!(read_valid_side_effects_marker(&marker_path).is_none());

        std::fs::write(
            &marker_path,
            format!(
                "v2\ndarwin-arm64-node26\n{}\n{}\n",
                "z".repeat(128),
                "B".repeat(128)
            ),
        )
        .unwrap();
        assert!(
            read_valid_side_effects_marker(&marker_path).is_none(),
            "a non-hex hash must be rejected however it is prefixed"
        );

        std::fs::write(
            &marker_path,
            format!("v1\n{}\n{}\n", "A".repeat(128), "B".repeat(128)),
        )
        .unwrap();
        assert!(
            read_valid_side_effects_marker(&marker_path).is_none(),
            "an engine-less v1 marker cannot rule out an ABI mismatch, so it is not accepted"
        );

        std::fs::write(
            &marker_path,
            format!(
                "v2\ndarwin-arm64-node26\n{}\n{}\n",
                "A".repeat(128),
                "B".repeat(128)
            ),
        )
        .unwrap();
        let current = read_valid_side_effects_marker(&marker_path).unwrap();
        assert_eq!(current.engine, "darwin-arm64-node26");
        assert_eq!(current.input_hash, "a".repeat(128));
        assert_eq!(current.output_hash, "b".repeat(128));
    }

    #[test]
    fn already_applied_requires_the_marker_to_name_the_same_engine() {
        let dir = tempfile::tempdir().unwrap();
        let pkg = package_fixture(dir.path());
        let root = dir.path().join("cache");

        entry(&root, &pkg, Some("26.5.0"))
            .save(&pkg, false)
            .unwrap();
        assert!(
            matches!(
                entry(&root, &pkg, Some("26.5.0"))
                    .restore_if_available(&pkg)
                    .unwrap(),
                SideEffectsCacheRestore::AlreadyApplied
            ),
            "the same engine that built this directory must still skip the rebuild"
        );

        let node22 = entry(&root, &pkg, Some("22.15.0"));
        assert!(
            matches!(
                node22.restore_if_available(&pkg).unwrap(),
                SideEffectsCacheRestore::Miss
            ),
            "another engine's marker must not stand in for this engine's missing entry"
        );
        node22.save(&pkg, false).unwrap();

        // The directory now holds Node 22's build while Node 26's entry
        // still exists under the same input hash — the case that used to
        // skip and leave a wrong-ABI addon in place.
        assert!(
            matches!(
                entry(&root, &pkg, Some("26.5.0"))
                    .restore_if_available(&pkg)
                    .unwrap(),
                SideEffectsCacheRestore::Restored
            ),
            "a directory built under another engine must be restored, not skipped"
        );
    }

    /// A script can load what its package depends on, so a build is right only for the
    /// links it was made with.
    #[test]
    fn a_build_is_restored_only_for_the_links_it_was_made_with() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("cache");
        let restore = |project: &str, links: &str| {
            let pkg = package_fixture(&dir.path().join(project));
            let mut record = record(&root, &pkg, None);
            record.graph_hash = links.to_owned();
            let entry = record.open(&pkg).unwrap();
            match entry.restore_if_available(&pkg).unwrap() {
                SideEffectsCacheRestore::Restored => {}
                SideEffectsCacheRestore::AlreadyApplied => panic!("{project} is new"),
                SideEffectsCacheRestore::Miss => {
                    std::fs::write(pkg.join("built"), project).unwrap();
                    entry.save(&pkg, false).unwrap();
                }
            }
            std::fs::read_to_string(pkg.join("built")).unwrap()
        };
        assert_eq!(restore("first", "host@1"), "first");
        assert_eq!(restore("second", "host@2"), "second");
        assert_eq!(restore("third", "host@1"), "first");
        assert_eq!(restore("fourth", "host@2"), "second");
    }

    #[test]
    fn a_cached_build_that_lost_its_content_is_made_again() {
        type Damage = fn(&std::path::Path);
        let damages: [(&str, Damage); 3] = [
            ("empty", |build| {
                std::fs::write(build.join("built"), "").unwrap()
            }),
            ("without its hash", |build| {
                std::fs::remove_file(content_hash_file(build)).unwrap()
            }),
            ("without a file", |build| {
                std::fs::remove_file(build.join("built")).unwrap()
            }),
        ];
        for (what, damage) in damages {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path().join("cache");
            let install = |project: &str| {
                let pkg = package_fixture(&dir.path().join(project));
                let entry = entry(&root, &pkg, None);
                let found = entry.restore_if_available(&pkg).unwrap();
                let is_restored = matches!(found, SideEffectsCacheRestore::Restored);
                if !is_restored {
                    assert!(!pkg.join("built").exists(), "{what}: nothing of it is used");
                    entry.begin_build(&pkg).unwrap();
                    std::fs::write(pkg.join("built"), "whole").unwrap();
                    entry.save(&pkg, false).unwrap();
                }
                assert_eq!(std::fs::read(pkg.join("built")).unwrap(), b"whole");
                let mut names: Vec<_> = std::fs::read_dir(&pkg)
                    .unwrap()
                    .map(|file| file.unwrap().file_name())
                    .collect();
                names.sort();
                assert_eq!(names, ["built", "package.json"], "{what}");
                assert!(self::entry(&root, &pkg, None).already_applied, "{what}");
                (is_restored, entry.path().unwrap())
            };

            let (is_restored, cached) = install("first");
            assert!(!is_restored);
            assert!(install("second").0);
            damage(&cached);
            assert!(!install("third").0, "{what}");
            #[cfg(unix)]
            {
                // As linking a command does it, in a project that has a hard link.
                use std::os::unix::fs::PermissionsExt;
                let executable = std::fs::Permissions::from_mode(0o755);
                std::fs::set_permissions(cached.join("built"), executable).unwrap();
            }
            assert!(install("fourth").0, "{what}");
        }
    }

    #[test]
    fn engineless_marker_restores_rather_than_skipping() {
        let dir = tempfile::tempdir().unwrap();
        let pkg = package_fixture(dir.path());
        let root = dir.path().join("cache");

        let saved = entry(&root, &pkg, Some("26.5.0"));
        saved.save(&pkg, false).unwrap();
        // Downgrade the marker to the engine-less form an older build wrote.
        std::fs::write(
            aube_linker::build_marker_path(&pkg, "p"),
            format!("v1\n{}\n{}\n", saved.input_hash, saved.input_hash),
        )
        .unwrap();

        let reread = entry(&root, &pkg, Some("26.5.0"));
        assert_eq!(
            reread.input_hash, saved.input_hash,
            "an engineless marker leaves the entry keyed on the directory's own hash"
        );
        assert!(
            matches!(
                reread.restore_if_available(&pkg).unwrap(),
                SideEffectsCacheRestore::Restored
            ),
            "an engineless marker must degrade to a restore, never to a skip"
        );
        assert!(
            matches!(
                entry(&root, &pkg, Some("26.5.0"))
                    .restore_if_available(&pkg)
                    .unwrap(),
                SideEffectsCacheRestore::AlreadyApplied
            ),
            "the restore restamps the marker, so the skip returns on the next install"
        );
    }

    #[test]
    fn a_failed_build_has_ended_but_vouches_for_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let pkg = package_fixture(dir.path());
        assert!(!build_ended(&pkg, "p"));

        record(dir.path(), &pkg, None).record_failed();

        assert!(build_ended(&pkg, "p"));
        assert!(matches!(
            entry(dir.path(), &pkg, None)
                .restore_if_available(&pkg)
                .unwrap(),
            SideEffectsCacheRestore::Miss
        ));
    }

    /// Killed at any moment of a build, the package is put back as it was, and the
    /// next build starts from that.
    #[test]
    fn a_build_that_did_not_finish_leaves_the_package_as_it_was() {
        for killed_before_the_copy in [true, false] {
            let dir = tempfile::tempdir().unwrap();
            let pkg = package_fixture(dir.path());
            let root = dir.path().join("cache");
            let before = hash_dir_for_side_effects_cache(&pkg).unwrap();
            let copying = beside_marker(&aube_linker::build_marker_path(&pkg, "p"), "copying");

            if killed_before_the_copy {
                std::fs::create_dir(&copying).unwrap();
                std::fs::write(copying.join("half"), "").unwrap();
            }
            entry(&root, &pkg, None).begin_build(&pkg).unwrap();
            std::fs::write(pkg.join("half"), "written").unwrap();
            std::fs::remove_file(pkg.join("package.json")).unwrap();
            assert!(
                readable_dir(&pkg, "p")
                    .unwrap()
                    .join("package.json")
                    .exists()
            );

            let next = entry(&root, &pkg, None);
            assert_eq!(hash_dir_for_side_effects_cache(&pkg).unwrap(), before);
            assert_eq!(next.input_hash, before);

            next.begin_build(&pkg).unwrap();
            std::fs::write(pkg.join("built"), "").unwrap();
            next.save(&pkg, false).unwrap();
            assert!(entry(&root, &pkg, None).already_applied);
            assert!(pkg.join("built").exists());
        }
    }

    /// A new number in the engine's name has every package built again. Where that fails,
    /// the project keeps the build from before, and the next install tries again.
    #[test]
    fn a_failed_build_keeps_the_one_from_before_the_engines_number() {
        for (from, kept) in [
            ("in place", true),
            ("the cache", true),
            ("another entry of the shared store", true),
            ("an entry with other content", false),
            ("nowhere", false),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path().join("cache");
            let package = |entry: &str| {
                let pkg = dir.path().join(entry).join("node_modules/p");
                std::fs::create_dir_all(&pkg).unwrap();
                std::fs::write(pkg.join("package.json"), "{\"name\":\"p\"}\n").unwrap();
                pkg
            };
            let built = |pkg: &std::path::Path| std::fs::read_to_string(pkg.join("built")).ok();
            let node = Some("24.0.0");
            let engine_before = aube_lockfile::graph_hash::engine_name_default("24.0.0").0;

            let old = package("p@1.0.0-aa");
            if from == "an entry with other content" {
                std::fs::write(old.join("patched"), "").unwrap();
            }
            let mut record_before = record(&root, &old, node);
            record_before.engine = keyed_on_shell(engine_before.clone(), &record_before.shell_id);
            record_before.cache_dir = Some(root.join("p@0.0.0").join(&record_before.engine));
            let before = record_before.open(&old).unwrap();
            before.begin_build(&old).unwrap();
            std::fs::write(old.join("built"), "before").unwrap();
            before.save(&old, false).unwrap();
            let filed_before = root.join("p@0.0.0").join(&before.record.engine);
            let filed_before = filed_before.join(&before.input_hash);
            std::fs::rename(before.path().unwrap(), filed_before).unwrap();

            let pkg = if from == "in place" {
                old.clone()
            } else {
                package("p@1.0.0-bb")
            };
            if from != "the cache" {
                std::fs::remove_dir_all(&root).unwrap();
            }
            if ["the cache", "nowhere"].contains(&from) {
                std::fs::remove_dir_all(dir.path().join("p@1.0.0-aa")).unwrap();
            }

            for _ in 0..2 {
                let next = entry(&root, &pkg, node);
                let found = next.restore_if_available(&pkg).unwrap();
                assert!(matches!(found, SideEffectsCacheRestore::Miss), "{from}");
                next.begin_build(&pkg).unwrap();
                std::fs::write(pkg.join("built"), "half").unwrap();
                let keeps = next.keep_earlier_build(engine_before.clone(), &pkg);
                assert_eq!(keeps.unwrap(), kept, "{from}");
                if kept {
                    assert_eq!(built(&pkg).as_deref(), Some("before"), "{from}");
                }
            }

            let next = entry(&root, &pkg, node);
            next.begin_build(&pkg).unwrap();
            if from != "in place" {
                assert_eq!(built(&pkg), None, "{from}: starts from the package itself");
            }
            std::fs::write(pkg.join("built"), "again").unwrap();
            next.save(&pkg, false).unwrap();
            assert!(entry(&root, &pkg, node).already_applied, "{from}");
        }
    }

    /// Other projects read a package of the shared store while a restore runs, so
    /// the package stays whole until the restored copy is complete.
    #[cfg(unix)]
    #[test]
    fn a_restore_that_stops_part_way_leaves_the_package_whole() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let pkg = package_fixture(dir.path());
        let root = dir.path().join("cache");
        let built = entry(&root, &pkg, None);
        built.begin_build(&pkg).unwrap();
        std::fs::write(pkg.join("built"), "").unwrap();
        built.save(&pkg, false).unwrap();
        std::fs::remove_file(aube_linker::build_marker_path(&pkg, "p")).unwrap();
        std::fs::remove_file(pkg.join("built")).unwrap();
        // Copied before `package.json`, and unreadable, so the copy stops there.
        let unreadable = built.path().unwrap().join("a");
        std::fs::create_dir(&unreadable).unwrap();
        std::fs::set_permissions(&unreadable, std::fs::Permissions::from_mode(0o000)).unwrap();
        if std::fs::read_dir(&unreadable).is_ok() {
            return; // root reads it anyway
        }

        let stopped = entry(&root, &pkg, None).restore_if_available(&pkg);
        assert!(stopped.is_err());
        assert!(pkg.join("package.json").exists(), "the package is whole");

        std::fs::remove_dir(&unreadable).unwrap();
        let restored = entry(&root, &pkg, None).restore_if_available(&pkg).unwrap();
        assert!(matches!(restored, SideEffectsCacheRestore::Restored));
        assert!(pkg.join("built").exists() && pkg.join("package.json").exists());
    }

    /// Nub links the commands of bundled packages there, before or after the
    /// build and differently from one release to the next.
    #[test]
    fn linked_commands_are_not_package_content() {
        let dir = tempfile::tempdir().unwrap();
        let pkg = package_fixture(dir.path());
        let root = dir.path().join("cache");
        std::fs::create_dir_all(pkg.join("node_modules/bundled")).unwrap();
        entry(&root, &pkg, None).save(&pkg, false).unwrap();

        std::fs::create_dir(pkg.join("node_modules/.bin")).unwrap();
        std::fs::write(pkg.join("node_modules/.bin/tool"), "").unwrap();

        assert!(entry(&root, &pkg, None).already_applied);
    }

    #[test]
    fn applied_marker_survives_reusable_cache_cleanup() {
        let dir = tempfile::tempdir().unwrap();
        let pkg = package_fixture(dir.path());
        let cache = dir.path().join("cache");

        let saved = entry(&cache, &pkg, Some("26.5.0"));
        std::fs::write(pkg.join("built.node"), "built").unwrap();
        saved.save(&pkg, false).unwrap();
        std::fs::remove_dir_all(&cache).unwrap();

        let reread = entry(&cache, &pkg, Some("26.5.0"));
        assert!(!reread.path().unwrap().exists());
        assert!(matches!(
            reread.restore_if_available(&pkg).unwrap(),
            SideEffectsCacheRestore::AlreadyApplied
        ));
    }

    #[test]
    fn stale_marker_does_not_skip_rebuild() {
        let dir = tempfile::tempdir().unwrap();
        let pkg = package_fixture(dir.path());
        let cache = dir.path().join("cache");

        let saved = entry(&cache, &pkg, Some("26.5.0"));
        std::fs::write(pkg.join("built.node"), "built").unwrap();
        saved.save(&pkg, false).unwrap();
        std::fs::remove_dir_all(&cache).unwrap();
        std::fs::remove_file(pkg.join("built.node")).unwrap();

        assert!(matches!(
            entry(&cache, &pkg, Some("26.5.0"))
                .restore_if_available(&pkg)
                .unwrap(),
            SideEffectsCacheRestore::Miss
        ));
    }

    #[test]
    fn a_restored_build_was_used_today() {
        let dir = tempfile::tempdir().unwrap();
        let pkg = package_fixture(dir.path());
        let cache = dir.path().join("cache");

        let original = entry(&cache, &pkg, Some("26.5.0"));
        std::fs::write(pkg.join("built.node"), "build").unwrap();
        original.save(&pkg, false).unwrap();
        let saved = original.path().unwrap();
        let last_month = std::time::SystemTime::now() - std::time::Duration::from_secs(40 * 86_400);
        aube_util::fs::set_dir_date(&saved, last_month).unwrap();
        assert_eq!(cached_builds(&cache).len(), 1);
        assert!(cached_builds(&cache)[0].1 < last_month + std::time::Duration::from_secs(60));

        // Another project, which has the package as it was published.
        let other = package_fixture(&dir.path().join("other"));
        assert!(matches!(
            entry(&cache, &other, Some("26.5.0"))
                .restore_if_available(&other)
                .unwrap(),
            SideEffectsCacheRestore::Restored
        ));
        let (path, used) = cached_builds(&cache).pop().unwrap();
        assert_eq!(path, saved);
        assert!(used.elapsed().unwrap_or_default().as_secs() < 3600);

        // Hard links keep the project's copy.
        let month = std::time::Duration::from_secs(30 * 86_400);
        remove_cached_builds(&cache, std::slice::from_ref(&path), month);
        assert_eq!(cached_builds(&cache).len(), 1, "it was restored since");
        remove_cached_builds(&cache, &[path], std::time::Duration::ZERO);
        assert!(cached_builds(&cache).is_empty());
        assert_eq!(std::fs::read_dir(&cache).unwrap().count(), 0);
        assert_eq!(
            std::fs::read_to_string(other.join("built.node")).unwrap(),
            "build"
        );
    }

    #[test]
    fn a_build_removed_during_its_restore_is_a_miss() {
        const FILES: usize = 200;
        let dir = tempfile::tempdir().unwrap();
        let pkg = package_fixture(dir.path());
        let cache = dir.path().join("cache");
        let original = entry(&cache, &pkg, Some("26.5.0"));
        for file in 0..FILES {
            std::fs::write(pkg.join(file.to_string()), "built").unwrap();
        }
        let saved = [original.path().unwrap()];
        for round in 0..20 {
            original.save(&pkg, false).unwrap();
            let other = package_fixture(&dir.path().join(round.to_string()));
            let restoring = entry(&cache, &other, Some("26.5.0"));
            let restored = std::thread::scope(|scope| {
                scope.spawn(|| {
                    std::thread::sleep(std::time::Duration::from_micros(200 * round));
                    remove_cached_builds(&cache, &saved, std::time::Duration::ZERO);
                });
                restoring.restore_if_available(&other).unwrap()
            });
            let left = std::fs::read_dir(&other).unwrap().count();
            match restored {
                SideEffectsCacheRestore::Restored => assert_eq!(left, FILES + 1),
                SideEffectsCacheRestore::Miss => assert_eq!(left, 1, "it still needs its build"),
                SideEffectsCacheRestore::AlreadyApplied => panic!("it was never built here"),
            }
        }
    }

    #[test]
    fn changed_package_does_not_restore_stale_snapshot() {
        let dir = tempfile::tempdir().unwrap();
        let pkg = package_fixture(dir.path());
        let cache = dir.path().join("cache");

        let original = entry(&cache, &pkg, Some("26.5.0"));
        std::fs::write(pkg.join("built.node"), "old build").unwrap();
        original.save(&pkg, false).unwrap();
        std::fs::write(
            pkg.join("package.json"),
            "{\"name\":\"p\",\"revision\":2}\n",
        )
        .unwrap();
        std::fs::remove_file(pkg.join("built.node")).unwrap();

        let changed = entry(&cache, &pkg, Some("26.5.0"));
        assert_ne!(changed.path(), original.path());
        assert!(matches!(
            changed.restore_if_available(&pkg).unwrap(),
            SideEffectsCacheRestore::Miss
        ));
    }

    #[test]
    fn package_supplied_marker_is_not_installer_state() {
        let dir = tempfile::tempdir().unwrap();
        let pkg = package_fixture(dir.path());
        // A tarball that ships the LEGACY in-package marker name must not be
        // able to claim its own build is already applied.
        std::fs::write(
            pkg.join(".nub-side-effects-cache"),
            format!("v2\nany-engine\n{}\n{}\n", "a".repeat(128), "b".repeat(128)),
        )
        .unwrap();

        assert!(matches!(
            entry(dir.path(), &pkg, Some("26.5.0"))
                .restore_if_available(&pkg)
                .unwrap(),
            SideEffectsCacheRestore::Miss
        ));
    }
}
