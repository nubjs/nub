use crate::{
    LocalSource, LockedPackage, LockfileGraph, bun, kept_lockfile_dir, npm, on_disk, pnpm, yarn,
};
use aube_util::pkg::PlainRanges;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

/// Which source lockfile format was parsed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LockfileKind {
    /// `aube-lock.yaml` — aube's default lockfile when no existing
    /// lockfile is present. Same on-disk format as pnpm v9 for now
    /// (we piggyback on pnpm::read/write).
    Aube,
    /// `pnpm-lock.yaml` — pnpm v9 format. If this is the existing
    /// project lockfile, aube reads and writes it in place.
    Pnpm,
    Npm,
    /// `yarn.lock` v1 (classic yarn). Line-based text format with
    /// 2-space indented fields.
    Yarn,
    /// `yarn.lock` v2+ (yarn berry). YAML format with `__metadata:`
    /// header, `resolution:` / `checksum:` fields, and
    /// `languageName` / `linkType`. Same filename as `Yarn`; detection
    /// peeks at the content for the `__metadata:` marker to pick
    /// between the two.
    YarnBerry,
    NpmShrinkwrap,
    Bun,
}

/// What the project knows and its lockfile doesn't say. Defaults preserve the
/// historic strict parser behavior.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ParseOptions {
    pub strict_store_integrity: bool,
    /// `excludeLinksFromLockfile` leaves the link of a plain range out of the lockfile,
    /// and so says nothing of one that has no row: a link, or a package added since.
    /// A link by default: only an install goes by its own settings, since only it
    /// refuses a lockfile that lacks a package.
    pub plain_ranges: PlainRanges,
}

impl Default for ParseOptions {
    fn default() -> Self {
        Self {
            strict_store_integrity: true,
            plain_ranges: PlainRanges::Projects,
        }
    }
}

/// What becomes of a required package that is made for another machine, by its `os`,
/// `cpu` and `libc`. An optional one is always left out.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum RequiredElsewhere {
    /// As pnpm does.
    #[default]
    Installed,
    /// As Yarn 2 and later do.
    LeftOut,
    /// Where `os` or `cpu` rules it out and it is from a registry: Bun knows of no
    /// other package where it runs, and goes by `libc` for optional ones alone.
    LeftOutAsInBun,
}

impl LockfileKind {
    /// Every kind, for a test that has to cover them all.
    pub const ALL: [LockfileKind; 7] = [
        LockfileKind::Aube,
        LockfileKind::Pnpm,
        LockfileKind::Npm,
        LockfileKind::NpmShrinkwrap,
        LockfileKind::Yarn,
        LockfileKind::YarnBerry,
        LockfileKind::Bun,
    ];

    pub fn filename(self) -> &'static str {
        match self {
            LockfileKind::Aube => aube_util::embedder().lockfile_basename,
            LockfileKind::Pnpm => "pnpm-lock.yaml",
            LockfileKind::Npm => "package-lock.json",
            LockfileKind::Yarn | LockfileKind::YarnBerry => "yarn.lock",
            LockfileKind::NpmShrinkwrap => "npm-shrinkwrap.json",
            LockfileKind::Bun => "bun.lock",
        }
    }

    /// Whether the format is npm's, under either name it gives the file. npm
    /// reads and writes a shrinkwrap exactly as it does a package-lock.json, so
    /// ask this rather than compare with one of the two.
    pub fn is_npm(self) -> bool {
        match self {
            LockfileKind::Npm | LockfileKind::NpmShrinkwrap => true,
            LockfileKind::Aube
            | LockfileKind::Pnpm
            | LockfileKind::Yarn
            | LockfileKind::YarnBerry
            | LockfileKind::Bun => false,
        }
    }

    /// Whether a project's own required peers are among its dependencies when
    /// `auto-install-peers` is on, as pnpm, npm 7+ and Bun install them. Yarn
    /// installs none, so a yarn.lock never lists them. Exhaustive, so a new
    /// kind has to answer.
    pub fn records_importer_peers(self) -> bool {
        match self {
            LockfileKind::Yarn | LockfileKind::YarnBerry => false,
            LockfileKind::Aube
            | LockfileKind::Pnpm
            | LockfileKind::Npm
            | LockfileKind::NpmShrinkwrap
            | LockfileKind::Bun => true,
        }
    }

    /// Whether a project's own *optional* peers are among its dependencies too.
    /// pnpm's `autoInstallPeers` installs every peer a project declares, and its
    /// frozen install refuses a lockfile that lacks one. npm and Bun leave an
    /// optional peer to the project, and so do installs that write `nub.lock`.
    pub fn records_optional_importer_peers(self) -> bool {
        self == LockfileKind::Pnpm
    }

    /// Whether the format records which copy of each peer every package was
    /// resolved against. A graph read from any other format needs the
    /// peer-context pass before it is linked or written as one that does.
    /// Exhaustive, so a new kind has to answer.
    pub fn records_peer_contexts(self) -> bool {
        match self {
            LockfileKind::Aube | LockfileKind::Pnpm => true,
            LockfileKind::Npm
            | LockfileKind::NpmShrinkwrap
            | LockfileKind::Yarn
            | LockfileKind::YarnBerry
            | LockfileKind::Bun => false,
        }
    }

    /// Whether an optional dependency is left out when the running Node doesn't
    /// meet its `engines.node`. npm and pnpm do it; Bun and Yarn 2 and later
    /// install the package. Yarn 1 leaves it out too, unless `.yarnrc` sets
    /// `ignore-engines`, which isn't read here, so it is installed.
    pub fn skips_optional_by_engine(self) -> bool {
        match self {
            LockfileKind::Aube
            | LockfileKind::Pnpm
            | LockfileKind::Npm
            | LockfileKind::NpmShrinkwrap => true,
            LockfileKind::Yarn | LockfileKind::YarnBerry | LockfileKind::Bun => false,
        }
    }

    /// Whether `engine-strict` refuses an install over an `engines.node` that the
    /// running Node doesn't meet. npm and pnpm have the setting, and Yarn 1 refuses
    /// without one. Bun and Yarn 2 and later never compare the field, so the
    /// setting is a leftover there. Exhaustive, so a new kind has to answer.
    pub fn honors_engine_strict(self) -> bool {
        match self {
            LockfileKind::Aube
            | LockfileKind::Pnpm
            | LockfileKind::Npm
            | LockfileKind::NpmShrinkwrap
            | LockfileKind::Yarn => true,
            LockfileKind::YarnBerry | LockfileKind::Bun => false,
        }
    }

    /// What an install does with a package that something requires and that
    /// doesn't run on this machine. npm and Yarn 1 refuse to install one, which
    /// no install here does. Exhaustive, so a new kind has to answer.
    pub fn required_elsewhere(self) -> RequiredElsewhere {
        match self {
            LockfileKind::Aube
            | LockfileKind::Pnpm
            | LockfileKind::Npm
            | LockfileKind::NpmShrinkwrap
            | LockfileKind::Yarn => RequiredElsewhere::Installed,
            LockfileKind::YarnBerry => RequiredElsewhere::LeftOut,
            LockfileKind::Bun => RequiredElsewhere::LeftOutAsInBun,
        }
    }

    /// Whether the format's own tool leaves a project's dependency on a tag, such as
    /// `latest`, at the locked version when something else is added. pnpm did up to
    /// version 10, and `pnpm_11` says that this is a later one.
    pub fn keeps_locked_tags(self, pnpm_11: bool) -> bool {
        match self {
            LockfileKind::Pnpm => !pnpm_11,
            LockfileKind::Aube
            | LockfileKind::Npm
            | LockfileKind::NpmShrinkwrap
            | LockfileKind::Yarn
            | LockfileKind::YarnBerry
            | LockfileKind::Bun => true,
        }
    }

    /// Whether the format's own tool binds a range its lockfile does not hold
    /// yet to the highest locked version that satisfies it, rather than asking
    /// the registry. pnpm takes it from the versions the lockfile prefers, and
    /// Bun does too. npm reuses only the copy a package would find on its
    /// `node_modules` path, and Yarn resolves a new range from the registry.
    /// The lockfile named for the embedder is pnpm's format and goes as pnpm's.
    pub fn reuses_highest_locked_version(self) -> bool {
        match self {
            LockfileKind::Aube | LockfileKind::Pnpm | LockfileKind::Bun => true,
            LockfileKind::Npm
            | LockfileKind::NpmShrinkwrap
            | LockfileKind::Yarn
            | LockfileKind::YarnBerry => false,
        }
    }

    /// Whether the format's own tool records a package under its version where a project
    /// depends on the address of its archive on the configured registry. The lockfile named
    /// for the embedder goes as pnpm's.
    pub fn records_archives_by_version(self) -> bool {
        match self {
            LockfileKind::Aube | LockfileKind::Pnpm => true,
            LockfileKind::Npm
            | LockfileKind::NpmShrinkwrap
            | LockfileKind::Yarn
            | LockfileKind::YarnBerry
            | LockfileKind::Bun => false,
        }
    }

    /// Whether each archive that a package is from needs its hash there. A commit at GitHub,
    /// GitLab, or Bitbucket is the archive that the host serves of it. The others have the
    /// commit, and do without a hash. The lockfile named for the embedder goes as pnpm's.
    pub fn records_archive_hashes(self) -> bool {
        match self {
            LockfileKind::Aube | LockfileKind::Pnpm => true,
            LockfileKind::Npm
            | LockfileKind::NpmShrinkwrap
            | LockfileKind::Yarn
            | LockfileKind::YarnBerry
            | LockfileKind::Bun => false,
        }
    }

    /// Whether the format's dedupe moves each range to the highest version the
    /// lockfile holds that satisfies it, as Yarn's does. In the others some versions
    /// are preferred, such as those that a project itself asks for.
    pub fn dedupes_to_highest_version(self) -> bool {
        match self {
            LockfileKind::Yarn | LockfileKind::YarnBerry => true,
            LockfileKind::Aube
            | LockfileKind::Pnpm
            | LockfileKind::Npm
            | LockfileKind::NpmShrinkwrap
            | LockfileKind::Bun => false,
        }
    }

    /// Whether the format's dedupe moves a direct dependency to another version
    /// even when no package drops out, so a check reports the move alone.
    /// pnpm's and Yarn's do. npm's moves one only to drop a copy. Bun has none,
    /// and its lockfile and the one named for the embedder go as pnpm's.
    pub fn dedupe_reports_moved_dependencies(self) -> bool {
        match self {
            LockfileKind::Npm | LockfileKind::NpmShrinkwrap => false,
            LockfileKind::Aube
            | LockfileKind::Pnpm
            | LockfileKind::Yarn
            | LockfileKind::YarnBerry
            | LockfileKind::Bun => true,
        }
    }

    /// Whether the format's own tool writes the lockfile in place when a rename
    /// cannot replace it: one bind-mounted into a container (EBUSY), or held
    /// open on Windows without delete sharing. npm and Yarn write every file in
    /// place; pnpm and Bun stop with the rename's error, leaving the lockfile
    /// and `package.json` as they were. The lockfile named for the embedder is
    /// pnpm's format and goes as pnpm's does.
    pub fn written_in_place_when_rename_refused(self) -> bool {
        match self {
            LockfileKind::Npm
            | LockfileKind::NpmShrinkwrap
            | LockfileKind::Yarn
            | LockfileKind::YarnBerry => true,
            LockfileKind::Aube | LockfileKind::Pnpm | LockfileKind::Bun => false,
        }
    }

    /// Whether the format records the range a package declares each dependency with.
    /// pnpm's has the version it got, and lists a dependency that is a peer as well
    /// the way it lists any peer.
    pub fn records_declared_ranges(self) -> bool {
        match self {
            LockfileKind::Aube | LockfileKind::Pnpm => false,
            LockfileKind::Npm
            | LockfileKind::NpmShrinkwrap
            | LockfileKind::Yarn
            | LockfileKind::YarnBerry
            | LockfileKind::Bun => true,
        }
    }

    /// Whether an entry says where its archive is, in Bun's only for a registry other than
    /// npm's. npm does without, but Yarn 1 takes an entry that doesn't for none at all, and
    /// picks a version afresh.
    pub fn records_tarball_url(self) -> bool {
        match self {
            LockfileKind::Npm
            | LockfileKind::NpmShrinkwrap
            | LockfileKind::Yarn
            | LockfileKind::Bun => true,
            LockfileKind::Aube | LockfileKind::Pnpm | LockfileKind::YarnBerry => false,
        }
    }
}

/// Atomic lockfile write. Tempfile in the same dir, rename over the
/// target. Every format writer goes through this so a crash or Ctrl+C
/// mid-write cannot leave a truncated lockfile on disk. Rename is
/// atomic on POSIX, on Windows MoveFileEx gives the same guarantee
/// post Win10. A lockfile the rename cannot replace is written in
/// place or refused as `format`'s own tool does, see
/// [`LockfileKind::written_in_place_when_rename_refused`].
pub(crate) fn atomic_write_lockfile(
    path: &Path,
    body: &[u8],
    format: LockfileKind,
) -> Result<(), Error> {
    let file = on_disk(path);
    let write = || {
        if let Some(kept) = file.parent().filter(|_| *file != *path) {
            std::fs::create_dir_all(kept)?;
        }
        if format.written_in_place_when_rename_refused() {
            aube_util::fs_atomic::atomic_write(&file, body)
        } else {
            aube_util::fs_atomic::atomic_write_or_fail(&file, body)
        }
    };
    write().map_err(|e| Error::Io(file.to_path_buf(), e))
}

/// Write a lockfile to the given project directory using aube's default
/// filename (`aube-lock.yaml`, or `aube-lock.<branch>.yaml` when branch
/// lockfiles are enabled).
pub fn write_lockfile(
    project_dir: &Path,
    graph: &LockfileGraph,
    manifest: &aube_manifest::PackageJson,
) -> Result<(), Error> {
    write_lockfile_as(project_dir, graph, manifest, LockfileKind::Aube)?;
    Ok(())
}

/// Collapse peer-context variants from `graph` into a single map keyed
/// by `"name@version"`, pointing at the first-seen package. Several
/// writers (npm, yarn, …) share this shape: one canonical entry per
/// `(name, version)` pair regardless of how many peer suffixes the
/// full graph emits.
pub fn build_canonical_map(graph: &LockfileGraph) -> BTreeMap<String, &LockedPackage> {
    let mut canonical: BTreeMap<String, &LockedPackage> = BTreeMap::new();
    for pkg in graph.packages.values() {
        canonical.entry(pkg.source_key()).or_insert(pkg);
    }
    canonical
}

/// Write a lockfile using the project's resolved lockfile kind —
/// the existing lockfile's format, the format of the package manager
/// `package.json` declares when no lockfile exists yet, or
/// `aube-lock.yaml` when neither pins one. Errors when the
/// declaration contradicts the on-disk lockfiles or several tools'
/// lockfiles coexist undeclared (see
/// [`crate::resolve_project_lockfile_kind`]).
///
/// This is the default write path for commands that mutate the active
/// project graph (`install`, `add`, `remove`, `update`, `dedupe`, ...).
pub fn write_lockfile_preserving_existing(
    project_dir: &Path,
    graph: &LockfileGraph,
    manifest: &aube_manifest::PackageJson,
) -> Result<PathBuf, Error> {
    let kind = crate::detect::resolve_project_lockfile_kind(project_dir)?
        .kind()
        .unwrap_or(LockfileKind::Aube);
    write_lockfile_as(project_dir, graph, manifest, kind)
}

/// Write `graph` in the requested lockfile format into `project_dir`.
///
/// Returns the path that was actually written (useful for logging
/// since `Aube` may resolve to a branch-specific filename). Callers
/// that want to preserve whatever format was already on disk should
/// pair this with [`detect_existing_lockfile_kind`].
///
/// All supported formats: `Aube`, `Pnpm`, `Npm`, `NpmShrinkwrap`,
/// `Yarn`, and `Bun`. This preserves the lockfile kind that already
/// exists in the project; callers should pass `Aube` only when no
/// lockfile exists yet. See each writer module's doc comment for
/// per-format lossy areas (peer contexts, `resolved` URLs, etc.).
pub fn write_lockfile_as(
    project_dir: &Path,
    graph: &LockfileGraph,
    manifest: &aube_manifest::PackageJson,
    kind: LockfileKind,
) -> Result<PathBuf, Error> {
    let no_churn = aube_util::embedder().no_churn_lockfile_write;
    write_lockfile_with(project_dir, graph, manifest, kind, no_churn)
}

/// [`write_lockfile_as`] without the embedder's no-churn guard, for an explicit
/// request to rewrite the file. The guard compares resolved graphs, and a graph
/// does not carry everything a lockfile records (npm's `dev` / `optional` flags
/// are derived on write), so a graph-equal file can still be wrong on disk.
pub fn rewrite_lockfile_as(
    project_dir: &Path,
    graph: &LockfileGraph,
    manifest: &aube_manifest::PackageJson,
    kind: LockfileKind,
) -> Result<PathBuf, Error> {
    write_lockfile_with(project_dir, graph, manifest, kind, false)
}

/// `graph` as the next install reads it from the `kind` lockfile that a write of it leaves
/// in `project_dir`, which isn't written here.
pub fn as_locked(
    project_dir: &Path,
    graph: &LockfileGraph,
    manifest: &aube_manifest::PackageJson,
    kind: LockfileKind,
) -> Result<LockfileGraph, Error> {
    let path = project_dir.join(lockfile_name(project_dir, kind));
    let plain = graph.without_registries();
    let graph = plain.as_ref().map_or(graph, |(plain, _)| plain);
    let text = render(&path, graph, manifest, kind)?;
    parse_one(&path, text, kind, manifest, ParseOptions::default())
}

fn write_lockfile_with(
    project_dir: &Path,
    graph: &LockfileGraph,
    manifest: &aube_manifest::PackageJson,
    kind: LockfileKind,
    no_churn: bool,
) -> Result<PathBuf, Error> {
    let _diag = aube_util::diag::Span::new(aube_util::diag::Category::Lockfile, "write")
        .with_meta_fn(|| {
            format!(
                r#"{{"kind":{},"packages":{}}}"#,
                aube_util::diag::jstr(&format!("{:?}", kind)),
                graph.packages.len()
            )
        });
    let path = project_dir.join(lockfile_name(project_dir, kind));
    let plain = match kind {
        // Its writer goes by the pnpm that the project has.
        LockfileKind::Aube | LockfileKind::Pnpm => None,
        _ => graph.without_registries(),
    };

    // Pre-rename LEGACY files for nub's OWN canonical lockfile (a filename
    // transition, e.g. `lock.yaml` → `nub.lock`). Only the canonical (Aube)
    // kind carries them and the list is EMPTY for standalone aube, so every
    // branch below is inert there — fork-discipline: the default path is
    // byte-for-byte unchanged. A present legacy file is nub's not-yet-migrated
    // lockfile; the migration to `path` rides the first REAL write below.
    let legacy_present: Vec<PathBuf> = if kind == LockfileKind::Aube {
        aube_util::embedder()
            .lockfile_legacy_basenames
            .iter()
            .map(|name| project_dir.join(name))
            .filter(|p| *p != path && on_disk(p).is_file())
            .collect()
    } else {
        Vec::new()
    };

    // The file this write replaces: the CURRENT name when present, else nub's
    // pre-rename LEGACY one.
    let replaced = if on_disk(&path).exists() {
        Some(&path)
    } else {
        legacy_present.first()
    };
    let read = |file: &PathBuf| {
        let content = read_lockfile(file)?;
        parse_one(file, content, kind, manifest, ParseOptions::default())
    };
    let existing = match replaced.map(read) {
        Some(Err(error @ Error::OtherProjects(..))) => return Err(error),
        read => read.and_then(Result::ok),
    };
    // Every command that writes a lockfile passes here, and most of them built
    // the graph from a fresh resolve, which knows nothing of what only the file
    // records. Without this a runtime pin that nobody touched looks removed, and
    // any real change drops it.
    let mut graph = match plain {
        Some((plain, _)) => std::borrow::Cow::Owned(plain),
        None => std::borrow::Cow::Borrowed(graph),
    };
    if let Some(existing) = &existing {
        let graph = graph.to_mut();
        graph.overlay_metadata_from(existing);
        if kind == LockfileKind::Bun {
            bun::keep_github_entries(graph, existing);
        }
    }
    if !graph.runtimes.is_empty() {
        settle_runtime_pins(graph.to_mut(), project_dir, manifest);
    }
    if kind == LockfileKind::Bun {
        let trusted = trusted_now(&graph, project_dir, manifest);
        graph.to_mut().trusted_dependencies = trusted;
    }
    if kind.records_peer_contexts() {
        let importers = graph.importers.keys();
        let manifests: Vec<_> = importers
            .filter_map(|importer| {
                let own = manifest_of(importer, project_dir, manifest)?;
                Some((importer.clone(), own.into_owned()))
            })
            .collect();
        graph.to_mut().record_project_fields(&manifests, kind);
    }
    let graph = &*graph;

    // No-churn write guard (embedder opt-in; default upstream = always
    // write). When the embedder enables it, skip the write if the graph
    // we'd serialize is identical (by engine-agnostic graph-identity
    // hash) to the graph the file already on disk parses to. This breaks
    // the rewrite flip-flop where aube and a co-resident package manager
    // (e.g. pnpm) take turns re-serializing a graph-equal lockfile into
    // their own form forever. Upstream aube and pnpm don't compare here
    // — they write unconditionally once the write path is reached — so
    // the comparison runs ONLY behind the embedder toggle, and any
    // failure to read/parse the existing file falls through to a normal
    // write (the feature is additive, never load-bearing).
    //
    // The comparison targets the CURRENT-name file when present, else nub's
    // pre-rename LEGACY file. That legacy fallback is what keeps a no-op op on
    // a not-yet-migrated project from writing anything: a graph-equal install /
    // `--force` re-resolve leaves the old lockfile exactly as-is (no rename, no
    // new file). The rename rides ONLY a real change (the write below).
    let text = match existing.as_ref().filter(|_| no_churn) {
        Some(existing) => changed_text(&path, existing, graph, manifest, kind)?,
        None => Some(render(&path, graph, manifest, kind)?),
    };
    let Some(text) = text else {
        tracing::debug!("no-churn: resolved graph matches the existing lockfile; skipping rewrite");
        // Never leave two canonical lockfiles: when the CURRENT-name file is
        // the one we matched (it exists), a pre-rename dup beside it is
        // redundant cruft (reads resolve to the current name) — prune it.
        // When only the legacy exists, it stays untouched (the no-op
        // contract: a no-op op on a not-yet-migrated project changes
        // nothing).
        if replaced == Some(&path) {
            for lp in &legacy_present {
                let _ = std::fs::remove_file(on_disk(lp));
            }
        }
        return Ok(path);
    };
    if cfg!(debug_assertions) {
        assert_links_kept(project_dir, &path, graph, manifest, kind, &text, None);
    }
    atomic_write_lockfile(&path, text.as_bytes(), kind)?;

    // A real canonical write just landed under the CURRENT name; complete the
    // one-time rename by removing any pre-rename LEGACY file so the project ends
    // on exactly ONE lockfile. Reached only on a genuine change (the no-churn
    // guard returned above otherwise), so this never fires on a no-op op.
    for lp in &legacy_present {
        let _ = std::fs::remove_file(on_disk(lp));
    }
    crate::place::keep_only(&path);
    Ok(path)
}

/// Stop a debug build before it writes a lockfile that loses a link of `graph` to a project.
fn assert_links_kept(
    project_dir: &Path,
    path: &Path,
    graph: &LockfileGraph,
    manifest: &aube_manifest::PackageJson,
    kind: LockfileKind,
    text: &str,
    read_back: Option<&LockfileGraph>,
) {
    let parsed = match read_back {
        Some(_) => None,
        None => parse_one(
            path,
            text.to_string(),
            kind,
            manifest,
            ParseOptions::default(),
        )
        .ok(),
    };
    if let Some(locked) = read_back.or(parsed.as_ref()) {
        let manifest_of =
            |importer: &str| Some(manifest_of(importer, project_dir, manifest)?.into_owned());
        let lost = crate::kept_links::lost_link(graph, locked, manifest_of);
        assert!(
            lost.is_none(),
            "{}: {}",
            path.display(),
            lost.unwrap_or_default()
        );
    }
}

/// What a `kind` lockfile at `path` gets for `graph`, or `None` when `existing`, read
/// from the file it would replace, says the same.
///
/// A resolve and a reader spell parts of one graph differently: npm's and Bun's readers
/// add a package for each project of a workspace, and a resolve records the version an
/// override put in place of a declared range. So a graph that differs from the file's is
/// written out and read back before the two are compared again. For `bun.lock` nothing less
/// will do, as it records more of a project than a graph holds, such as all of its peers.
fn changed_text(
    path: &Path,
    existing: &LockfileGraph,
    graph: &LockfileGraph,
    manifest: &aube_manifest::PackageJson,
    kind: LockfileKind,
) -> Result<Option<String>, Error> {
    let project_dir = path.parent().unwrap_or(Path::new(""));
    if kind != LockfileKind::Bun
        && lockfile_write_is_noop(existing, kind, graph)
        && (!kind.is_npm() || records_projects(existing, kind, project_dir, manifest))
    {
        return Ok(None);
    }
    let text = render(path, graph, manifest, kind)?;
    let read_back = parse_one(path, text.clone(), kind, manifest, ParseOptions::default());
    let same = read_back.is_ok_and(|graph| records_the_same(existing, kind, &graph));
    Ok((!same).then_some(text))
}

/// The text of a `kind` lockfile at `path` that holds `graph`.
fn render(
    path: &Path,
    graph: &LockfileGraph,
    manifest: &aube_manifest::PackageJson,
    kind: LockfileKind,
) -> Result<String, Error> {
    match kind {
        LockfileKind::Aube | LockfileKind::Pnpm => pnpm::render(path, graph, manifest),
        LockfileKind::Npm | LockfileKind::NpmShrinkwrap => npm::render(path, graph, manifest),
        LockfileKind::Yarn => yarn::render_classic(path, graph, manifest),
        LockfileKind::YarnBerry => yarn::render_berry(path, graph, manifest),
        LockfileKind::Bun => bun::render(path, graph, manifest),
    }
}

/// The `package.json` of `importer`, read from disk: a lockfile records what
/// projects say that the command never looked at. `root` stands in for the
/// root's. `None` where a project's can't be read.
fn manifest_of<'a>(
    importer: &str,
    project_dir: &Path,
    root: &'a aube_manifest::PackageJson,
) -> Option<std::borrow::Cow<'a, aube_manifest::PackageJson>> {
    use std::borrow::Cow;
    let path = project_dir.join(importer).join("package.json");
    match aube_manifest::PackageJson::from_path(&path) {
        Ok(own) => Some(Cow::Owned(own)),
        Err(_) => (importer == ".").then_some(Cow::Borrowed(root)),
    }
}

/// The `trustedDependencies` Bun records: the installed packages that some
/// project's `package.json` trusts. Kept from the file it replaces, a name the
/// project took back would stay for good.
fn trusted_now(
    graph: &LockfileGraph,
    project_dir: &Path,
    manifest: &aube_manifest::PackageJson,
) -> Option<Vec<String>> {
    // Bun goes by a registry package's own name, and by the alias of any other.
    let packages = graph.packages.values();
    let mut installed: BTreeSet<String> = packages
        .map(|pkg| match pkg.local_source {
            None => pkg.registry_name().to_string(),
            Some(_) => pkg.name.clone(),
        })
        .collect();
    let mut declared: Option<BTreeSet<String>> = None;
    for importer in graph.importers.keys() {
        // What a project missing here trusts is known from the file alone.
        let Some(own) = manifest_of(importer, project_dir, manifest) else {
            return graph.trusted_dependencies.clone();
        };
        if let Some(names) = own.declared_trust() {
            declared.get_or_insert_default().extend(names);
        }
        installed.extend(own.name.clone().filter(|_| importer != "."));
    }
    let mut names = declared?;
    let trusts_nothing = names.is_empty();
    names.retain(|name| installed.contains(name));
    // Bun's order is its hash table's, so the file's is kept.
    let recorded = graph.trusted_dependencies.iter().flatten();
    let mut list: Vec<String> = recorded.filter(|it| names.remove(*it)).cloned().collect();
    list.extend(names);
    (trusts_nothing || !list.is_empty()).then_some(list)
}

/// Whether the `bun.lock` that `graph` was read from lists what its projects trust
/// now. No frozen install compares the two.
pub fn records_trusted_dependencies(
    graph: &LockfileGraph,
    project_dir: &Path,
    manifest: &aube_manifest::PackageJson,
) -> bool {
    graph.trusted_dependencies == trusted_now(graph, project_dir, manifest)
}

/// Record the projects' `trustedDependencies` in a `bun.lock` that is up to date
/// otherwise, as `bun install` does. Bun goes by it where the project that trusts
/// something is missing from disk.
pub fn sync_trusted_dependencies(
    project_dir: &Path,
    manifest: &aube_manifest::PackageJson,
) -> Result<(), Error> {
    let kind = LockfileKind::Bun;
    let path = project_dir.join(kind.filename());
    let content = read_lockfile(&path)?;
    let graph = parse_one(&path, content, kind, manifest, ParseOptions::default())?;
    if !records_trusted_dependencies(&graph, project_dir, manifest) {
        write_lockfile_as(project_dir, &graph, manifest, kind)?;
    }
    Ok(())
}

/// Leave of the runtime pins `graph` carries the ones their project still asks
/// for, each under the range `package.json` names now. A pin whose version that
/// range excludes goes, as every frozen install would refuse it.
fn settle_runtime_pins(
    graph: &mut LockfileGraph,
    project_dir: &Path,
    manifest: &aube_manifest::PackageJson,
) {
    let LockfileGraph {
        importers,
        runtimes,
        ..
    } = graph;
    runtimes.retain(|importer, pins| {
        if !importers.contains_key(importer) {
            return false;
        }
        let Some(own) = manifest_of(importer, project_dir, manifest) else {
            return true;
        };
        pins.retain(|name, pin| {
            let Some(range) = own.recorded_runtime(name, pin.dev) else {
                return false;
            };
            if range == pin.specifier {
                return true;
            }
            let keeps =
                aube_semver::Range::parse(&range).is_some_and(|r| r.satisfies_str(&pin.version));
            if !keeps {
                tracing::warn!(
                    code = aube_codes::warnings::WARN_AUBE_RUNTIME_PIN_NOT_RECORDED,
                    "the lockfile no longer pins {name} {}: {} asks for {range}. `pnpm install` records the new version",
                    pin.version,
                    project_dir.join(importer).join("package.json").display(),
                );
            }
            pin.specifier = range;
            keeps
        });
        !pins.is_empty()
    });
}

/// True when `existing`, the lockfile already on disk, holds a resolved graph
/// identical to `graph` — i.e. rewriting it would be a no-op at the graph
/// level. Used by the embedder no-churn guard above.
///
/// The guard must never suppress a write it isn't certain is redundant: a
/// missing file, or one we cannot strictly parse, never gets here, and a
/// comparison that fails returns `false`. The identity hash is
/// engine-agnostic (see [`graph_hash::graph_identity_hash`]) so a host
/// on a different Node major still recognizes an unchanged lockfile.
fn lockfile_write_is_noop(
    existing: &LockfileGraph,
    kind: LockfileKind,
    graph: &LockfileGraph,
) -> bool {
    if !records_same_config(kind, graph, existing) {
        return false;
    }
    // `allow_build` doesn't affect the engine-agnostic identity hash
    // (the engine taint it would gate is computed with `engine: None`),
    // so a trivial policy is correct here.
    let no_build = |_: &LockedPackage| false;
    crate::graph_hash::graph_identity_hash(graph, &no_build)
        == crate::graph_hash::graph_identity_hash(existing, &no_build)
}

/// Whether two graphs read from `kind` lockfiles, the one on disk and the one that
/// would replace it, say the same. Both hold what a resolved graph leaves out: what
/// the `package.json` files of a workspace's own projects and of `file:` folders say of
/// them. The root's name alone is no reason to write: Bun leaves the old one in `bun.lock`
/// as well. Another `lockfileVersion` is one: the flat rows Nub used to write for overrides
/// with a parent or a range read as the same rules here, and Bun refuses them.
fn records_the_same(existing: &LockfileGraph, kind: LockfileKind, new: &LockfileGraph) -> bool {
    fn project_fields(graph: &LockfileGraph) -> impl Iterator<Item = impl PartialEq> {
        let projects = graph.workspace_extra_fields.iter();
        projects
            .flat_map(|(path, fields)| fields.iter().map(move |field| (path.as_str(), field)))
            .filter(|(path, (field, _))| (*path, field.as_str()) != (".", "name"))
    }
    fn project_peers(graph: &LockfileGraph) -> impl Iterator<Item = impl PartialEq> {
        let packages = graph.packages.values();
        packages
            .filter(|pkg| matches!(pkg.local_source, Some(LocalSource::Link(_))))
            .map(|pkg| &pkg.peer_dependencies)
    }
    fn folders(graph: &LockfileGraph) -> impl Iterator<Item = impl PartialEq> {
        let packages = graph.packages.iter();
        packages
            .filter(|(_, pkg)| matches!(pkg.local_source, Some(LocalSource::Directory(_))))
            .map(|(key, pkg)| {
                let declared = (&pkg.declared_dependencies, &pkg.declared_optional);
                let peers = (&pkg.peer_dependencies, &pkg.peer_dependencies_meta);
                (key, declared, peers)
            })
    }
    lockfile_write_is_noop(existing, kind, new)
        && existing.bun_lockfile_version == new.bun_lockfile_version
        && existing.recorded_projects == new.recorded_projects
        && project_fields(existing).eq(project_fields(new))
        && project_peers(existing).eq(project_peers(new))
        && folders(existing).eq(folders(new))
}

/// Whether `existing`, as read from the lockfile a write replaces, records of every
/// project what its `package.json` says now. The graphs of the two are the same where
/// only a license has changed, or a declaration that another section replaces.
fn records_projects(
    existing: &LockfileGraph,
    kind: LockfileKind,
    project_dir: &Path,
    manifest: &aube_manifest::PackageJson,
) -> bool {
    let projects = crate::Projects {
        root: project_dir,
        manifests: &[(".".to_string(), manifest.clone())],
        read: &|path| aube_manifest::PackageJson::from_path(path).ok(),
    };
    existing.check_projects_drift(kind, projects, false) == crate::DriftStatus::Fresh
}

/// Whether `a` and `b` record the same config in a `kind` lockfile.
///
/// An override that changes no version, a catalog range that keeps its pick or
/// an edited hook leaves the graph as it was. It still has to be written: the
/// lockfile would otherwise fail every frozen install, pnpm's
/// (`ERR_PNPM_LOCKFILE_CONFIG_MISMATCH`) and our own, and no plain install would
/// put it right. The patterns are exhaustive so that a field added to the graph
/// is sorted here as well.
fn records_same_config(kind: LockfileKind, a: &LockfileGraph, b: &LockfileGraph) -> bool {
    let LockfileGraph {
        settings,
        overrides,
        package_extensions_checksum,
        pnpmfile_checksum,
        ignored_optional_dependencies,
        catalogs,
        runtimes,
        trusted_dependencies,
        patched_dependencies,
        patched_dependency_hashes,
        workspace_extra_fields,
        npm_header,
        packages,
        // Read as if it had been right, `b` has to be written.
        unlinked_members: _,
        // A resolve has none, so `b` is written if it has some that need not stay.
        nested_peers,
        // The file keeps its form until something else changes in it.
        registries_in_keys: _,
        // Only the file has it: `changed_text` compares it.
        recorded_projects: _,
        // Only a `yarn.lock` has some, and none is written from a graph.
        stacked_patches: _,
        unlocked_resolutions: _,
        // The identity hash covers these, but for what `packageExtensions` added.
        importers: _,
        // What a resolve finds out, or carries over from the file.
        npm_tree: _,
        kept_npm_copies: _,
        bun_file: _,
        times: _,
        skipped_optional_dependencies: _,
        is_unfinished: _,
        bun_config_version: _,
        bun_lockfile_version: _,
        extra_fields: _,
        required_peers: _,
    } = a;
    match kind {
        LockfileKind::Aube | LockfileKind::Pnpm => {
            let crate::LockfileSettings {
                auto_install_peers,
                exclude_links_from_lockfile,
                dedupe_peers,
                add_missing_peer_types,
                peers_suffix_max_length,
                inject_workspace_packages,
                resolution,
                lockfile_include_tarball_url,
            } = settings;
            // pnpm records the URLs without the setting, so they are what counts.
            let lacks_url =
                |pkg: &LockedPackage| pkg.local_source.is_none() && pkg.tarball_url.is_none();
            *auto_install_peers == b.settings.auto_install_peers
                && *exclude_links_from_lockfile == b.settings.exclude_links_from_lockfile
                && *dedupe_peers == b.settings.dedupe_peers
                && *add_missing_peer_types == b.settings.add_missing_peer_types
                && *peers_suffix_max_length == b.settings.peers_suffix_max_length
                && *inject_workspace_packages == b.settings.inject_workspace_packages
                && *resolution == b.settings.resolution
                && !(*lockfile_include_tarball_url && b.packages.values().any(lacks_url))
                && *overrides == b.overrides
                // Standalone aube never stamps this one.
                && (!aube_util::engine_context().enforce_package_extensions_checksum
                    || *package_extensions_checksum == b.package_extensions_checksum)
                && *pnpmfile_checksum == b.pnpmfile_checksum
                && *ignored_optional_dependencies == b.ignored_optional_dependencies
                && *catalogs == b.catalogs
                && *runtimes == b.runtimes
                && *workspace_extra_fields == b.workspace_extra_fields
                // A patch is recorded by selector and hash. Its path is not read back.
                && *patched_dependency_hashes == b.patched_dependency_hashes
        }
        LockfileKind::Bun => {
            // `bun.lock` keeps a catalog's ranges, not the versions picked.
            let ranges = |graph: &LockfileGraph| -> Vec<(String, String, String)> {
                let entries = graph.catalogs.iter().flat_map(|(catalog, entries)| {
                    entries
                        .iter()
                        .map(move |(name, entry)| (catalog, name, &entry.specifier))
                });
                let owned = entries.map(|(c, n, s)| (c.clone(), n.clone(), s.clone()));
                owned.collect()
            };
            fn extended(
                packages: &BTreeMap<String, LockedPackage>,
            ) -> BTreeMap<String, &crate::AppliedExtension> {
                let packages = packages.values();
                packages
                    .filter_map(|pkg| Some((pkg.source_key(), pkg.applied_extension.as_deref()?)))
                    .collect()
            }
            *overrides == b.overrides
                && *trusted_dependencies == b.trusted_dependencies
                && *patched_dependencies == b.patched_dependencies
                && ranges(a) == ranges(b)
                && extended(packages) == extended(&b.packages)
        }
        LockfileKind::Npm | LockfileKind::NpmShrinkwrap => {
            fn patched(
                packages: &BTreeMap<String, LockedPackage>,
            ) -> BTreeMap<String, &crate::NpmPatch> {
                let packages = packages.values();
                packages
                    .filter_map(|pkg| Some((pkg.source_key(), pkg.npm_patch.as_deref()?)))
                    .collect()
            }
            let hash = &b.npm_header.package_extensions_hash;
            npm_header.package_extensions_hash == *hash
                && patched(packages) == patched(&b.packages)
                && b.unlinked_members.is_empty()
                && *nested_peers == b.nested_peers
                && a.npm_copies() == b.npm_copies()
        }
        LockfileKind::Yarn | LockfileKind::YarnBerry => true,
    }
}

/// Return the [`LockfileKind`] of the lockfile already on disk in
/// `project_dir`, if any. Follows the same precedence as
/// [`parse_lockfile_with_kind`] (aube > pnpm > bun > yarn >
/// npm-shrinkwrap > npm). Used by install to preserve a project's
/// existing lockfile format when rewriting after a re-resolve — a
/// user with only `pnpm-lock.yaml`, `package-lock.json`, or another
/// supported lockfile gets that file written back, not a surprise
/// `aube-lock.yaml` alongside it.
pub fn detect_existing_lockfile_kind(project_dir: &Path) -> Option<LockfileKind> {
    for (path, kind) in lockfile_candidates(project_dir, /*include_aube=*/ true) {
        let file = on_disk(&path);
        if file.exists() {
            return Some(refine_yarn_kind(&file, kind));
        }
    }
    None
}

/// Resolve the canonical lockfile filename for `project_dir` (aube's own).
///
/// Returns `aube-lock.<branch>.yaml` when `gitBranchLockfile: true` is
/// set in `pnpm-workspace.yaml` (or `aube-workspace.yaml`) and the
/// project is inside a git checkout with a current branch. Forward
/// slashes in the branch name are encoded as `!`, matching pnpm. Falls
/// back to plain `aube-lock.yaml` in every other case.
///
/// Memoized per `project_dir` for the lifetime of the process: a
/// single install resolves this 3–5 times (lockfile_candidates,
/// write_lockfile, debug log, state read/write), and
/// `check_needs_install` runs on every `aube run`/`aube exec` via
/// `ensure_installed`. Without caching, every command would pay for a
/// YAML parse + a `git branch --show-current` subprocess just to
/// recompute a value that can't change mid-process.
pub fn aube_lock_filename(project_dir: &Path) -> String {
    let basename = aube_util::embedder().lockfile_basename;
    match resolved_branch(project_dir) {
        // basename is "<stem>.<ext>" (e.g. "aube-lock.yaml"); branch lockfiles
        // splice the branch in as "<stem>.<branch>.<ext>".
        Some(branch) => {
            let (stem, ext) = basename.rsplit_once('.').unwrap_or((basename, "yaml"));
            format!("{stem}.{branch}.{ext}")
        }
        None => basename.to_string(),
    }
}

/// The slash-encoded current branch when `gitBranchLockfile` is on and the
/// project is on a branch; `None` otherwise. Memoized per `project_dir` for
/// the process (an install resolves a lockfile name 3–5 times, and each
/// resolution would otherwise pay a YAML parse + a `git branch --show-current`
/// subprocess to recompute a value that can't change mid-process).
///
/// This is the single source of the branch suffix shared by
/// [`aube_lock_filename`] and [`pnpm_lock_filename`] so the two filenames stay
/// in lockstep WITHOUT one being string-derived from the other — the derivation
/// must not assume the canonical and pnpm names share an extension (they don't
/// once an embedder picks a basename like `package.lock`).
fn resolved_branch(project_dir: &Path) -> Option<String> {
    use std::sync::{Mutex, OnceLock};
    static CACHE: OnceLock<Mutex<std::collections::HashMap<PathBuf, Option<String>>>> =
        OnceLock::new();
    let cache = CACHE.get_or_init(|| Mutex::new(std::collections::HashMap::new()));
    if let Ok(map) = cache.lock()
        && let Some(hit) = map.get(project_dir)
    {
        return hit.clone();
    }
    let resolved = if git_branch_lockfile_enabled(project_dir) {
        current_git_branch(project_dir).map(|branch| branch.replace('/', "!"))
    } else {
        None
    };
    if let Ok(mut map) = cache.lock() {
        map.insert(project_dir.to_path_buf(), resolved.clone());
    }
    resolved
}

/// Resolve the pnpm lockfile filename for `project_dir`.
///
/// Mirrors [`aube_lock_filename`] for branch lockfiles, but keeps pnpm's own
/// `pnpm-lock` stem and `.yaml` extension so a project with an existing
/// `pnpm-lock.yaml` keeps writing pnpm's file. Computed from the shared
/// [`resolved_branch`] rather than string-rewriting the canonical name — the
/// canonical basename's extension may not be `.yaml` (e.g. `package.lock`).
pub fn pnpm_lock_filename(project_dir: &Path) -> String {
    match resolved_branch(project_dir) {
        Some(branch) => format!("pnpm-lock.{branch}.yaml"),
        None => "pnpm-lock.yaml".to_string(),
    }
}

/// The name a `kind` lockfile of the project at `project_dir` is written under.
pub fn lockfile_name(project_dir: &Path, kind: LockfileKind) -> String {
    match kind {
        LockfileKind::Aube => aube_lock_filename(project_dir),
        LockfileKind::Pnpm => pnpm_lock_filename(project_dir),
        other => other.filename().to_string(),
    }
}

fn git_branch_lockfile_enabled(project_dir: &Path) -> bool {
    // Goes through the build-time-generated typed accessor in
    // `aube_settings::resolved` so the alias list is driven off
    // `settings.toml` — no hand-maintained typed field. This path
    // reads only `pnpm-workspace.yaml`; `.npmrc` values are out of
    // scope here because aube-lockfile doesn't want a dependency on
    // aube-registry just to load npmrc (and the historical behavior
    // never read `.npmrc` either).
    let Ok(raw) = aube_manifest::workspace::load_raw(project_dir) else {
        return false;
    };
    let npmrc: Vec<(String, String)> = Vec::new();
    let ctx = aube_settings::ResolveCtx::files_only(&npmrc, &raw);
    aube_settings::resolved::git_branch_lockfile(&ctx)
}

pub(crate) fn current_git_branch(project_dir: &Path) -> Option<String> {
    let out = std::process::Command::new("git")
        .args(["-C"])
        .arg(project_dir)
        .args(["branch", "--show-current"])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let branch = String::from_utf8(out.stdout).ok()?.trim().to_string();
    if branch.is_empty() {
        None
    } else {
        Some(branch)
    }
}

/// Detect and parse the lockfile in the given project directory.
///
/// Priority: `aube-lock.yaml` → `pnpm-lock.yaml` → `bun.lock` →
/// `yarn.lock` → `npm-shrinkwrap.json` → `package-lock.json`.
/// (Shrinkwrap takes priority over package-lock.json when both exist, matching npm's behavior.)
///
/// `manifest` is needed to classify direct vs transitive deps when
/// reading yarn.lock (which has no notion of that distinction).
pub fn parse_lockfile(
    project_dir: &Path,
    manifest: &aube_manifest::PackageJson,
) -> Result<LockfileGraph, Error> {
    let (graph, _kind) = parse_lockfile_with_kind(project_dir, manifest)?;
    Ok(graph)
}

/// Like [`parse_lockfile`] but also returns which format was read.
pub fn parse_lockfile_with_kind(
    project_dir: &Path,
    manifest: &aube_manifest::PackageJson,
) -> Result<(LockfileGraph, LockfileKind), Error> {
    parse_lockfile_with_kind_and_options(project_dir, manifest, ParseOptions::default())
}

/// Like [`parse_lockfile_with_kind`] but lets callers opt into parser
/// behavior driven by resolved install settings.
pub fn parse_lockfile_with_kind_and_options(
    project_dir: &Path,
    manifest: &aube_manifest::PackageJson,
    options: ParseOptions,
) -> Result<(LockfileGraph, LockfileKind), Error> {
    reject_bun_binary(project_dir)?;
    let (path, kind) =
        lockfile_to_read(project_dir).ok_or_else(|| Error::NotFound(project_dir.to_path_buf()))?;
    let parsed =
        read_lockfile(&path).and_then(|content| parse_one(&path, content, kind, manifest, options));
    let mut graph = match parsed {
        // An install's own record, which nobody edits: one that can't be read is no record.
        Err(_) if kept_lockfile_dir(project_dir).is_some() => {
            return Err(Error::NotFound(project_dir.to_path_buf()));
        }
        parsed => parsed?,
    };
    // Not from the lockfile: bun's frozen install accepts one with other peers than
    // the projects have now, and goes by theirs.
    if kind == LockfileKind::Bun {
        let projects = graph.importers.keys().filter_map(|importer| {
            let own = manifest_of(importer, project_dir, manifest)?;
            Some((importer.clone(), own.into_owned()))
        });
        graph.required_peers = crate::required_peers(&projects.collect::<Vec<_>>());
    }
    Ok((graph, kind))
}

/// [`parse_lockfile`] with `content` in place of what the file has by now.
pub fn parse_earlier_lockfile(
    project_dir: &Path,
    manifest: &aube_manifest::PackageJson,
    content: String,
) -> Result<LockfileGraph, Error> {
    let (path, kind) =
        lockfile_to_read(project_dir).ok_or_else(|| Error::NotFound(project_dir.to_path_buf()))?;
    parse_one(&path, content, kind, manifest, ParseOptions::default())
}

/// Read the lockfile of an npm or Bun project with what `projects` and the
/// `linked` directories of their `file:` dependencies declare now, bound to the
/// packages it places. [`LockfileGraph::check_declared`] then tells whether that
/// is an install the package manager would make from it. `recorded` is the same
/// lockfile as it was written. `None` for the formats whose package manager
/// compares each recorded range's text instead.
pub fn parse_lockfile_for_projects(
    project_dir: &Path,
    manifest: &aube_manifest::PackageJson,
    projects: &[(String, aube_manifest::PackageJson)],
    linked: &[(String, aube_manifest::PackageJson)],
    recorded: &LockfileGraph,
) -> Result<Option<LockfileGraph>, Error> {
    let Some((path, kind)) = lockfile_to_read(project_dir) else {
        return Ok(None);
    };
    let mut graph = match kind {
        LockfileKind::Npm | LockfileKind::NpmShrinkwrap => {
            npm::parse_for_projects(&path, manifest, projects, linked)?
        }
        LockfileKind::Bun => LockfileGraph {
            required_peers: crate::required_peers(projects),
            ..bun::parse_for_projects(&path, projects)?
        },
        LockfileKind::Aube | LockfileKind::Pnpm | LockfileKind::Yarn | LockfileKind::YarnBerry => {
            return Ok(None);
        }
    };
    graph.unlink_abandoned_peers(recorded);
    validate_resolution_shapes(&path, &graph)?;
    Ok(Some(graph))
}

/// The lockfile [`parse_lockfile_with_kind`] reads, and its format.
pub fn lockfile_to_read(project_dir: &Path) -> Option<(PathBuf, LockfileKind)> {
    read_candidates(project_dir, /*include_aube=*/ true)
        .into_iter()
        .find(|(path, _)| on_disk(path).exists())
        .map(|(path, kind)| {
            let kind = refine_yarn_kind(&on_disk(&path), kind);
            (path, kind)
        })
}

/// Variant of [`parse_lockfile_with_kind`] used by `aube import`.
///
/// Skips `aube-lock.yaml` — if the project already has one, there's
/// nothing to import. `pnpm-lock.yaml` *is* included because the whole
/// point of `aube import` is to convert a foreign lockfile (including
/// pnpm's) into `aube-lock.yaml`.
pub fn parse_for_import(
    project_dir: &Path,
    manifest: &aube_manifest::PackageJson,
) -> Result<(LockfileGraph, LockfileKind), Error> {
    reject_bun_binary(project_dir)?;
    for (path, kind) in read_candidates(project_dir, /*include_aube=*/ false) {
        if !on_disk(&path).exists() {
            continue;
        }
        let kind = refine_yarn_kind(&on_disk(&path), kind);
        let content = read_lockfile(&path)?;
        match parse_one(&path, content, kind, manifest, ParseOptions::default()) {
            Err(Error::NotFound(_)) => {}
            graph => return Ok((graph?, kind)),
        }
    }
    Err(Error::NotFound(project_dir.to_path_buf()))
}

/// [`lockfile_candidates`] reordered so the lockfile the project's declaration
/// resolves to leads, with raw filename precedence breaking every remaining tie.
///
/// A read and a write must land on the SAME file. The write path asks
/// [`crate::resolve_project_lockfile_kind`], which honors
/// `packageManager`/`devEngines`; filename precedence cannot see either. So a
/// declared-npm project carrying a stray `bun.lock` resolved against bun's
/// graph and wrote it back out as `package-lock.json`, dropping the `resolved`,
/// `license` and `engines` that bun's format cannot carry.
///
/// Reorder rather than filter: when the declaration contradicts the disk, or
/// several tools' lockfiles coexist undeclared, detection errors and the read
/// falls back to today's precedence, leaving the write path to raise that error
/// as it already does.
///
/// Order by FAMILY, not exact kind — [`crate::resolve_project_lockfile_kind`]
/// applies [`refine_yarn_kind`], so it answers `YarnBerry` where this list says
/// `Yarn`. The sort is stable, so npm's shrinkwrap-first precedence survives.
fn read_candidates(project_dir: &Path, include_aube: bool) -> Vec<(PathBuf, LockfileKind)> {
    let mut candidates = lockfile_candidates(project_dir, include_aube);
    if let Some(resolved) = crate::detect::resolve_project_lockfile_kind(project_dir)
        .ok()
        .and_then(|r| r.kind())
    {
        let want = crate::detect::family(resolved);
        candidates.sort_by_key(|(_, kind)| crate::detect::family(*kind) != want);
    }
    candidates
}

/// If only `bun.lockb` is present (without a text `bun.lock`), surface an
/// actionable error instead of silently falling through to another format.
fn reject_bun_binary(project_dir: &Path) -> Result<(), Error> {
    let lockb = project_dir.join("bun.lockb");
    let text = project_dir.join("bun.lock");
    if on_disk(&lockb).exists() && !on_disk(&text).exists() {
        return Err(Error::parse(
            &lockb,
            "bun.lockb (binary format) is not supported — run `bun install --save-text-lockfile` to generate a bun.lock text file first, or upgrade to bun 1.2+ where text is the default",
        ));
    }
    Ok(())
}

pub(crate) fn lockfile_candidates(
    project_dir: &Path,
    include_aube: bool,
) -> Vec<(PathBuf, LockfileKind)> {
    let basename = aube_util::embedder().lockfile_basename;

    // The canonical (Aube) candidates: the branch-specific lockfile (if
    // `gitBranchLockfile` is on and we resolve a branch) then the plain
    // canonical lockfile, so a freshly-enabled branch still picks up the base.
    // Then any LEGACY basenames the embedder still honors on read (a rename
    // transition) — appended after the primary so the current name always wins
    // when both are present.
    let mut aube_entries: Vec<(PathBuf, LockfileKind)> = Vec::new();
    if include_aube {
        let branch_name = aube_lock_filename(project_dir);
        if branch_name != basename {
            aube_entries.push((project_dir.join(&branch_name), LockfileKind::Aube));
        }
        aube_entries.push((project_dir.join(basename), LockfileKind::Aube));
        for legacy in aube_util::embedder().lockfile_legacy_basenames {
            aube_entries.push((project_dir.join(legacy), LockfileKind::Aube));
        }
    }

    // The foreign candidates, in their fixed precedence order. Preserve pnpm
    // lockfiles in place; the branch-specific `pnpm-lock.<branch>.yaml`
    // mirrors the aube branch naming so a project already on pnpm branch
    // lockfiles keeps writing through that file.
    let mut foreign: Vec<(PathBuf, LockfileKind)> = Vec::new();
    let pnpm_branch = pnpm_lock_filename(project_dir);
    if pnpm_branch != "pnpm-lock.yaml" {
        foreign.push((project_dir.join(&pnpm_branch), LockfileKind::Pnpm));
    }
    foreign.push((project_dir.join("pnpm-lock.yaml"), LockfileKind::Pnpm));
    foreign.push((project_dir.join("bun.lock"), LockfileKind::Bun));
    foreign.push((project_dir.join("yarn.lock"), LockfileKind::Yarn));
    foreign.push((
        project_dir.join("npm-shrinkwrap.json"),
        LockfileKind::NpmShrinkwrap,
    ));
    foreign.push((project_dir.join("package-lock.json"), LockfileKind::Npm));

    // `Embedder::canonical_lockfile_always_wins` (aube default true) controls
    // whether the canonical lockfile outranks any foreign one present: when
    // true the Aube candidates lead, when false a foreign lockfile that also
    // exists wins instead (the Aube candidates still trail so a lone canonical
    // lockfile remains usable). Embedder-fixed, not a per-project setting.
    let mut out = Vec::with_capacity(aube_entries.len() + foreign.len());
    if aube_util::embedder().canonical_lockfile_always_wins {
        out.append(&mut aube_entries);
        out.append(&mut foreign);
    } else {
        out.append(&mut foreign);
        out.append(&mut aube_entries);
    }
    out
}

/// Parse `content` as a lockfile of `kind`; `path` names it in errors.
pub(crate) fn parse_one(
    path: &Path,
    content: String,
    kind: LockfileKind,
    manifest: &aube_manifest::PackageJson,
    options: ParseOptions,
) -> Result<LockfileGraph, Error> {
    let _diag = aube_util::diag::Span::new(aube_util::diag::Category::Lockfile, "parse_one")
        .with_meta_fn(|| {
            // Emit only the file name (e.g. `aube-lock.yaml`) so traces
            // do not leak absolute project paths.
            let display = path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            format!(
                r#"{{"kind":{},"path":{}}}"#,
                aube_util::diag::jstr(&format!("{:?}", kind)),
                aube_util::diag::jstr(&display)
            )
        });
    let graph = match kind {
        // `aube-lock.yaml` uses the same on-disk format as pnpm v9 for
        // now — same parser, same writer — so we piggyback on the pnpm
        // module. Keeping the variant distinct lets detection/import
        // treat the two differently even though the bytes are the same.
        LockfileKind::Aube | LockfileKind::Pnpm => pnpm::parse_str(path, content, options),
        // `yarn::parse_str` peeks the text for `__metadata:` and
        // dispatches between classic (v1) and berry (v2+) internally,
        // so we can hand both kinds to the same entry point. The
        // caller keeps the kind label it resolved from
        // `refine_yarn_kind` for downstream write-back.
        LockfileKind::Yarn | LockfileKind::YarnBerry => yarn::parse_str(path, &content, manifest),
        LockfileKind::Npm | LockfileKind::NpmShrinkwrap => npm::parse_str(path, &content, manifest),
        LockfileKind::Bun => bun::parse_str(path, content),
    }?;
    validate_resolution_shapes(&on_disk(path), &graph)?;
    Ok(graph)
}

fn validate_resolution_shapes(path: &Path, graph: &LockfileGraph) -> Result<(), Error> {
    validate_dependency_aliases(path, graph)?;
    for (dep_path, pkg) in &graph.packages {
        if pkg.local_source.is_some() && dep_path_has_registry_version(dep_path, &pkg.name) {
            return Err(Error::ResolutionShapeMismatch(
                path.to_path_buf(),
                dep_path.clone(),
                pkg.local_source
                    .as_ref()
                    .map(|source| source.kind_str())
                    .unwrap_or("unknown"),
            ));
        }
        // The other way round: an address that a reader took for a version. A
        // registry would be asked for a version of that name.
        if pkg.local_source.is_none()
            && pkg.tarball_url.is_none()
            && !pkg.in_bundle
            && let Some(protocol) = crate::version_protocol(&pkg.version)
        {
            let address = aube_util::url::without_credentials(&pkg.version);
            let key = format!("{}@{address}", pkg.name);
            return Err(Error::unsupported_source(path, key, protocol));
        }
    }
    Ok(())
}

fn validate_dependency_aliases(path: &Path, graph: &LockfileGraph) -> Result<(), Error> {
    for (importer_path, deps) in &graph.importers {
        for dep in deps {
            if !is_safe_package_alias(&dep.name) {
                return Err(Error::parse(
                    path,
                    format!(
                        "importer {importer_path} has unsafe dependency alias `{}`",
                        dep.name
                    ),
                ));
            }
        }
    }
    for (dep_path, pkg) in &graph.packages {
        if !is_safe_package_alias(&pkg.name) {
            return Err(Error::parse(
                path,
                format!("package {dep_path} has unsafe package name `{}`", pkg.name),
            ));
        }
        for alias in pkg
            .dependencies
            .keys()
            .chain(pkg.optional_dependencies.keys())
            .chain(pkg.peer_dependencies.keys())
            .chain(pkg.peer_dependencies_meta.keys())
            .chain(pkg.declared_dependencies.keys())
        {
            if !is_safe_package_alias(alias) {
                return Err(Error::parse(
                    path,
                    format!("package {dep_path} has unsafe dependency alias `{alias}`"),
                ));
            }
        }
    }
    Ok(())
}

fn is_safe_package_alias(name: &str) -> bool {
    if name.is_empty()
        || name.contains('\0')
        || name.contains('\\')
        || name.starts_with('/')
        || matches!(name, ".bin" | ".pnpm" | "node_modules")
    {
        return false;
    }
    let parts: Vec<&str> = name.split('/').collect();
    match parts.as_slice() {
        [bare] => is_safe_package_alias_component(bare),
        [scope, bare] => {
            scope.starts_with('@')
                && scope.len() > 1
                && is_safe_package_alias_component(scope)
                && is_safe_package_alias_component(bare)
        }
        _ => false,
    }
}

fn is_safe_package_alias_component(component: &str) -> bool {
    if component.is_empty() || matches!(component, "." | "..") {
        return false;
    }
    if component.len() >= 2 && component.as_bytes()[1] == b':' {
        return false;
    }
    !std::path::Path::new(component).components().any(|c| {
        matches!(
            c,
            std::path::Component::ParentDir
                | std::path::Component::RootDir
                | std::path::Component::Prefix(_)
        )
    })
}

fn dep_path_has_registry_version(dep_path: &str, name: &str) -> bool {
    let Some(tail) = dep_path
        .strip_prefix('/')
        .unwrap_or(dep_path)
        .strip_prefix(name)
        .and_then(|rest| rest.strip_prefix('@'))
    else {
        return false;
    };
    let version = tail.split('(').next().unwrap_or(tail);
    node_semver::Version::parse(version).is_ok()
}

#[cfg(test)]
mod tests {
    use super::{dep_path_has_registry_version, validate_dependency_aliases};
    use crate::{
        DepType, DirectDep, GitSource, LocalSource, LockedPackage, LockfileGraph, LockfileKind,
        PeerDepMeta, RemoteTarballSource,
    };
    use proptest::prelude::*;
    use std::collections::BTreeMap;
    use std::path::{Path, PathBuf};

    fn package_name() -> impl Strategy<Value = String> {
        prop_oneof![
            "[a-z][a-z0-9-]{0,20}".prop_map(|name| name),
            ("[a-z][a-z0-9-]{0,10}", "[a-z][a-z0-9-]{0,20}")
                .prop_map(|(scope, name)| format!("@{scope}/{name}")),
        ]
    }

    fn semver() -> impl Strategy<Value = String> {
        (0u16..1000, 0u16..1000, 0u16..1000)
            .prop_map(|(major, minor, patch)| format!("{major}.{minor}.{patch}"))
    }

    fn path_source() -> impl Strategy<Value = LocalSource> {
        ("[a-z][a-z0-9_-]{0,12}", prop_oneof![0u8..5, 5u8..10]).prop_map(|(path, kind)| {
            let path = PathBuf::from(format!("./vendor/{path}"));
            match kind {
                0 => LocalSource::Directory(path),
                1 => LocalSource::Tarball(path.with_extension("tgz")),
                2 => LocalSource::Link(path),
                3 => LocalSource::Portal(path),
                _ => LocalSource::Exec(path),
            }
        })
    }

    fn local_source() -> impl Strategy<Value = LocalSource> {
        prop_oneof![
            path_source(),
            "[a-z][a-z0-9-]{0,20}".prop_map(|repo| LocalSource::Git(GitSource {
                url: format!("https://github.com/acme/{repo}.git"),
                committish: None,
                resolved: "0123456789abcdef0123456789abcdef01234567".to_string(),
                integrity: None,
                subpath: None,
            })),
            "[a-z][a-z0-9-]{0,20}".prop_map(|tarball| LocalSource::RemoteTarball(
                RemoteTarballSource {
                    url: format!("https://registry.example/{tarball}.tgz"),
                    integrity: String::new(),
                    git_hosted: false,
                },
            )),
        ]
    }

    #[test]
    fn rejects_unsafe_importer_dependency_aliases() {
        for alias in [
            "../../../escape",
            ".bin",
            ".pnpm",
            "node_modules",
            "@scope/pkg/extra",
            "\\evil",
            "foo\0bar",
            "/etc/passwd",
            "C:pkg",
        ] {
            let mut graph = LockfileGraph::default();
            graph.importers.insert(
                ".".into(),
                vec![DirectDep {
                    name: alias.into(),
                    dep_path: "ok@1.0.0".into(),
                    dep_type: DepType::Production,
                    specifier: Some("1.0.0".into()),
                }],
            );

            let err = validate_dependency_aliases(Path::new("pnpm-lock.yaml"), &graph)
                .expect_err("unsafe alias must be rejected");
            assert!(
                err.to_string().contains("unsafe dependency alias"),
                "unexpected error: {err}"
            );
        }
    }

    #[test]
    fn rejects_unsafe_package_dependency_aliases() {
        for package in [
            LockedPackage {
                name: "parent".into(),
                version: "1.0.0".into(),
                dep_path: "parent@1.0.0".into(),
                dependencies: BTreeMap::from([("../escape".into(), "1.0.0".into())]),
                ..LockedPackage::default()
            },
            LockedPackage {
                name: "parent".into(),
                version: "1.0.0".into(),
                dep_path: "parent@1.0.0".into(),
                declared_dependencies: BTreeMap::from([("../escape".into(), "^1.0.0".into())]),
                ..LockedPackage::default()
            },
            LockedPackage {
                name: "parent".into(),
                version: "1.0.0".into(),
                dep_path: "parent@1.0.0".into(),
                peer_dependencies_meta: BTreeMap::from([(
                    "../escape".into(),
                    PeerDepMeta { optional: true },
                )]),
                ..LockedPackage::default()
            },
        ] {
            let mut graph = LockfileGraph::default();
            graph.packages.insert("parent@1.0.0".into(), package);

            let err = validate_dependency_aliases(Path::new("pnpm-lock.yaml"), &graph)
                .expect_err("unsafe alias must be rejected");
            assert!(
                err.to_string()
                    .contains("package parent@1.0.0 has unsafe dependency alias `../escape`"),
                "unexpected error: {err}"
            );
        }
    }

    #[test]
    fn accepts_valid_scoped_and_unscoped_dependency_aliases() {
        let mut graph = LockfileGraph::default();
        graph.importers.insert(
            ".".into(),
            vec![
                DirectDep {
                    name: "left-pad".into(),
                    dep_path: "left-pad@1.3.0".into(),
                    dep_type: DepType::Production,
                    specifier: Some("1.3.0".into()),
                },
                DirectDep {
                    name: "@scope/pkg".into(),
                    dep_path: "@scope/pkg@1.0.0".into(),
                    dep_type: DepType::Dev,
                    specifier: Some("1.0.0".into()),
                },
            ],
        );
        graph.packages.insert(
            "parent@1.0.0".into(),
            LockedPackage {
                name: "parent".into(),
                version: "1.0.0".into(),
                dep_path: "parent@1.0.0".into(),
                dependencies: BTreeMap::from([
                    ("left-pad".into(), "1.3.0".into()),
                    ("@scope/pkg".into(), "1.0.0".into()),
                ]),
                ..LockedPackage::default()
            },
        );

        validate_dependency_aliases(Path::new("pnpm-lock.yaml"), &graph)
            .expect("valid aliases should pass");
    }

    proptest! {
        #[test]
        fn dep_path_registry_version_accepts_name_at_semver(name in package_name(), version in semver()) {
            let dep_path = format!("{name}@{version}");
            prop_assert!(dep_path_has_registry_version(&dep_path, &name));
        }

        #[test]
        fn dep_path_registry_version_rejects_local_source_dep_paths(
            name in package_name(),
            source in local_source(),
        ) {
            let dep_path = source.dep_path(&name);
            prop_assert!(!dep_path_has_registry_version(&dep_path, &name));
        }
    }

    #[test]
    fn a_config_change_that_moves_no_package_is_written() {
        use crate::{CatalogEntry, RuntimePin};
        type Change = fn(&mut LockfileGraph);
        let override_one: Change = |graph| {
            graph.overrides.insert("foo".into(), "1.0.0".into());
        };
        let catalog: Change = |graph| {
            let entry = CatalogEntry {
                specifier: "^1".into(),
                version: "1.0.0".into(),
            };
            let named = graph.catalogs.entry("default".into()).or_default();
            named.insert("foo".into(), entry);
        };
        let ignore: Change = |graph| {
            graph.ignored_optional_dependencies.insert("foo".into());
        };
        let pin: Change = |graph| {
            let pin = RuntimePin {
                specifier: "^24".into(),
                version: "24.1.0".into(),
                dev: true,
                ..Default::default()
            };
            let own = graph.runtimes.entry(".".into()).or_default();
            own.insert("node".into(), pin);
        };
        let peers: Change = |graph| graph.settings.auto_install_peers = false;
        let resolution: Change = |graph| {
            graph.settings.resolution = Some(crate::ResolutionSettings {
                auto_dedupe: false,
                dedupe_injected_deps: true,
                dedupe_peer_dependents: true,
                plain_ranges: aube_util::pkg::PlainRanges::Registry,
            });
        };
        let hook: Change = |graph| graph.pnpmfile_checksum = Some("sha256-a".into());
        let patch: Change = |graph| {
            let hashes = &mut graph.patched_dependency_hashes;
            hashes.insert("foo@^1".into(), "a".repeat(64));
        };
        let patch_file: Change = |graph| {
            let paths = &mut graph.patched_dependencies;
            paths.insert("foo@1.0.0".into(), "patches/foo.patch".into());
        };
        let pnpm = [
            override_one,
            catalog,
            ignore,
            pin,
            peers,
            resolution,
            hook,
            patch,
        ];
        let mut without = LockfileGraph::default();
        without.importers.insert(".".into(), Vec::new());
        let manifest = asks_for_node(Some("^24"));
        for (kind, changes) in [
            (LockfileKind::Aube, &pnpm[..]),
            (LockfileKind::Pnpm, &pnpm),
            (LockfileKind::Bun, &[override_one, catalog, patch_file]),
        ] {
            for (index, change) in changes.iter().enumerate() {
                let mut with = without.clone();
                change(&mut with);
                for (before, after) in [(&without, &with), (&with, &without)] {
                    let dir = tempfile::tempdir().unwrap();
                    let path = super::rewrite_lockfile_as(dir.path(), before, &manifest, kind);
                    let noop = |graph| is_noop(path.as_ref().unwrap(), graph, &manifest, kind);
                    assert!(noop(before), "{kind:?}, change {index}, as it is");
                    assert!(!noop(after), "{kind:?}, change {index}");
                }
            }
        }
        // `bun.lock` holds a patch's path and not its hash.
        let mut patched = without.clone();
        patched.packages.insert(
            "foo@1.0.0".into(),
            LockedPackage {
                name: "foo".into(),
                version: "1.0.0".into(),
                dep_path: "foo@1.0.0".into(),
                ..LockedPackage::default()
            },
        );
        let own = patched.importers.get_mut(".").unwrap();
        own.push(DirectDep {
            name: "foo".into(),
            dep_path: "foo@1.0.0".into(),
            dep_type: DepType::Production,
            specifier: Some("^1.0.0".into()),
        });
        patch_file(&mut patched);
        let hashes = &mut patched.patched_dependency_hashes;
        hashes.insert("foo@1.0.0".into(), "a".repeat(64));
        let depends = serde_json::json!({"name": "p", "dependencies": {"foo": "^1.0.0"}});
        let depends: aube_manifest::PackageJson = serde_json::from_value(depends).unwrap();
        for (kind, same) in [(LockfileKind::Bun, true), (LockfileKind::Pnpm, false)] {
            let dir = tempfile::tempdir().unwrap();
            let path = super::rewrite_lockfile_as(dir.path(), &patched, &depends, kind).unwrap();
            assert!(is_noop(&path, &patched, &depends, kind));
            let mut edited = patched.clone();
            let hashes = &mut edited.patched_dependency_hashes;
            hashes.insert("foo@1.0.0".into(), "b".repeat(64));
            let noop = is_noop(&path, &edited, &depends, kind);
            assert_eq!(noop, same, "{kind:?} with another patch in the same file");
        }
        // npm's format records none of it, so the file is left alone.
        let dir = tempfile::tempdir().unwrap();
        let kind = LockfileKind::Npm;
        let path = super::rewrite_lockfile_as(dir.path(), &without, &manifest, kind).unwrap();
        let mut with = without.clone();
        override_one(&mut with);
        assert!(is_noop(&path, &with, &manifest, kind));
        // Only the reader's record says that the file has a member as a package.
        let mut existing = parsed(&path, kind);
        existing.unlinked_members.insert(crate::UnlinkedMember {
            name: "lib".into(),
            version: "1.0.5".into(),
            dir: "packages/lib".into(),
        });
        let text = super::changed_text(&path, &existing, &with, &manifest, kind);
        assert!(text.unwrap().is_some());
    }

    /// Whether a no-churn write of `graph` leaves the lockfile at `path` alone.
    fn is_noop(
        path: &Path,
        graph: &LockfileGraph,
        manifest: &aube_manifest::PackageJson,
        kind: LockfileKind,
    ) -> bool {
        let content = super::read_lockfile(path).unwrap();
        let options = super::ParseOptions::default();
        let existing = super::parse_one(path, content, kind, manifest, options);
        super::changed_text(path, &existing.unwrap(), graph, manifest, kind)
            .unwrap()
            .is_none()
    }

    /// A project's own package.json has no place in a resolved graph, and an
    /// override is in one as the version it gives.
    #[test]
    fn a_workspace_and_an_overridden_dependency_are_written_only_when_they_change() {
        let root = serde_json::json!({
            "name": "p",
            "workspaces": ["packages/*"],
            "dependencies": {"foo": "^1.0.0"},
            "overrides": {"foo": "2.0.0"},
        });
        let root: aube_manifest::PackageJson = serde_json::from_value(root).unwrap();
        let foo = LockedPackage {
            name: "foo".into(),
            version: "2.0.0".into(),
            dep_path: "foo@2.0.0".into(),
            integrity: Some("sha512-AAA==".into()),
            ..Default::default()
        };
        let mut graph = LockfileGraph::default();
        graph.overrides.insert("foo".into(), "2.0.0".into());
        graph.packages.insert("foo@2.0.0".into(), foo);
        let resolved = DirectDep {
            name: "foo".into(),
            dep_path: "foo@2.0.0".into(),
            dep_type: DepType::Production,
            specifier: Some("2.0.0".into()),
        };
        graph.importers.insert(".".into(), vec![resolved]);
        graph.importers.insert("packages/a".into(), Vec::new());
        // Nothing installs this one, so only the project's own entry names it.
        let peers = |range: &str| serde_json::json!({"bar": range});
        let member = serde_json::json!({
            "name": "a",
            "version": "1.0.0",
            "peerDependencies": peers(">=1"),
        });
        for kind in [LockfileKind::Bun, LockfileKind::Npm] {
            let dir = tempfile::tempdir().unwrap();
            std::fs::create_dir_all(dir.path().join("packages/a")).unwrap();
            let declare = |member: &serde_json::Value| {
                let path = dir.path().join("packages/a/package.json");
                std::fs::write(path, member.to_string()).unwrap();
            };
            declare(&member);
            let path = super::rewrite_lockfile_as(dir.path(), &graph, &root, kind).unwrap();
            assert!(is_noop(&path, &graph, &root, kind), "{kind:?} as it is");
            for (field, value) in [
                ("version", serde_json::json!("1.0.1")),
                ("peerDependencies", peers(">=2")),
            ] {
                let mut edited = member.clone();
                edited[field] = value;
                declare(&edited);
                let noop = is_noop(&path, &graph, &root, kind);
                assert!(!noop, "{kind:?} with another {field}");
            }
        }
    }

    /// A peer that a project declares is not in its graph. Neither is the root's name,
    /// which Bun leaves as it was until something else changes.
    #[test]
    fn a_peer_of_a_bun_project_is_written_and_another_name_is_not() {
        let manifest = |name: &str, peers: serde_json::Value| -> aube_manifest::PackageJson {
            let manifest = serde_json::json!({"name": name, "peerDependencies": peers});
            serde_json::from_value(manifest).unwrap()
        };
        let mut graph = LockfileGraph::default();
        graph.importers.insert(".".into(), Vec::new());
        let dir = tempfile::tempdir().unwrap();
        let kind = LockfileKind::Bun;
        let before = manifest("p", serde_json::json!({}));
        let path = super::rewrite_lockfile_as(dir.path(), &graph, &before, kind).unwrap();
        let renamed = manifest("q", serde_json::json!({}));
        assert!(is_noop(&path, &graph, &renamed, kind));
        let with_peer = manifest("p", serde_json::json!({"foo": "^1.0.0"}));
        assert!(!is_noop(&path, &graph, &with_peer, kind));
    }

    fn parsed(path: &Path, kind: LockfileKind) -> LockfileGraph {
        let manifest = aube_manifest::PackageJson::default();
        let content = super::read_lockfile(path).unwrap();
        super::parse_one(
            path,
            content,
            kind,
            &manifest,
            super::ParseOptions::default(),
        )
        .unwrap()
    }

    /// A manifest that asks for Node `range`, or for none.
    fn asks_for_node(range: Option<&str>) -> aube_manifest::PackageJson {
        let entry =
            |range| serde_json::json!({"name": "node", "version": range, "onFail": "download"});
        let engines = range.map(|range| serde_json::json!({"runtime": entry(range)}));
        serde_json::from_value(serde_json::json!({"name": "p", "devEngines": engines})).unwrap()
    }

    /// A graph with nothing but an importer per key of `pins`, each with the
    /// Node pin its value names.
    fn pinned(pins: &[(&str, &str, &str)]) -> LockfileGraph {
        let mut graph = LockfileGraph::default();
        for (importer, range, version) in pins {
            graph.importers.insert((*importer).into(), Vec::new());
            let pin = crate::RuntimePin {
                specifier: (*range).into(),
                version: (*version).into(),
                dev: true,
                has_bin: true,
                ..Default::default()
            };
            let own = graph.runtimes.entry((*importer).into()).or_default();
            own.insert("node".into(), pin);
        }
        graph
    }

    /// What a fresh resolve hands the writer: nothing a lockfile alone records.
    fn resolved_afresh(graph: &LockfileGraph) -> LockfileGraph {
        LockfileGraph {
            runtimes: BTreeMap::new(),
            trusted_dependencies: None,
            bun_config_version: None,
            bun_lockfile_version: None,
            extra_fields: BTreeMap::new(),
            workspace_extra_fields: BTreeMap::new(),
            ..graph.clone()
        }
    }

    #[test]
    fn what_only_the_lockfile_records_outlives_a_fresh_resolve() {
        let pnpm = pinned(&[(".", "^24", "24.1.0"), ("packages/a", "22.1.0", "22.1.0")]);
        let mut bun = pinned(&[]);
        bun.importers.insert(".".into(), Vec::new());
        bun.bun_config_version = Some(1);
        bun.bun_lockfile_version = Some(2);
        let extra = BTreeMap::from([("nubTest".to_string(), serde_json::json!({"x": 1}))]);
        bun.workspace_extra_fields.insert(".".into(), extra);
        let manifest = asks_for_node(Some("^24"));
        for (kind, recorded) in [
            (LockfileKind::Aube, &pnpm),
            (LockfileKind::Pnpm, &pnpm),
            (LockfileKind::Bun, &bun),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let path = super::rewrite_lockfile_as(dir.path(), recorded, &manifest, kind).unwrap();
            let before = std::fs::read_to_string(&path).unwrap();
            let mut graph = resolved_afresh(recorded);
            super::write_lockfile_with(dir.path(), &graph, &manifest, kind, true).unwrap();
            let after = std::fs::read_to_string(&path).unwrap();
            assert_eq!(after, before, "{kind:?}, with nothing changed");

            graph.overrides.insert("foo".into(), "1.0.0".into());
            super::write_lockfile_with(dir.path(), &graph, &manifest, kind, true).unwrap();
            let written = parsed(&path, kind);
            assert_eq!(written.overrides, graph.overrides, "{kind:?}");
            assert_eq!(written.runtimes, recorded.runtimes, "{kind:?}");
            assert_eq!(written.bun_config_version, recorded.bun_config_version);
            assert_eq!(written.bun_lockfile_version, recorded.bun_lockfile_version);
            let extra = |graph: &LockfileGraph| {
                let own = graph.workspace_extra_fields.get(".")?;
                own.get("nubTest").cloned()
            };
            assert_eq!(extra(&written), extra(recorded));
        }
    }

    /// Bun records the installed packages some project trusts. A list it wrote
    /// keeps its order, and an empty one says that nothing is trusted.
    #[test]
    fn bun_lock_records_the_trust_the_projects_declare() {
        let (root, member) = (serde_json::json!(["ms", "left-pad"]), ["is-odd"]);
        for (root, member, recorded, left) in [
            (Some(root.clone()), None, None, Some(&["ms"][..])),
            (
                Some(root),
                Some(&member),
                Some(&["is-odd", "ms"]),
                Some(&["is-odd", "ms"]),
            ),
            (
                None,
                Some(&member),
                Some(&["ms", "is-odd"]),
                Some(&["is-odd"]),
            ),
            (
                Some(serde_json::json!(["left-pad"])),
                None,
                Some(&["ms", "is-odd"]),
                None,
            ),
            (
                Some(serde_json::json!([])),
                None,
                Some(&["ms", "is-odd"]),
                Some(&[]),
            ),
            (None, None, Some(&["ms", "is-odd"]), None),
            (Some(serde_json::json!([])), None, None, Some(&[])),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let ranges = [("ms", "*"), ("odd", "npm:is-odd@*")];
            let manifest = serde_json::json!({
                "name": "p",
                "dependencies": BTreeMap::from(ranges),
                "trustedDependencies": root,
            });
            let manifest = serde_json::from_value(manifest).unwrap();
            let mut graph = LockfileGraph::default();
            if member.is_some() {
                let project = dir.path().join("packages/a");
                std::fs::create_dir_all(&project).unwrap();
                let own = serde_json::json!({"name": "a", "trustedDependencies": member});
                std::fs::write(project.join("package.json"), own.to_string()).unwrap();
                graph.importers.insert("packages/a".into(), Vec::new());
            }
            let packages = [("ms", None), ("odd", Some("is-odd"))].map(|(name, real)| {
                let key = format!("{name}@1.0.0");
                let package = LockedPackage {
                    name: name.into(),
                    alias_of: real.map(Into::into),
                    version: "1.0.0".into(),
                    dep_path: key.clone(),
                    ..Default::default()
                };
                (key, package)
            });
            graph.packages.extend(packages);
            let owned = |names: &[&str]| names.iter().map(ToString::to_string).collect();
            let deps = ranges.map(|(name, range)| DirectDep {
                name: name.into(),
                dep_path: format!("{name}@1.0.0"),
                dep_type: DepType::Production,
                specifier: Some(range.into()),
            });
            graph.importers.insert(".".into(), deps.into());
            graph.trusted_dependencies = recorded.map(|names| owned(names));
            let (kind, path) = (LockfileKind::Bun, dir.path().join("bun.lock"));
            crate::bun::write(&path, &graph, &manifest).unwrap();
            let mut afresh = resolved_afresh(&graph);
            super::write_lockfile_with(dir.path(), &afresh, &manifest, kind, true).unwrap();
            let written = parsed(&path, kind);
            let case = format!("{root:?}, {member:?}, {recorded:?}");
            afresh.trusted_dependencies = left.map(owned);
            assert_eq!(
                written.trusted_dependencies, afresh.trusted_dependencies,
                "{case}"
            );
            // The list alone made that write necessary. In a workspace the members'
            // own entries do too, as no resolve has them.
            let settled = super::lockfile_write_is_noop(&written, kind, &afresh);
            assert!(settled || member.is_some(), "{case}");
        }
    }

    #[test]
    fn a_recorded_runtime_follows_its_own_projects_manifest() {
        let locked = [(".", "^24", "24.1.0"), ("packages/a", "^24", "24.1.0")];
        // The range each project asks for now, and the one its pin ends up under.
        for (root, member, left) in [
            (Some("^24"), Some("^24"), [Some("^24"), Some("^24")]),
            (Some(">=22"), Some("24.1.0"), [Some(">=22"), Some("24.1.0")]),
            (Some("^26"), Some("^24"), [None, Some("^24")]),
            (Some("lts"), Some("^24"), [None, Some("^24")]),
            (None, Some("^24"), [None, Some("^24")]),
            (Some("^24"), None, [Some("^24"), None]),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let project = dir.path().join("packages/a");
            std::fs::create_dir_all(&project).unwrap();
            let text = serde_json::to_string(&asks_for_node(member)).unwrap();
            std::fs::write(project.join("package.json"), text).unwrap();
            let (graph, manifest) = (pinned(&locked), asks_for_node(root));
            let kind = LockfileKind::Pnpm;
            let path =
                super::write_lockfile_with(dir.path(), &graph, &manifest, kind, true).unwrap();
            let written = parsed(&path, kind);
            let range = |importer: &str| {
                let pin = written.runtimes.get(importer)?.get("node")?;
                Some(pin.specifier.as_str())
            };
            assert_eq!(
                [range("."), range("packages/a")],
                left,
                "{root:?} and {member:?}"
            );
        }
    }

    /// `app` depends on the project `bar`, and on `foo`, which has the registry's `bar` of the
    /// same version. Every lockfile keeps the two apart, and so does one converted from it. Only
    /// in Yarn 1 a project comes before the entry, so there `foo` has the project as well.
    #[test]
    fn a_project_is_not_the_package_of_its_name_and_version() {
        let pnpm = "lockfileVersion: '9.0'\n\nimporters:\n\n  .: {}\n\n  packages/app:\n    \
                    dependencies:\n      bar:\n        specifier: workspace:*\n        version: \
                    link:../bar\n      foo:\n        specifier: 1.0.0\n        version: 1.0.0\n\n  \
                    packages/bar: {}\n\npackages:\n\n  bar@1.0.0:\n    resolution: {integrity: \
                    sha512-BAR==}\n\n  foo@1.0.0:\n    resolution: {integrity: \
                    sha512-FOO==}\n\nsnapshots:\n\n  bar@1.0.0: {}\n\n  foo@1.0.0:\n    \
                    dependencies:\n      bar: 1.0.0\n";
        let npm = r#"{ "name": "root", "lockfileVersion": 3, "packages": {
            "": { "name": "root", "workspaces": ["packages/*"] },
            "node_modules/app": { "resolved": "packages/app", "link": true },
            "node_modules/bar": { "resolved": "packages/bar", "link": true },
            "node_modules/foo": { "version": "1.0.0", "dependencies": { "bar": "^1.0.0" } },
            "node_modules/foo/node_modules/bar": { "version": "1.0.0",
                "resolved": "https://registry.npmjs.org/bar/-/bar-1.0.0.tgz" },
            "packages/app": { "version": "1.0.0", "dependencies": { "bar": "*", "foo": "1.0.0" } },
            "packages/bar": { "version": "1.0.0" } } }"#;
        let bun = r#"{ "lockfileVersion": 1,
            "workspaces": {
                "": { "name": "root" },
                "packages/app": { "name": "app", "version": "1.0.0",
                    "dependencies": { "bar": "workspace:*", "foo": "1.0.0" } },
                "packages/bar": { "name": "bar", "version": "1.0.0" } },
            "packages": {
                "app": ["app@workspace:packages/app"],
                "bar": ["bar@workspace:packages/bar"],
                "foo": ["foo@1.0.0", "", { "dependencies": { "bar": "^1.0.0" } }, "sha512-FOO=="],
                "foo/bar": ["bar@1.0.0", "", {}, "sha512-BAR=="] } }"#;
        let yarn_1 = "# yarn lockfile v1\n\n\nbar@^1.0.0:\n  version \"1.0.0\"\n\nfoo@1.0.0:\n  \
                      version \"1.0.0\"\n  dependencies:\n    bar \"^1.0.0\"\n";
        let yarn_4 = "__metadata:\n  version: 8\n  cacheKey: 10\n\n\"bar@npm:^1.0.0\":\n  version: \
                      1.0.0\n  resolution: \"bar@npm:1.0.0\"\n  languageName: node\n  linkType: \
                      hard\n\n\"bar@workspace:*, bar@workspace:packages/bar\":\n  version: \
                      0.0.0-use.local\n  resolution: \"bar@workspace:packages/bar\"\n  \
                      languageName: unknown\n  linkType: soft\n\n\"foo@npm:1.0.0\":\n  version: \
                      1.0.0\n  resolution: \"foo@npm:1.0.0\"\n  dependencies:\n    bar: \
                      \"npm:^1.0.0\"\n  languageName: node\n  linkType: hard\n";
        // What `app` and `foo` have for `bar`: the project's folder, if it is that.
        let bars = |graph: &LockfileGraph| {
            let folder = |package: &LockedPackage| match &package.local_source {
                Some(link @ LocalSource::Link(_)) => link.path_posix(),
                source => format!("{} {source:?}", package.version),
            };
            let rows = &graph.importers["packages/app"];
            let row = rows.iter().find(|it| it.name == "bar").unwrap();
            let by_app = graph.packages.get(&row.dep_path);
            let foo = graph.packages.values().find(|it| it.name == "foo").unwrap();
            [
                by_app.map_or("packages/bar".to_string(), folder),
                folder(graph.dependency(foo, "bar").unwrap()),
            ]
        };
        for (kind, text) in [
            (LockfileKind::Pnpm, pnpm),
            (LockfileKind::Npm, npm),
            (LockfileKind::Bun, bun),
            (LockfileKind::Yarn, yarn_1),
            (LockfileKind::YarnBerry, yarn_4),
        ] {
            let range = match kind {
                LockfileKind::Npm | LockfileKind::Yarn => "*",
                _ => "workspace:*",
            };
            let dir = tempfile::tempdir().unwrap();
            let app = format!(
                r#"{{"name":"app","version":"1.0.0","dependencies":{{"bar":"{range}","foo":"1.0.0"}}}}"#
            );
            for (path, manifest) in [
                (".", r#"{"name":"root","workspaces":["packages/*"]}"#),
                ("packages/app", &app),
                ("packages/bar", r#"{"name":"bar","version":"1.0.0"}"#),
            ] {
                std::fs::create_dir_all(dir.path().join(path)).unwrap();
                std::fs::write(dir.path().join(path).join("package.json"), manifest).unwrap();
            }
            let manifest = dir.path().join("package.json");
            let manifest = aube_manifest::PackageJson::from_path(&manifest).unwrap();
            let read = |path: &Path, kind| {
                let content = super::read_lockfile(path).unwrap();
                super::parse_one(path, content, kind, &manifest, Default::default()).unwrap()
            };
            let lockfile = dir.path().join(kind.filename());
            std::fs::write(&lockfile, text).unwrap();
            let mut graph = read(&lockfile, kind);
            let by_foo = match kind {
                LockfileKind::Yarn => "packages/bar",
                _ => "1.0.0 None",
            };
            assert_eq!(bars(&graph), ["packages/bar", by_foo], "{kind:?}");
            std::fs::remove_file(&lockfile).unwrap();
            // A switch asks the registry for the checksums that a lockfile lacks. An entry
            // without one can be a project's in `package-lock.json`.
            for package in graph.packages.values_mut() {
                if package.local_source.is_none() {
                    package.integrity = Some(format!("sha512-{}==", "A".repeat(86)));
                }
            }
            for to in [LockfileKind::Pnpm, LockfileKind::Npm, LockfileKind::Bun] {
                let path = super::rewrite_lockfile_as(dir.path(), &graph, &manifest, to).unwrap();
                let bars = bars(&read(&path, to));
                assert_eq!(bars, ["packages/bar", by_foo], "from {kind:?} to {to:?}");
                std::fs::remove_file(&path).unwrap();
            }
        }
    }

    /// The formats that hold one entry per package, whose writers follow each
    /// package's dependencies to list them and to find what the file has to hold.
    const FLAT_KINDS: [LockfileKind; 4] = [
        LockfileKind::Npm,
        LockfileKind::Yarn,
        LockfileKind::YarnBerry,
        LockfileKind::Bun,
    ];

    /// `parent@1.0.0`, a direct dependency from the registry, depending on `child`.
    fn parent_and_child(child: LockedPackage, declared: &str) -> LockfileGraph {
        let tail = child.dep_path.strip_prefix("child@").unwrap().to_string();
        let parent = LockedPackage {
            name: "parent".into(),
            version: "1.0.0".into(),
            dep_path: "parent@1.0.0".into(),
            integrity: Some("sha512-AAA==".into()),
            tarball_url: Some("https://registry.npmjs.org/parent/-/parent-1.0.0.tgz".into()),
            dependencies: BTreeMap::from([("child".into(), tail)]),
            declared_dependencies: BTreeMap::from([("child".into(), declared.into())]),
            declared_dependencies_known: true,
            ..Default::default()
        };
        let mut graph = LockfileGraph::default();
        graph.importers.insert(
            ".".into(),
            vec![DirectDep {
                name: "parent".into(),
                dep_path: parent.dep_path.clone(),
                dep_type: DepType::Production,
                specifier: Some("^1.0.0".into()),
            }],
        );
        for pkg in [parent, child] {
            graph.packages.insert(pkg.dep_path.clone(), pkg);
        }
        graph
    }

    fn asks_for_parent() -> aube_manifest::PackageJson {
        serde_json::from_str(r#"{"name":"root","dependencies":{"parent":"^1.0.0"}}"#).unwrap()
    }

    /// Whatever source a package comes from, and whether the graph comes from a
    /// resolve or from `pnpm-lock.yaml`, which spells a git or tarball dependency by
    /// its address and declares no range: the package that asks for it still does in the
    /// lockfile written, with a range that leads there.
    #[test]
    fn every_writer_keeps_a_dependency_from_any_source() {
        let commit = "a".repeat(40);
        let archive = |url: String, git_hosted| {
            LocalSource::RemoteTarball(RemoteTarballSource {
                url,
                integrity: "sha512-BBB==".into(),
                git_hosted,
            })
        };
        let repository = |url: &str| {
            LocalSource::Git(GitSource {
                url: url.into(),
                committish: None,
                resolved: commit.clone(),
                integrity: None,
                subpath: None,
            })
        };
        let sources = [
            (None, "^1.0.0"),
            (
                Some(repository("https://git.example.com/acme/child.git")),
                "git+https://git.example.com/acme/child.git",
            ),
            (
                Some(repository("ssh://git@git.example.com/acme/child.git")),
                "git+ssh://git@git.example.com/acme/child.git#main",
            ),
            (
                Some(archive(
                    format!("https://codeload.github.com/acme/child/tar.gz/{commit}"),
                    true,
                )),
                "acme/child#main",
            ),
            (
                Some(archive("https://example.com/child.tgz".into(), false)),
                "https://example.com/child.tgz",
            ),
            (
                Some(LocalSource::Tarball("child.tgz".into())),
                "file:child.tgz",
            ),
            // A folder an override puts in the place of a registry package. Yarn finds
            // that through the manifest's `resolutions`, not in the lockfile.
            (Some(LocalSource::Directory("child".into())), "^1.0.0"),
            (Some(LocalSource::Link("child".into())), "^1.0.0"),
        ];
        let manifest = asks_for_parent();
        let mut lost = Vec::new();
        for (source, declared) in sources {
            let dep_path = match &source {
                Some(source) => source.dep_path("child"),
                None => "child@1.0.0".to_string(),
            };
            let resolved = parent_and_child(
                LockedPackage {
                    name: "child".into(),
                    version: "1.0.0".into(),
                    dep_path,
                    integrity: Some("sha512-BBB==".into()),
                    tarball_url: source
                        .is_none()
                        .then(|| "https://registry.npmjs.org/child/-/child-1.0.0.tgz".into()),
                    local_source: source.clone(),
                    ..Default::default()
                },
                declared,
            );
            let exact = resolved.packages.values().find(|pkg| pkg.name == "child");
            let exact = exact.unwrap().exact_range();
            let dir = tempfile::tempdir().unwrap();
            std::fs::write(dir.path().join("child.tgz"), "").unwrap();
            std::fs::create_dir(dir.path().join("child")).unwrap();
            let folder = r#"{"name":"child","version":"1.0.0"}"#;
            std::fs::write(dir.path().join("child/package.json"), folder).unwrap();
            let pnpm = LockfileKind::Pnpm;
            let path = super::rewrite_lockfile_as(dir.path(), &resolved, &manifest, pnpm);
            let from_pnpm = parsed(&path.unwrap(), pnpm);
            // A conversion adds the declared ranges, and pins what they exclude.
            let mut converted = from_pnpm.clone();
            let parent = converted.packages.get_mut("parent@1.0.0").unwrap();
            parent.declared_dependencies = resolved.packages["parent@1.0.0"]
                .declared_dependencies
                .clone();
            converted.pin_excluded_versions();
            let origins = [
                ("a resolve", &resolved),
                ("pnpm", &from_pnpm),
                ("a conversion", &converted),
            ];
            for (origin, graph) in origins {
                for kind in FLAT_KINDS {
                    let in_folder = matches!(
                        source,
                        Some(LocalSource::Directory(_) | LocalSource::Link(_))
                    );
                    if in_folder && matches!(kind, LockfileKind::Yarn | LockfileKind::YarnBerry) {
                        continue;
                    }
                    let case = format!("{declared} from {origin} to {kind:?}");
                    let path = match super::rewrite_lockfile_as(dir.path(), graph, &manifest, kind)
                    {
                        Ok(path) => path,
                        Err(e) => {
                            lost.push(format!("{case}: {e}"));
                            continue;
                        }
                    };
                    let content = std::fs::read_to_string(&path).unwrap();
                    let options = Default::default();
                    let read = super::parse_one(&path, content.clone(), kind, &manifest, options);
                    let read = read.unwrap();
                    let parent = &read.packages["parent@1.0.0"];
                    let child = parent.dependencies.get("child");
                    let child = child.and_then(|value| read.edge_target("child", value));
                    let found = child.is_some_and(|key| {
                        read.packages[&key].local_source.is_some() == source.is_some()
                    });
                    let range = match (origin, kind) {
                        // npm would take the path from the package that lists it.
                        ("pnpm" | "a conversion", LockfileKind::Npm) if in_folder => "1.0.0",
                        ("pnpm", _) => &exact,
                        ("a conversion", _) if in_folder => &exact,
                        _ => declared,
                    };
                    // Yarn 2+ asks for a source by its address, whatever is declared.
                    let asked = kind == LockfileKind::YarnBerry
                        || parent
                            .declared_dependencies
                            .get("child")
                            .map(String::as_str)
                            == Some(range);
                    if !found || !asked {
                        lost.push(format!("{case}:\n{content}"));
                    }
                    std::fs::remove_file(&path).unwrap();
                }
            }
        }
        assert!(lost.is_empty(), "{}", lost.join("\n\n"));
    }

    /// A dependency the graph has no package for can't be written, and leaving it out
    /// would make an install miss it. One that is optional may be left out.
    #[test]
    fn a_dependency_without_a_package_stops_the_write() {
        let child = LockedPackage {
            name: "child".into(),
            version: "2.0.0".into(),
            dep_path: "child@2.0.0".into(),
            ..Default::default()
        };
        let mut graph = parent_and_child(child, "^2.0.0");
        graph.packages.remove("child@2.0.0");
        let mut optional = graph.clone();
        let parent = optional.packages.get_mut("parent@1.0.0").unwrap();
        parent.optional_dependencies = parent.dependencies.clone();
        let manifest = asks_for_parent();
        for kind in FLAT_KINDS {
            let dir = tempfile::tempdir().unwrap();
            let refused = super::rewrite_lockfile_as(dir.path(), &graph, &manifest, kind);
            let message = refused
                .expect_err("written without the dependency")
                .to_string();
            assert!(
                message.contains("parent@1.0.0 depends on child, locked to `2.0.0`"),
                "{kind:?}: {message}"
            );
            let left = std::fs::read_dir(dir.path()).unwrap().count();
            assert_eq!(left, 0, "{kind:?} left a file behind");
            super::rewrite_lockfile_as(dir.path(), &optional, &manifest, kind).unwrap();
        }
    }

    #[test]
    fn tarball_urls_are_written_when_asked_for_and_the_lockfile_lacks_them() {
        let manifest = aube_manifest::PackageJson::default();
        let foo = LockedPackage {
            name: "foo".into(),
            version: "1.0.0".into(),
            dep_path: "foo@1.0.0".into(),
            integrity: Some("sha512-AAA==".into()),
            tarball_url: Some("https://registry.npmjs.org/foo/-/foo-1.0.0.tgz".into()),
            ..Default::default()
        };
        let mut plain = LockfileGraph::default();
        plain.importers.insert(".".into(), Vec::new());
        plain.packages.insert("foo@1.0.0".into(), foo);
        let mut asked = plain.clone();
        asked.settings.lockfile_include_tarball_url = true;
        // What pnpm writes: the URL, and nothing about the setting.
        let mut by_pnpm = plain.clone();
        by_pnpm
            .packages
            .get_mut("foo@1.0.0")
            .unwrap()
            .force_tarball_url = true;
        for (on_disk, graph, noop) in [
            (&plain, &asked, false),
            (&asked, &asked, true),
            (&by_pnpm, &asked, true),
            (&asked, &plain, true),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let kind = LockfileKind::Pnpm;
            let path = super::rewrite_lockfile_as(dir.path(), on_disk, &manifest, kind).unwrap();
            let written = std::fs::read_to_string(&path).unwrap();
            assert_eq!(is_noop(&path, graph, &manifest, kind), noop, "{written}");
        }
    }

    /// Windows refuses a rename over a lockfile another process holds open
    /// without delete sharing. npm writes `package-lock.json` in place then;
    /// pnpm stops with the error and leaves `pnpm-lock.yaml` as it was.
    #[cfg(windows)]
    #[test]
    fn a_held_lockfile_is_written_in_place_only_by_a_format_whose_tool_does() {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_SHARE_READ: u32 = 1;
        const FILE_SHARE_WRITE: u32 = 2;
        let dir = tempfile::tempdir().unwrap();
        let manifest = aube_manifest::PackageJson::default();
        let graph = LockfileGraph::default();
        for (kind, in_place) in [(LockfileKind::Npm, true), (LockfileKind::Pnpm, false)] {
            let path = dir.path().join(kind.filename());
            std::fs::write(&path, "before").unwrap();
            let _held = std::fs::OpenOptions::new()
                .read(true)
                .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
                .open(&path)
                .unwrap();
            let written = super::rewrite_lockfile_as(dir.path(), &graph, &manifest, kind);
            let after = std::fs::read_to_string(&path).unwrap();
            assert_eq!(written.is_ok(), in_place, "{kind:?}: {written:?}");
            assert_eq!(after != "before", in_place, "{kind:?}: {after}");
        }
    }
}

/// Replace `LockfileKind::Yarn` with `LockfileKind::YarnBerry` when
/// the yarn.lock at `path` is actually a yarn 2+ lockfile. Other
/// kinds pass through unchanged.
///
/// `lockfile_candidates` only knows filenames, not content, so the
/// yarn entry is always tagged `Yarn`. Callers that need the precise
/// variant (install write-back, import conversions, drift logging)
/// funnel through this helper after confirming the candidate exists.
pub(crate) fn refine_yarn_kind(path: &Path, kind: LockfileKind) -> LockfileKind {
    if kind == LockfileKind::Yarn && yarn::is_berry_path(path) {
        LockfileKind::YarnBerry
    } else {
        kind
    }
}

/// `path` as someone in the current directory would write it.
fn from_current_dir(path: &Path) -> std::path::Display<'_> {
    let current = std::env::current_dir().ok();
    let below = current.and_then(|dir| path.strip_prefix(dir).ok());
    below.unwrap_or(path).display()
}

/// The pnpm that wrote a `lockfileVersion`, for those still around.
fn pnpm_era(version: &str) -> &'static str {
    match version {
        "6.0" | "6" => " (pnpm 8)",
        "5.4" => " (pnpm 7)",
        "5.3" => " (pnpm 6)",
        _ => "",
    }
}

#[derive(Debug, thiserror::Error, miette::Diagnostic)]
pub enum Error {
    #[error("no lockfile found in {0}")]
    #[diagnostic(code(ERR_AUBE_NO_LOCKFILE))]
    NotFound(std::path::PathBuf),
    /// `package.json` declares a package manager but the only
    /// lockfile(s) on disk belong to other tools. Emitted by
    /// [`crate::resolve_project_lockfile_kind`]; the fields stay
    /// machine-readable so embedders can render their own surface.
    #[error(
        "package.json declares `{declared}` (via `{field}`), but {expected} is missing — found {found} instead"
    )]
    #[diagnostic(
        code(ERR_AUBE_LOCKFILE_DECLARATION_MISMATCH),
        help(
            "generate {expected} with `{declared}` (or `aube import` to convert the existing lockfile), remove the stray lockfile(s), or change the declared package manager"
        )
    )]
    DeclarationMismatch {
        /// The declared tool name (`pnpm`, `npm`, `yarn`, `bun`).
        declared: String,
        /// Which `package.json` field declared it (`packageManager`
        /// or `devEngines.packageManager`).
        field: &'static str,
        /// The declared tool's lockfile filename.
        expected: &'static str,
        /// Comma-joined filenames of the lockfiles actually on disk.
        found: String,
    },
    /// Lockfiles from two or more package managers exist and
    /// `package.json` doesn't say which tool owns the project.
    /// Emitted by [`crate::resolve_project_lockfile_kind`].
    #[error(
        "multiple lockfiles found: {found} — cannot tell which package manager owns this project"
    )]
    #[diagnostic(
        code(ERR_AUBE_LOCKFILE_AMBIGUOUS),
        help(
            "remove the stale lockfile(s), or declare the intended package manager in package.json (`packageManager` or `devEngines.packageManager`)"
        )
    )]
    AmbiguousLockfiles {
        /// Comma-joined filenames of the conflicting lockfiles.
        found: String,
    },
    /// pnpm lockfile formats older than v9 (`lockfileVersion` 5.x /
    /// 6.0, written by pnpm 8.x and earlier) put direct deps in a
    /// top-level `dependencies:` map and key packages as
    /// `/name@version`, with no `importers:` or `snapshots:`. Those
    /// parse into an *empty* graph rather than failing, so without
    /// this guard an install would link nothing and still exit 0.
    /// A format newer than v9 is refused too, rather than half read.
    #[error(
        "{} is lockfileVersion {version}{}; aube reads v9 (pnpm 9+).",
        from_current_dir(.path),
        pnpm_era(.version)
    )]
    #[diagnostic(code(ERR_AUBE_LOCKFILE_UNSUPPORTED_FORMAT))]
    UnsupportedPnpmLockfileVersion {
        path: std::path::PathBuf,
        version: String,
        #[help]
        remedy: &'static str,
    },
    /// A lockfile whose declared `lockfileVersion` is v9 or newer but
    /// whose body is pre-v9 (top-level `dependencies:`, no
    /// `importers:`). Shares the code above: the cause the user has to
    /// act on, and the remedy, are the same as a declared pre-v9
    /// version.
    #[error(
        "lockfile {path} declares lockfileVersion {version} but its body uses the pre-v9 pnpm layout ({marker})"
    )]
    #[diagnostic(
        code(ERR_AUBE_LOCKFILE_UNSUPPORTED_FORMAT),
        help(
            "aube reads pnpm lockfile version 9 (pnpm v9 and newer). regenerate it with `npx pnpm@latest install`, or delete the lockfile and run `aube install` to resolve from package.json"
        )
    )]
    PnpmLockfileLegacyLayout {
        path: std::path::PathBuf,
        version: String,
        /// Which pre-v9 shape was seen, rendered into the message so the
        /// user can see what gave the file away.
        marker: String,
    },
    #[error("failed to read lockfile {0}: {1}")]
    Io(std::path::PathBuf, std::io::Error),
    /// Structural/serialization lockfile errors that have no source
    /// location — shape checks (`must be a mapping`), version guards
    /// (`lockfileVersion N unsupported`), and `yaml_serde::to_string`
    /// failures during write.
    #[error("failed to parse lockfile {0}: {1}")]
    #[diagnostic(code(ERR_AUBE_LOCKFILE_PARSE))]
    Parse(std::path::PathBuf, String),
    /// A write of one project would drop the others.
    #[error("lockfile {0} already records other projects ({1})")]
    #[diagnostic(
        code(ERR_AUBE_LOCKFILE_PARSE),
        help("give each project a `lockfileDir` of its own, or list them in one workspace")
    )]
    OtherProjects(std::path::PathBuf, String),
    #[error("lockfile {0} has registry-style dependency path `{1}` backed by {2} resolution")]
    #[diagnostic(
        code(ERR_AUBE_RESOLUTION_SHAPE_MISMATCH),
        help(
            "run `aube install --no-frozen-lockfile` from a trusted manifest to regenerate the lockfile"
        )
    )]
    ResolutionShapeMismatch(std::path::PathBuf, String, &'static str),
    /// A lockfile entry names a dependency source (protocol) the reader
    /// can't resolve from that lockfile — a `git`/`jsr`/unknown source in
    /// a yarn.lock or bun.lock that a registry fetch can't satisfy.
    /// Reclassifying it to a registry `name@version` would 404 at fetch
    /// time (a confusing mid-install error past the abort window) or, for
    /// berry, silently drop the dependency — either way the installed tree
    /// diverges from the incumbent's. Raised at PLAN time (before any
    /// `node_modules` write) so the refusal is eager and precise. Fields
    /// stay machine-readable so embedders can render their own surface,
    /// matching [`Error::DeclarationMismatch`]. Only emitted under an
    /// embedder whose profile sets `strict_unsupported_source` (nub);
    /// standalone aube keeps its prior reclassify/drop default.
    #[error("lockfile {path} entry `{key}` uses the unsupported `{protocol}` source")]
    #[diagnostic(
        code(ERR_AUBE_LOCKFILE_UNSUPPORTED_SOURCE),
        help(
            "aube can't resolve this source from the lockfile — install with the package manager that wrote it, or remove the dependency"
        )
    )]
    UnsupportedSource {
        /// The lockfile path (also identifies the reader kind for remedy wording).
        path: std::path::PathBuf,
        /// The offending lockfile block key / spec (e.g. `foo@user/repo#abc`).
        key: String,
        /// The unsupported protocol token (`git`, `jsr`, `exec`, …).
        protocol: String,
    },
    /// The graph to write holds a dependency on a package that the file would
    /// have no entry for. Written all the same, it would leave the dependency
    /// out and an install from it would miss the package without a word.
    #[error(
        "cannot write {path}: {package} depends on {dependency}, locked to `{locked_to}`, and the lockfile has no such package"
    )]
    #[diagnostic(
        code(ERR_AUBE_LOCKFILE_MISSING_DEPENDENCY),
        help("delete the lockfile this one is made from and install again to resolve it afresh")
    )]
    MissingDependency {
        path: std::path::PathBuf,
        /// `name@version` of the package that asks.
        package: String,
        dependency: String,
        /// What the graph holds the dependency at: a version or an address.
        locked_to: String,
    },
    /// `bun.lock` spells where in `node_modules` each package goes, and each of these
    /// needs a copy of the next nested in it, without an end.
    #[error("cannot write {path}: each of these packages needs its own copy of the next: {cycle}")]
    #[diagnostic(
        code(ERR_AUBE_LOCKFILE_DEPENDENCY_CYCLE),
        help("pin one of them to a single version with `overrides` in package.json")
    )]
    DependencyCycle {
        path: std::path::PathBuf,
        /// One round of `name@version`, from a package to itself.
        cycle: String,
    },
    /// Two `patchedDependencies` version ranges both match one resolved
    /// package, so the patch is ambiguous. Mirrors pnpm's
    /// `PATCH_KEY_CONFLICT`. `message`/`hint` are pre-rendered by
    /// [`crate::patch_groups::PatchKeyConflict`] so the wording stays in
    /// one place.
    #[error("{message}")]
    #[diagnostic(code(ERR_AUBE_PATCH_KEY_CONFLICT), help("{hint}"))]
    PatchKeyConflict { message: String, hint: String },
    /// A `patchedDependencies` key's non-`*` version selector is not a
    /// valid semver range. Mirrors pnpm's `PATCH_NON_SEMVER_RANGE`.
    #[error("{0}")]
    #[diagnostic(code(ERR_AUBE_PATCH_NON_SEMVER_RANGE))]
    PatchNonSemverRange(String),
    /// Deserialization failure with a byte offset into the source
    /// content, so miette's `fancy` handler can draw a pointer at the
    /// offending byte of the lockfile. Reuses `aube_manifest`'s
    /// `ParseError` — identical shape, identical rendering — via the
    /// same `ParseDiag` pattern `aube-workspace` uses.
    #[error(transparent)]
    #[diagnostic(transparent)]
    ParseDiag(Box<aube_manifest::ParseError>),
}

/// Read a lockfile from disk, mapping I/O errors to `Error::Io`.
pub fn read_lockfile(path: &std::path::Path) -> Result<String, Error> {
    let file = on_disk(path);
    std::fs::read_to_string(&file).map_err(|e| Error::Io(file.to_path_buf(), e))
}

/// Parse a JSON lockfile document, attaching a miette source span on
/// failure so the fancy handler can point at the offending byte.
pub fn parse_json<T: serde::de::DeserializeOwned>(
    path: &std::path::Path,
    content: &str,
) -> Result<T, Error> {
    // sonic-rs takes an immutable &[u8], so the original `content`
    // bytes stay intact for the serde_json fallback's diagnostic.
    match sonic_rs::from_slice(content.as_bytes()) {
        Ok(v) => Ok(v),
        Err(_) => match serde_json::from_str(content) {
            Ok(v) => Ok(v),
            Err(e) => Err(Error::parse_json_err(path, content.to_string(), &e)),
        },
    }
}

impl Error {
    pub fn parse(path: &std::path::Path, msg: impl Into<String>) -> Self {
        Error::Parse(path.to_path_buf(), msg.into())
    }

    /// Build an [`Error::UnsupportedSource`] for a lockfile entry whose
    /// dependency source the reader can't resolve from that lockfile.
    pub fn unsupported_source(
        path: &std::path::Path,
        key: impl Into<String>,
        protocol: impl Into<String>,
    ) -> Self {
        Error::UnsupportedSource {
            path: path.to_path_buf(),
            key: key.into(),
            protocol: protocol.into(),
        }
    }

    pub fn parse_json_err(
        path: &std::path::Path,
        content: String,
        err: &serde_json::Error,
    ) -> Self {
        Error::ParseDiag(Box::new(aube_manifest::ParseError::from_json_err(
            path, content, err,
        )))
    }

    pub fn parse_yaml_err(
        path: &std::path::Path,
        content: String,
        err: &yaml_serde::Error,
    ) -> Self {
        Error::ParseDiag(Box::new(aube_manifest::ParseError::from_yaml_err(
            path, content, err,
        )))
    }
}

#[cfg(test)]
mod parse_diag_tests {
    use super::*;
    use crate::{LocalSource, LockedPackage};
    use std::path::Path;

    /// Trailing `,` in an otherwise fine JSON lockfile — confirm the
    /// helper attaches a `NamedSource` pointed at the lockfile path and
    /// the span stays in bounds so miette can render a pointer.
    #[test]
    fn parse_json_attaches_span_for_bad_input() {
        let path = Path::new("package-lock.json");
        let content = r#"{"name":"x","#.to_string();
        let Err(Error::ParseDiag(pe)) = parse_json::<serde_json::Value>(path, &content) else {
            panic!("parse_json must produce ParseDiag on malformed input");
        };
        let offset: usize = pe.span.offset();
        let len: usize = pe.span.len();
        assert!(offset + len <= content.len());
        assert_eq!(pe.path, path);
    }

    #[test]
    fn validate_resolution_shapes_rejects_local_source_with_registry_dep_path() {
        let mut graph = LockfileGraph::default();
        graph.packages.insert(
            "left-pad@1.3.0".to_string(),
            LockedPackage {
                name: "left-pad".to_string(),
                version: "1.3.0".to_string(),
                dep_path: "left-pad@1.3.0".to_string(),
                local_source: Some(LocalSource::Directory("vendor/left-pad".into())),
                ..Default::default()
            },
        );

        let err = validate_resolution_shapes(Path::new("pnpm-lock.yaml"), &graph).unwrap_err();
        assert!(matches!(
            err,
            Error::ResolutionShapeMismatch(_, dep_path, "file")
                if dep_path == "left-pad@1.3.0"
        ));
    }

    #[test]
    fn validate_resolution_shapes_rejects_peer_suffixed_registry_dep_path() {
        let mut graph = LockfileGraph::default();
        graph.packages.insert(
            "plugin@1.0.0(react@19.0.0)".to_string(),
            LockedPackage {
                name: "plugin".to_string(),
                version: "1.0.0".to_string(),
                dep_path: "plugin@1.0.0(react@19.0.0)".to_string(),
                local_source: Some(LocalSource::RemoteTarball(crate::RemoteTarballSource {
                    url: "https://example.com/plugin.tgz".to_string(),
                    integrity: "sha512-test".to_string(),
                    git_hosted: false,
                })),
                ..Default::default()
            },
        );

        let err = validate_resolution_shapes(Path::new("pnpm-lock.yaml"), &graph).unwrap_err();
        assert!(matches!(
            err,
            Error::ResolutionShapeMismatch(_, dep_path, "url")
                if dep_path == "plugin@1.0.0(react@19.0.0)"
        ));
    }

    #[test]
    fn validate_resolution_shapes_allows_local_source_dep_path() {
        let source = LocalSource::Directory("vendor/left-pad".into());
        let dep_path = source.dep_path("left-pad");
        let mut graph = LockfileGraph::default();
        graph.packages.insert(
            dep_path.clone(),
            LockedPackage {
                name: "left-pad".to_string(),
                version: "1.3.0".to_string(),
                dep_path,
                local_source: Some(source),
                ..Default::default()
            },
        );

        validate_resolution_shapes(Path::new("pnpm-lock.yaml"), &graph).unwrap();
    }

    /// Whatever the reader, no registry is asked for a version that is an address.
    #[test]
    fn validate_resolution_shapes_rejects_a_registry_package_with_an_address_for_a_version() {
        let check = |version: &str, tarball_url: Option<&str>| {
            let dep_path = format!("dep@{version}");
            let mut graph = LockfileGraph::default();
            graph.packages.insert(
                dep_path.clone(),
                LockedPackage {
                    name: "dep".to_string(),
                    version: version.to_string(),
                    dep_path,
                    tarball_url: tarball_url.map(str::to_string),
                    ..Default::default()
                },
            );
            validate_resolution_shapes(Path::new("package-lock.json"), &graph)
        };

        for (version, source) in [
            ("git+https://git.example.com/dep.git#4c1f3e2", "git+https"),
            ("https://files.example.com/dep.tgz", "https"),
            ("file:dep.tgz", "file"),
            ("npm:other@1.0.0", "npm"),
        ] {
            let err = check(version, None).unwrap_err();
            assert!(
                matches!(&err, Error::UnsupportedSource { key, protocol, .. }
                    if *key == format!("dep@{version}") && protocol == source),
                "{version}: {err}"
            );
        }
        check("1.0.0-beta.1+build", None).unwrap();
        // The archive has an address of its own, so nothing is made of the version.
        check(
            "npm:other@1.0.0",
            Some("https://registry.npmjs.org/other/-/other-1.0.0.tgz"),
        )
        .unwrap();
    }

    /// Same story for YAML — yaml_serde reports a `Location` with a
    /// byte index directly, so no line/col conversion is exercised
    /// here. Both production sites (`pnpm.rs`, `yarn.rs`) call
    /// `Error::parse_yaml_err` directly (one iterates multiple YAML
    /// documents, the other has only borrowed content), so that's the
    /// entry point this test locks down.
    #[test]
    fn parse_yaml_err_attaches_span_for_bad_input() {
        let path = Path::new("yarn.lock");
        let content = "packages:\n\t- pkg\n".to_string();
        let yaml_err: yaml_serde::Error = yaml_serde::from_str::<yaml_serde::Value>(&content)
            .expect_err("tab-indented YAML must fail");
        let Error::ParseDiag(pe) = Error::parse_yaml_err(path, content.clone(), &yaml_err) else {
            panic!("parse_yaml_err must produce ParseDiag");
        };
        let offset: usize = pe.span.offset();
        let len: usize = pe.span.len();
        assert!(offset + len <= content.len());
        assert_eq!(pe.path, path);
    }
}

#[cfg(test)]
mod filename_tests {
    use super::*;

    #[test]
    fn defaults_to_plain_lockfile_when_setting_absent() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(aube_lock_filename(dir.path()), "aube-lock.yaml");
        assert_eq!(pnpm_lock_filename(dir.path()), "pnpm-lock.yaml");
    }

    #[test]
    fn defaults_to_plain_lockfile_when_setting_explicit_false() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("pnpm-workspace.yaml"),
            "gitBranchLockfile: false\n",
        )
        .unwrap();
        assert_eq!(aube_lock_filename(dir.path()), "aube-lock.yaml");
    }

    #[test]
    fn uses_branch_filename_when_enabled_inside_git_repo() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("pnpm-workspace.yaml"),
            "gitBranchLockfile: true\n",
        )
        .unwrap();
        // git init + checkout a branch with a `/` so we exercise the
        // pnpm-style `!` encoding.
        let run = |args: &[&str]| {
            std::process::Command::new("git")
                .args(["-C"])
                .arg(dir.path())
                .args(args)
                .output()
                .unwrap()
        };
        if run(&["init", "-q"]).status.success() {
            run(&["checkout", "-q", "-b", "feature/x"]);
            assert_eq!(aube_lock_filename(dir.path()), "aube-lock.feature!x.yaml");
            assert_eq!(pnpm_lock_filename(dir.path()), "pnpm-lock.feature!x.yaml");
        }
    }
}
