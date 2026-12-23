use aube_lockfile::dep_path_filename::dep_path_to_filename;
use miette::{Context, IntoDiagnostic, miette};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

pub(crate) type PkgJsonCache = BTreeMap<String, Option<serde_json::Value>>;

/// Per-install cache of workspace-package `package.json` reads. Keyed
/// by the workspace dir on disk so a popular tooling package consumed
/// by many importers gets read and parsed once, not once per consumer.
pub(crate) type WsPkgJsonCache = BTreeMap<PathBuf, Option<serde_json::Value>>;

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum ManagedBinEntry {
    File(Vec<u8>),
    Symlink(PathBuf),
    Other,
}

/// Exact shim files created during the pre-lifecycle linking pass, keyed by
/// their `.bin` directory and command name. Snapshots distinguish unchanged
/// Aube output from lifecycle-produced replacements on every platform.
#[derive(Debug, Default)]
pub(crate) struct ManagedBinLinks {
    entries: BTreeMap<PathBuf, BTreeMap<String, BTreeMap<PathBuf, ManagedBinEntry>>>,
    seen: BTreeMap<PathBuf, BTreeSet<String>>,
    /// Every name a pass of this install claimed in each `.bin` dir, whether
    /// it wrote the shim or left a preserved one in place. The importer
    /// self-bin passes read it: a dependency's bin keeps its name.
    taken: BTreeMap<PathBuf, BTreeSet<String>>,
    capture: bool,
}

impl ManagedBinLinks {
    pub(crate) fn capturing() -> Self {
        Self {
            capture: true,
            ..Default::default()
        }
    }

    fn is_taken(&self, bin_dir: &Path, name: &str) -> bool {
        self.taken
            .get(&aube_util::path::normalize_lexical(bin_dir))
            .is_some_and(|names| names.contains(name))
    }

    /// Whether this install linked `name` in `bin_dir`, in any letter case: the
    /// names `Tool` and `tool` are one file on macOS and Windows.
    pub(super) fn claims(&self, bin_dir: &Path, name: &str) -> bool {
        self.taken
            .get(&aube_util::path::normalize_lexical(bin_dir))
            .is_some_and(|names| names.iter().any(|taken| taken.eq_ignore_ascii_case(name)))
    }
}
pub(crate) type PreservedBinLinks = BTreeMap<PathBuf, BTreeSet<String>>;

pub(crate) struct LinkDepBinsInput<'a> {
    pub(crate) aube_dir: &'a Path,
    pub(crate) graph: &'a aube_lockfile::LockfileGraph,
    pub(crate) virtual_store_dir_max_length: usize,
    pub(crate) placements: Option<&'a aube_linker::HoistedPlacements>,
    pub(crate) shim_opts: aube_linker::BinShimOptions<'a>,
    pub(crate) cache: &'a mut PkgJsonCache,
    pub(crate) managed: &'a mut ManagedBinLinks,
    pub(crate) preserved: Option<&'a PreservedBinLinks>,
}

pub(super) struct LinkAllBinsInput<'a> {
    pub(super) project_dir: &'a Path,
    pub(super) settings_ctx: &'a aube_settings::ResolveCtx<'a>,
    pub(super) modules_dir_name: &'a str,
    pub(super) aube_dir: &'a Path,
    pub(super) graph: &'a aube_lockfile::LockfileGraph,
    pub(super) virtual_store_dir_max_length: usize,
    pub(super) placements: Option<&'a aube_linker::HoistedPlacements>,
    pub(super) ws_dirs: &'a BTreeMap<String, PathBuf>,
    pub(super) manifests: &'a [(String, aube_manifest::PackageJson)],
    pub(super) manifest: &'a aube_manifest::PackageJson,
    pub(super) node_linker: aube_linker::NodeLinker,
    pub(super) has_workspace: bool,
    /// Layout-only pass (`--virtual-store-only`): no `.bin` is written at all.
    pub(super) virtual_store_only: bool,
    /// The three inputs to [`super::default_trust::dep_build_scripts_may_run`],
    /// which decides whether the per-dep `.bin` pass runs. Kept as inputs
    /// rather than a pre-folded boolean so the link side and the lifecycle
    /// side cannot drift: the `defaultTrust` floor can authorize a package's
    /// build with no explicit allow rule, and those scripts need their own
    /// deps' CLIs on PATH.
    pub(super) ignore_scripts: bool,
    pub(super) has_any_allow_rule: bool,
    pub(super) floor_may_allow_any: bool,
    pub(super) preserved: Option<&'a PreservedBinLinks>,
}

/// Compute the on-disk directory a dep's materialized package lives
/// in. Matches the path `aube-linker` writes under
/// `node_modules/.aube/<escaped dep_path>/node_modules/<name>`.
///
/// `virtual_store_dir_max_length` must match the value the linker
/// was built with (see `install::run` for the single source of
/// truth) — otherwise long `dep_path`s that trigger the
/// truncate-and-hash fallback inside `dep_path_to_filename` will
/// encode to a different filename than the one the linker wrote,
/// and this function will return a path that doesn't exist.
pub(crate) fn materialized_pkg_dir(
    aube_dir: &std::path::Path,
    dep_path: &str,
    name: &str,
    virtual_store_dir_max_length: usize,
    placements: Option<&aube_linker::HoistedPlacements>,
) -> std::path::PathBuf {
    // In hoisted mode the package was materialized directly into
    // `node_modules/<...>/<name>/` and its path is recorded in
    // `placements`. Fall back to the isolated `.aube/<dep_path>`
    // convention when either the mode is isolated (`placements` is
    // `None`) or the hoisted planner didn't place this specific
    // dep_path (e.g. filtered by `--prod` / `--no-optional`).
    // `aube_dir` is the resolved `virtualStoreDir` — the install
    // driver threads it in via `commands::resolve_virtual_store_dir`
    // so a custom override lands on the same path the linker wrote
    // to.
    if let Some(placements) = placements
        && let Some(p) = placements.package_dir(dep_path)
    {
        return p.to_path_buf();
    }
    aube_dir
        .join(dep_path_to_filename(dep_path, virtual_store_dir_max_length))
        .join("node_modules")
        .join(name)
}

/// Directory holding the dep's own `node_modules/` — i.e. the dir
/// that contains both `<name>` and its sibling symlinks. For scoped
/// packages (`@scope/name`) `package_dir` is two levels below that
/// `node_modules/`, so we strip the extra `@scope` hop. Used to
/// locate the per-dep `.bin/` for transitive lifecycle-script bins.
pub(crate) fn dep_modules_dir_for(package_dir: &std::path::Path, name: &str) -> std::path::PathBuf {
    if name.starts_with('@') {
        package_dir
            .parent()
            .and_then(std::path::Path::parent)
            .map(std::path::Path::to_path_buf)
            .unwrap_or_else(|| package_dir.to_path_buf())
    } else {
        package_dir
            .parent()
            .map(std::path::Path::to_path_buf)
            .unwrap_or_else(|| package_dir.to_path_buf())
    }
}

/// Read a dep's `package.json` from its materialized directory.
///
/// Earlier revisions of this file went through
/// `package_indices[dep_path]` and read
/// `stored.store_path.join("package.json")` from the CAS. That
/// stopped working once `fetch_packages_with_root` learned to skip
/// `load_index` for packages whose `.aube/<dep_path>` already exists
/// (the `AlreadyLinked` fast path) — the indices map is sparse on
/// warm installs, and every caller that reached for
/// `package_indices.get(..)?.get("package.json")` silently dropped
/// those deps via the `continue` or `?` on the missing key.
///
/// Read the hardlinked file at the materialized location instead:
/// same bytes, zero dependency on the sparse indices map, and
/// doesn't require a cache miss to surface when the virtual store is
/// intact.
///
/// Error policy: `Ok(None)` only when the file is legitimately
/// missing (e.g. a package that ships without a top-level
/// `package.json`, or hasn't been materialized yet). Every other
/// `std::io::Error` — permission denied, short reads, disk errors —
/// bubbles up as `Err` so the user sees a real failure instead of a
/// silently dropped bin link. Parse errors likewise propagate.
fn read_materialized_pkg_json(
    aube_dir: &std::path::Path,
    dep_path: &str,
    name: &str,
    virtual_store_dir_max_length: usize,
    placements: Option<&aube_linker::HoistedPlacements>,
) -> miette::Result<Option<serde_json::Value>> {
    let pkg_dir = materialized_pkg_dir(
        aube_dir,
        dep_path,
        name,
        virtual_store_dir_max_length,
        placements,
    );
    let pkg_json_path = pkg_dir.join("package.json");
    let content = match aube_util::package_json::read(&pkg_json_path) {
        Ok(s) => s,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => {
            return Err(miette!(
                "failed to read package.json for {name} at {}: {e}",
                pkg_json_path.display()
            ));
        }
    };
    let value = aube_manifest::parse_json::<serde_json::Value>(&pkg_json_path, content)
        .map_err(miette::Report::new)
        .wrap_err_with(|| format!("failed to parse package.json for {name}"))?;
    Ok(Some(value))
}

#[allow(clippy::too_many_arguments)]
fn read_materialized_pkg_json_cached<'a>(
    cache: &'a mut PkgJsonCache,
    aube_dir: &std::path::Path,
    dep_path: &str,
    name: &str,
    virtual_store_dir_max_length: usize,
    placements: Option<&aube_linker::HoistedPlacements>,
) -> miette::Result<Option<&'a serde_json::Value>> {
    if !cache.contains_key(dep_path) {
        let value = read_materialized_pkg_json(
            aube_dir,
            dep_path,
            name,
            virtual_store_dir_max_length,
            placements,
        )?;
        cache.insert(dep_path.to_string(), value);
    }
    Ok(cache.get(dep_path).and_then(Option::as_ref))
}

/// Who gets a bin name when several dependencies of one `.bin` declare it. The
/// choice is made per name, before anything is written; a write order could not
/// make it, because two packages can each deserve a different name they share.
///
/// The order, strongest first:
///
/// 1. `pkg_owns_bin`, as pnpm's `compareCommandsInConflict`.
/// 2. A dependency installed under its own package name beats one that is not
///    (`"ts5": "npm:typescript@5"`). **This tier is nub's, not pnpm's.** pnpm goes
///    straight to the tie-breaks below, so `typescript@5` beside
///    `ts7: npm:typescript@7` runs 7 when a script says `tsc`. The alias is there
///    so that code can import a second copy; it should not change which compiler
///    the project's plain `typescript` dependency answers to.
/// 3. The greater package name, then the greater version, as pnpm.
#[derive(Clone)]
struct BinProvider {
    pkg_name: String,
    version: Option<node_semver::Version>,
    aliased: bool,
}

impl BinProvider {
    fn new(install_name: &str, pkg_json: &serde_json::Value) -> Self {
        let declared_name = pkg_json.get("name").and_then(|name| name.as_str());
        Self {
            pkg_name: declared_name.unwrap_or(install_name).to_string(),
            version: pkg_json
                .get("version")
                .and_then(|version| version.as_str())
                .and_then(|version| node_semver::Version::parse(version).ok()),
            aliased: declared_name.is_some_and(|name| name != install_name),
        }
    }

    fn compare_for_bin(&self, other: &Self, bin_name: &str) -> std::cmp::Ordering {
        pkg_owns_bin(bin_name, &self.pkg_name)
            .cmp(&pkg_owns_bin(bin_name, &other.pkg_name))
            .then_with(|| other.aliased.cmp(&self.aliased))
            .then_with(|| aube_util::pkg::locale_compare(&self.pkg_name, &other.pkg_name))
            .then_with(|| self.version.cmp(&other.version))
    }
}

/// pnpm's `pkgOwnsBin`: a package named `X` owns the `X` bin, plus the names in
/// its `BIN_OWNER_OVERRIDES`, for tools shipped inside a differently named package.
fn pkg_owns_bin(bin_name: &str, pkg_name: &str) -> bool {
    bin_name == pkg_name
        || match bin_name {
            "npx" => pkg_name == "npm",
            "pnpm" => pkg_name == "@pnpm/exe",
            "pn" | "pnpx" | "pnx" => matches!(pkg_name, "pnpm" | "@pnpm/exe"),
            _ => false,
        }
}

/// The winner of every bin name offered for one `.bin` directory.
#[derive(Default)]
struct BinClaims(BTreeMap<String, (PathBuf, BinProvider)>);

impl BinClaims {
    fn offer(&mut self, bin_name: String, target: PathBuf, provider: &BinProvider) {
        match self.0.entry(bin_name) {
            std::collections::btree_map::Entry::Vacant(slot) => {
                slot.insert((target, provider.clone()));
            }
            std::collections::btree_map::Entry::Occupied(mut slot) => {
                let bin_name = slot.key().clone();
                let (_, current) = slot.get();
                if provider.compare_for_bin(current, &bin_name).is_gt() {
                    tracing::debug!(
                        "bin {bin_name}: {} takes it from {}",
                        provider.pkg_name,
                        current.pkg_name
                    );
                    slot.insert((target, provider.clone()));
                }
            }
        }
    }

    /// Offer every bin one package declares.
    fn offer_pkg(
        &mut self,
        pkg_dir: &Path,
        install_name: &str,
        pkg_json: &serde_json::Value,
    ) -> miette::Result<()> {
        let provider = BinProvider::new(install_name, pkg_json);
        for (bin_name, target) in declared_bins(pkg_dir, Some(&provider.pkg_name), pkg_json)? {
            self.offer(bin_name, target, &provider);
        }
        Ok(())
    }

    fn link(
        self,
        bin_dir: &Path,
        shim_opts: aube_linker::BinShimOptions,
        managed: &mut ManagedBinLinks,
        preserved: Option<&PreservedBinLinks>,
    ) -> miette::Result<()> {
        for (bin_name, (target, _)) in self.0 {
            create_bin_link(bin_dir, &bin_name, &target, shim_opts, managed, preserved)?;
        }
        Ok(())
    }
}

/// Offer one materialized dep's bins.
fn claim_bins_for_dep(
    claims: &mut BinClaims,
    cache: &mut PkgJsonCache,
    aube_dir: &std::path::Path,
    dep_path: &str,
    name: &str,
    virtual_store_dir_max_length: usize,
    placements: Option<&aube_linker::HoistedPlacements>,
) -> miette::Result<()> {
    let pkg_dir = materialized_pkg_dir(
        aube_dir,
        dep_path,
        name,
        virtual_store_dir_max_length,
        placements,
    );
    let pkg_json = read_materialized_pkg_json_cached(
        cache,
        aube_dir,
        dep_path,
        name,
        virtual_store_dir_max_length,
        placements,
    )?;
    if let Some(pkg_json) = pkg_json {
        claims.offer_pkg(&pkg_dir, name, pkg_json)?;
    }
    Ok(())
}

/// Hoisted layout: shim every placed package's bins into the `.bin` of
/// the `node_modules/` it was hoisted into.
///
/// The isolated layout gets this for free — each package owns a private
/// `.aube/<dep_path>/node_modules/`, and `link_dep_bins` fills that
/// directory's `.bin`. Hoisted has no per-dep directory: transitives share
/// a `node_modules/` with everything else hoisted to that level, and the
/// only pass covering that directory handled the importer's *direct* deps.
/// A hoisted transitive's bins were therefore linked nowhere, and any
/// lifecycle script invoking one exited 127 (#570 — `bufferutil`'s
/// `install` script shells out to `node-gyp-build`).
///
/// Mirrors pnpm's hoisted layout, which runs `linkBins(modulesDir,
/// binsDir)` once per `node_modules/` in the tree and links the bins of
/// every package sitting directly inside it.
///
/// [`BinClaims`] settles a name two placements in one directory share. Between
/// this pass and the direct-dep and self-bin passes, ORDERING does: this one
/// runs first and their writes overwrite it (`create_bin_shim` unlinks first),
/// reproducing pnpm's `preferDirectCmds`, where a direct dep's bin beats a
/// hoisted transitive's.
#[allow(clippy::too_many_arguments)]
fn link_hoisted_placement_bins(
    aube_dir: &std::path::Path,
    graph: &aube_lockfile::LockfileGraph,
    virtual_store_dir_max_length: usize,
    placements: &aube_linker::HoistedPlacements,
    shim_opts: aube_linker::BinShimOptions,
    cache: &mut PkgJsonCache,
    managed: &mut ManagedBinLinks,
    preserved: Option<&PreservedBinLinks>,
) -> miette::Result<()> {
    let mut claims_by_dir: BTreeMap<PathBuf, BinClaims> = BTreeMap::new();
    for (dep_path, pkg_dir) in placements.iter() {
        let Some(pkg) = graph.get_package(dep_path) else {
            continue;
        };
        let pkg_json = read_materialized_pkg_json_cached(
            cache,
            aube_dir,
            dep_path,
            &pkg.name,
            virtual_store_dir_max_length,
            Some(placements),
        )?;
        // A package whose name conflicts with a shallower version is placed
        // once per site, and each site's shims point at its own copy.
        if let Some(pkg_json) = pkg_json {
            let bin_dir = dep_modules_dir_for(pkg_dir, &pkg.name).join(".bin");
            let claims = claims_by_dir.entry(bin_dir).or_default();
            claims.offer_pkg(pkg_dir, &pkg.name, pkg_json)?;
        }
    }
    for (bin_dir, claims) in claims_by_dir {
        claims.link(&bin_dir, shim_opts, managed, preserved)?;
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub(super) fn link_bins(
    project_dir: &std::path::Path,
    modules_dir_name: &str,
    aube_dir: &std::path::Path,
    graph: &aube_lockfile::LockfileGraph,
    virtual_store_dir_max_length: usize,
    placements: Option<&aube_linker::HoistedPlacements>,
    shim_opts: aube_linker::BinShimOptions,
    cache: &mut PkgJsonCache,
    ws_dirs: Option<&BTreeMap<String, PathBuf>>,
    ws_cache: &mut WsPkgJsonCache,
    managed: &mut ManagedBinLinks,
    preserved: Option<&PreservedBinLinks>,
) -> miette::Result<()> {
    let bin_dir = project_dir.join(modules_dir_name).join(".bin");
    link_importer_dep_bins(
        project_dir,
        &bin_dir,
        graph.root_deps(),
        aube_dir,
        graph,
        virtual_store_dir_max_length,
        placements,
        shim_opts,
        cache,
        ws_dirs,
        ws_cache,
        managed,
        preserved,
    )
}

/// Link the bins of one importer's direct deps into its `.bin`, for the root
/// importer and each workspace member alike.
#[allow(clippy::too_many_arguments)]
fn link_importer_dep_bins(
    project_dir: &std::path::Path,
    bin_dir: &std::path::Path,
    deps: &[aube_lockfile::DirectDep],
    aube_dir: &std::path::Path,
    graph: &aube_lockfile::LockfileGraph,
    virtual_store_dir_max_length: usize,
    placements: Option<&aube_linker::HoistedPlacements>,
    shim_opts: aube_linker::BinShimOptions,
    cache: &mut PkgJsonCache,
    ws_dirs: Option<&BTreeMap<String, PathBuf>>,
    ws_cache: &mut WsPkgJsonCache,
    managed: &mut ManagedBinLinks,
    preserved: Option<&PreservedBinLinks>,
) -> miette::Result<()> {
    std::fs::create_dir_all(bin_dir).into_diagnostic()?;

    let mut claims = BinClaims::default();
    for dep in deps {
        // As in the linker, a dependency that shares a project's name is that
        // project only while the graph has no package for it.
        let sibling = || {
            let dir = ws_dirs?.get(&dep.name)?;
            (!graph.packages.contains_key(&dep.dep_path)).then(|| dir.clone())
        };
        if let Some(dir) = symlinked_dep_dir(graph, &dep.dep_path, project_dir).or_else(sibling) {
            claim_bins_from_dir(&mut claims, ws_cache, &dir, &dep.name)?;
        } else {
            claim_bins_for_dep(
                &mut claims,
                cache,
                aube_dir,
                &dep.dep_path,
                &dep.name,
                virtual_store_dir_max_length,
                placements,
            )?;
        }
    }
    claims.link(bin_dir, shim_opts, managed, preserved)
}

/// Offer the bins declared by a dep that lives at a directory on disk rather
/// than in the virtual store — a `workspace:` sibling, or a `link:` /
/// `portal:` target. The linker symlinks all of these straight into the
/// importer's `node_modules/` and never materializes a
/// `.aube/<dep_path>/`, so `claim_bins_for_dep` looks up a path that does
/// not exist and silently shims nothing. Read the package's own
/// `package.json` from `pkg_dir` instead and offer each bin entry, which
/// is what pnpm does for every one of these kinds.
///
/// A directory that a build has yet to make (`publishConfig.directory`) offers the
/// bins that its project names, at the place they will have in it, as in pnpm 11.
///
/// `cache` deduplicates the read+parse across importers — without it,
/// a popular tooling package consumed by N workspace members gets its
/// `package.json` read N times during a single install.
fn claim_bins_from_dir(
    claims: &mut BinClaims,
    cache: &mut WsPkgJsonCache,
    pkg_dir: &Path,
    name: &str,
) -> miette::Result<()> {
    if let Some(pkg_json) = read_linked_pkg_json(cache, pkg_dir, name)? {
        return claims.offer_pkg(pkg_dir, name, &pkg_json);
    }
    let Some(project_dir) = project_published_from(pkg_dir) else {
        return Ok(());
    };
    let Some(pkg_json) = read_linked_pkg_json(cache, &project_dir, name)? else {
        return Ok(());
    };
    let provider = BinProvider::new(name, &pkg_json);
    let bins = declared_bins(&project_dir, Some(&provider.pkg_name), &pkg_json)?;
    for (bin_name, target) in bins {
        // The project may name `dist/cli.js`, which is `cli.js` in its `dist`.
        let target = match target.strip_prefix(&project_dir) {
            Ok(rel) if !target.starts_with(pkg_dir) => pkg_dir.join(rel),
            _ => target,
        };
        claims.offer(bin_name, target, &provider);
    }
    Ok(())
}

fn read_linked_pkg_json(
    cache: &mut WsPkgJsonCache,
    pkg_dir: &Path,
    name: &str,
) -> miette::Result<Option<serde_json::Value>> {
    if let Some(cached) = cache.get(pkg_dir) {
        return Ok(cached.clone());
    }
    let pkg_json_path = pkg_dir.join("package.json");
    let parsed = match aube_util::package_json::read(&pkg_json_path) {
        Ok(content) => Some(
            aube_manifest::parse_json::<serde_json::Value>(&pkg_json_path, content)
                .map_err(miette::Report::new)
                .wrap_err_with(|| format!("failed to parse package.json for local dep {name}"))?,
        ),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => {
            return Err(miette!(
                "failed to read package.json for local dep {name} at {}: {e}",
                pkg_json_path.display()
            ));
        }
    };
    cache.insert(pkg_dir.to_path_buf(), parsed.clone());
    Ok(parsed)
}

/// The project whose `publishConfig.directory` is `dir`.
pub(crate) fn project_published_from(dir: &Path) -> Option<PathBuf> {
    let dir = aube_util::path::normalize_lexical(dir);
    dir.ancestors().skip(1).find_map(|project| {
        let manifest = aube_manifest::PackageJson::from_path(&project.join("package.json")).ok()?;
        let published = project.join(manifest.publish_directory()?);
        (aube_util::path::normalize_lexical(&published) == dir).then(|| project.to_path_buf())
    })
}

/// The directories that projects link to and that have no `package.json`: as a
/// rule another project's output, before its build. Only that build says for sure
/// which bins they have.
pub(crate) fn unbuilt_links(
    root_dir: &Path,
    graph: &aube_lockfile::LockfileGraph,
) -> BTreeSet<PathBuf> {
    let links = graph.importers.values().flatten().filter_map(|dep| {
        match graph.packages.get(&dep.dep_path)?.local_source.as_ref()? {
            aube_lockfile::LocalSource::Link(dir) => Some(dir),
            _ => None,
        }
    });
    links
        .filter(|dir| !is_built(root_dir, dir))
        .cloned()
        .collect()
}

pub(crate) fn is_built(root_dir: &Path, link: &Path) -> bool {
    root_dir.join(link).join("package.json").exists()
}

/// On-disk root of a dep the linker SYMLINKED rather than materialized
/// into the virtual store, i.e. `link:` and `portal:`. `file:<dir>` is
/// deliberately absent: that kind is hardlink-copied into
/// `.aube/<dep_path>/`, so `materialized_pkg_dir` already finds it and
/// its bins work today.
///
/// Paths on `LocalSource` are stored relative to the project root.
fn symlinked_dep_dir(
    graph: &aube_lockfile::LockfileGraph,
    dep_path: &str,
    root_dir: &Path,
) -> Option<PathBuf> {
    match graph.packages.get(dep_path)?.local_source.as_ref()? {
        aube_lockfile::LocalSource::Link(p) | aube_lockfile::LocalSource::Portal(p) => {
            Some(root_dir.join(p))
        }
        _ => None,
    }
}

/// Gate + run the per-dep `.bin` linking pass.
///
/// The link site in `run_link_phase` and the lifecycle site in
/// `run_finalize_phase` MUST agree on whether dep build scripts may run:
/// the link side shims each dep's children into its `.bin`, the lifecycle
/// side runs the dep's scripts with that `.bin` on PATH. The shared
/// [`super::default_trust::dep_build_scripts_may_run`] predicate is the
/// single source of truth — keeping the *gate decision itself* in this
/// function (rather than open-coded at the `run_link_phase` call site)
/// is what makes it directly testable against a real fixture graph: a
/// trust-floor-only install (`floor_may_allow_any && !has_any_allow_rule`)
/// must still link the bins, because the scripts run on the floor and
/// need their own deps' CLIs (e.g. lmdb's
/// `node-gyp-build-optional-packages`) on PATH.
#[allow(clippy::too_many_arguments)]
pub(crate) fn maybe_link_dep_bins(
    ignore_scripts: bool,
    has_any_allow_rule: bool,
    floor_may_allow_any: bool,
    aube_dir: &std::path::Path,
    graph: &aube_lockfile::LockfileGraph,
    virtual_store_dir_max_length: usize,
    placements: Option<&aube_linker::HoistedPlacements>,
    shim_opts: aube_linker::BinShimOptions,
    cache: &mut PkgJsonCache,
    managed: &mut ManagedBinLinks,
    preserved: Option<&PreservedBinLinks>,
) -> miette::Result<()> {
    if !super::default_trust::dep_build_scripts_may_run(
        ignore_scripts,
        has_any_allow_rule,
        floor_may_allow_any,
    ) {
        return Ok(());
    }
    link_dep_bins(LinkDepBinsInput {
        aube_dir,
        graph,
        virtual_store_dir_max_length,
        placements,
        shim_opts,
        cache,
        managed,
        preserved,
    })
}

/// Write per-dep `.bin/` directories holding shims for each package's
/// *own* declared dependencies. Mirrors pnpm's post-link pass that
/// populates `node_modules/.pnpm/<dep_path>/node_modules/.bin/`.
///
/// Without this, a dep's lifecycle script (e.g. `unrs-resolver`'s
/// postinstall that calls `prebuild-install`) can't find transitive
/// binaries on PATH — the project-level `node_modules/.bin` only holds
/// shims for the root's *direct* deps. `run_dep_hook` walks the enclosing
/// `.bin` chain closest-first, so the dep's own transitive bins win.
///
/// Each target goes through the link the linker put beside the package
/// (`../<child>/<bin>`), never up to the child's own entry. The directory can be
/// one that projects share, reached by a link whose name differs from the entry's,
/// so a path that leaves it means one place to Node, which resolves `..` in the
/// text, and another to the kernel. A dependency on another version of the package
/// itself is the exception: it has no such link.
///
/// Packages with bundled dependencies also get [`link_bundled_bins`], in either
/// layout.
///
/// The rest is isolated mode only. Under hoisted, `link_hoisted_placement_bins` already
/// puts every placed package's bins in the `.bin` beside it, which is where
/// Node resolves that copy from, and `run_dep_hook`'s chain walk reaches
/// every one of those directories. Running this pass under hoisted would
/// instead write a nested child's bins into the *enclosing* (often root)
/// `.bin` — a shared directory whose contents are decided by pass order
/// inside `link_all_bins`, which standalone callers like `rebuild` do not
/// reproduce. Skipping keeps that directory owned by the ordered passes.
pub(crate) fn link_dep_bins(input: LinkDepBinsInput<'_>) -> miette::Result<()> {
    let LinkDepBinsInput {
        aube_dir,
        graph,
        virtual_store_dir_max_length,
        placements,
        shim_opts,
        cache,
        managed,
        preserved,
    } = input;
    for (dep_path, pkg) in &graph.packages {
        // Ask the package, since not every lockfile records what it bundles.
        let pkg_json = read_materialized_pkg_json_cached(
            cache,
            aube_dir,
            dep_path,
            &pkg.name,
            virtual_store_dir_max_length,
            placements,
        )?;
        let bundles = |key| pkg_json.is_some_and(|pkg_json| pkg_json.get(key).is_some());
        if !bundles("bundledDependencies") && !bundles("bundleDependencies") {
            continue;
        }
        let isolated_dir;
        let pkg_dirs = match placements {
            Some(placements) => placements.all_package_dirs(dep_path),
            None => {
                isolated_dir = [materialized_pkg_dir(
                    aube_dir,
                    dep_path,
                    &pkg.name,
                    virtual_store_dir_max_length,
                    None,
                )];
                &isolated_dir[..]
            }
        };
        for pkg_dir in pkg_dirs {
            link_bundled_bins(pkg_dir, shim_opts, managed, preserved)?;
        }
    }
    if placements.is_some() {
        // Hoisted — skip. See function doc.
        return Ok(());
    }
    for (dep_path, pkg) in &graph.packages {
        if pkg.dependencies.is_empty() {
            continue;
        }
        let pkg_dir = materialized_pkg_dir(
            aube_dir,
            dep_path,
            &pkg.name,
            virtual_store_dir_max_length,
            placements,
        );
        if !pkg_dir.exists() {
            // Filtered by optional / platform guards, or a staging
            // hiccup. Skipping avoids blowing up the whole install on
            // a dep that was never materialized.
            continue;
        }
        let dep_modules_dir = dep_modules_dir_for(&pkg_dir, &pkg.name);
        let bin_dir = dep_modules_dir.join(".bin");
        // Don't `create_dir_all(&bin_dir)` here — most deps have
        // no child that ships a `bin`, and an eager mkdir would leave
        // empty `.bin/` directories everywhere. `create_bin_link`
        // materializes the parent the first time a shim actually
        // lands, so deps whose children contribute zero shims stay
        // empty on disk.

        let mut claims = BinClaims::default();
        for (child_name, child_version) in &pkg.dependencies {
            // Resolve the edge to its graph key across reader conventions —
            // in lockstep with the linker (a raw `name@tail` doubled yarn's
            // full-dep_path values, so a yarn transitive dep's bins never got
            // linked). `None` = not a real graph node; skip.
            let Some(child_dep_path) =
                aube_lockfile::resolve_dep_edge(child_name, child_version, |k| {
                    graph.packages.contains_key(k)
                })
            else {
                continue;
            };
            // Mirror the linker's self-ref guard from `materialize_into`: a
            // package that depends on its own dep_path is a graph artefact.
            if child_dep_path == *dep_path && child_name == &pkg.name {
                continue;
            }
            // A package that depends on another version of itself has its own files at
            // that name, so only the child's entry has the child's commands.
            let child_dir = if child_name == &pkg.name {
                materialized_pkg_dir(
                    aube_dir,
                    &child_dep_path,
                    child_name,
                    virtual_store_dir_max_length,
                    placements,
                )
            } else {
                dep_modules_dir.join(child_name)
            };
            // `None` for a sibling that was filtered (optional on another platform).
            let child_json = read_materialized_pkg_json_cached(
                cache,
                aube_dir,
                &child_dep_path,
                child_name,
                virtual_store_dir_max_length,
                placements,
            )?;
            if let Some(child_json) = child_json {
                claims.offer_pkg(&child_dir, child_name, child_json)?;
            }
        }
        claims.link(&bin_dir, shim_opts, managed, preserved)?;
    }
    Ok(())
}

/// Link every bin surface exposed by an install.
///
/// This runs before dependency lifecycle scripts so builds can invoke their
/// dependencies, then again after approved builds. The second pass refreshes
/// packages whose lifecycle replaces a bin target.
pub(super) fn link_all_bins(input: LinkAllBinsInput<'_>) -> miette::Result<ManagedBinLinks> {
    let LinkAllBinsInput {
        project_dir,
        settings_ctx,
        modules_dir_name,
        aube_dir,
        graph,
        virtual_store_dir_max_length,
        placements,
        ws_dirs,
        manifests,
        manifest,
        node_linker,
        has_workspace,
        virtual_store_only,
        ignore_scripts,
        has_any_allow_rule,
        floor_may_allow_any,
        preserved,
    } = input;

    if virtual_store_only {
        return Ok(ManagedBinLinks::default());
    }
    let extend_node_path = aube_settings::resolved::extend_node_path(settings_ctx);
    let isolated = !matches!(node_linker, aube_linker::NodeLinker::Hoisted);
    let prefer_symlinked_executables =
        aube_settings::resolved::prefer_symlinked_executables(settings_ctx)
            .or(isolated.then_some(false));
    let hidden_modules_dir = aube_dir.join("node_modules");
    let shim_opts = aube_linker::BinShimOptions {
        extend_node_path,
        prefer_symlinked_executables,
        hidden_modules_dir: isolated.then_some(hidden_modules_dir.as_path()),
    };

    let mut pkg_json_cache = PkgJsonCache::new();
    let mut ws_pkg_json_cache = WsPkgJsonCache::new();
    let mut managed = if super::default_trust::dep_build_scripts_may_run(
        ignore_scripts,
        has_any_allow_rule,
        floor_may_allow_any,
    ) {
        ManagedBinLinks::capturing()
    } else {
        ManagedBinLinks::default()
    };
    let ws_dirs_for_bins = has_workspace.then_some(ws_dirs);
    // Writers into a SHARED `.bin` run lowest-precedence first, because every
    // later pass overwrites a same-named shim (`create_bin_shim` unlinks
    // before it writes). Within a pass `BinClaims` picks the winner; between
    // passes the order below does, for the hoisted layout:
    //   hoisted placements < direct deps.
    // The importer's own bins come last and never overwrite: they fill only
    // the names no dependency claimed (`link_importer_own_bins`).
    // `link_dep_bins` is deliberately NOT part of this sequence — it is
    // isolated-only, and its per-dep targets are disjoint from every `.bin`
    // written here, so it stays at the end.
    if let Some(placements) = placements {
        link_hoisted_placement_bins(
            aube_dir,
            graph,
            virtual_store_dir_max_length,
            placements,
            shim_opts,
            &mut pkg_json_cache,
            &mut managed,
            preserved,
        )?;
    }
    link_bins(
        project_dir,
        modules_dir_name,
        aube_dir,
        graph,
        virtual_store_dir_max_length,
        placements,
        shim_opts,
        &mut pkg_json_cache,
        ws_dirs_for_bins,
        &mut ws_pkg_json_cache,
        &mut managed,
        preserved,
    )?;

    // The root's own bins, under the names no dependency took. A dependency
    // wins a same-named entry: a package that builds itself with its own
    // released version (rollup's `prepare` runs the devDependency `rollup`)
    // must not be handed its own unbuilt `dist/bin` instead — npm and pnpm
    // link no importer's own bins at all, so the dependency is what `.bin`
    // means to a script there. Force a wrapper because generated output may
    // not exist yet or be executable.
    if let Some(bin) = manifest.extra.get("bin") {
        let root_bin_dir = project_dir.join(modules_dir_name).join(".bin");
        let self_shim_opts = aube_linker::BinShimOptions {
            prefer_symlinked_executables: Some(false),
            ..shim_opts
        };
        link_importer_own_bins(
            &root_bin_dir,
            project_dir,
            manifest.name.as_deref(),
            bin,
            self_shim_opts,
            &mut managed,
            preserved,
        )?;
    }

    // Every importer, not only a member: an npm `file:` directory's own
    // scripts find its dependencies' bins here.
    for (importer_path, deps) in &graph.importers {
        if importer_path == "." || !aube_linker::is_physical_importer(importer_path) {
            continue;
        }
        let pkg_dir = super::workspace::importer_project_dir(project_dir, importer_path);
        let bin_dir = pkg_dir.join(modules_dir_name).join(".bin");
        link_importer_dep_bins(
            project_dir,
            &bin_dir,
            deps,
            aube_dir,
            graph,
            virtual_store_dir_max_length,
            placements,
            shim_opts,
            &mut pkg_json_cache,
            ws_dirs_for_bins,
            &mut ws_pkg_json_cache,
            &mut managed,
            preserved,
        )?;
        if let Some((_, member_manifest)) = manifests.iter().find(|(path, _)| path == importer_path)
            && let Some(bin) = member_manifest.extra.get("bin")
        {
            let self_shim_opts = aube_linker::BinShimOptions {
                prefer_symlinked_executables: Some(false),
                ..shim_opts
            };
            link_importer_own_bins(
                &bin_dir,
                &pkg_dir,
                member_manifest.name.as_deref(),
                bin,
                self_shim_opts,
                &mut managed,
                preserved,
            )?;
        }
    }

    maybe_link_dep_bins(
        ignore_scripts,
        has_any_allow_rule,
        floor_may_allow_any,
        aube_dir,
        graph,
        virtual_store_dir_max_length,
        placements,
        shim_opts,
        &mut pkg_json_cache,
        &mut managed,
        preserved,
    )?;
    Ok(managed)
}

/// Remove only shims that still match entries created by the pre-build pass.
/// Lifecycle-produced files or retargeted symlinks are left untouched.
pub(crate) fn remove_managed_bin_links(
    managed: &ManagedBinLinks,
) -> miette::Result<PreservedBinLinks> {
    let mut preserved = PreservedBinLinks::new();
    for (bin_dir, entries) in &managed.entries {
        for (name, expected_files) in entries {
            let mut matching = Vec::new();
            let mut replaced = false;
            for (path, expected) in expected_files {
                match read_managed_bin_entry(path)? {
                    Some(current) if current == *expected => matching.push(path),
                    Some(_) | None => replaced = true,
                }
            }
            if replaced {
                preserved
                    .entry(bin_dir.clone())
                    .or_default()
                    .insert(name.clone());
            } else {
                // A command can be a family of launchers on Windows
                // (`name`, `name.cmd`, and `name.ps1`). If a lifecycle
                // script replaces any member, keep the unchanged siblings
                // too: the relink pass preserves the whole command, and
                // deleting only its matching members would make it
                // unavailable from some shells.
                for path in matching {
                    std::fs::remove_file(path).into_diagnostic()?;
                }
            }
        }
    }
    Ok(preserved)
}

/// Remove preserved command families that are no longer declared by the
/// post-lifecycle package manifests. Commands encountered by the relink pass
/// stay preserved, including any intentionally replaced or deleted launcher.
pub(crate) fn remove_unclaimed_preserved_bin_links(
    managed: &ManagedBinLinks,
    preserved: &PreservedBinLinks,
    relinked: &ManagedBinLinks,
) -> miette::Result<()> {
    for (bin_dir, names) in preserved {
        for name in names {
            if relinked
                .seen
                .get(bin_dir)
                .is_some_and(|seen| seen.contains(name))
            {
                continue;
            }
            let Some(expected_files) = managed
                .entries
                .get(bin_dir)
                .and_then(|entries| entries.get(name))
            else {
                continue;
            };
            for path in expected_files.keys() {
                match std::fs::symlink_metadata(path) {
                    Ok(metadata) if metadata.is_dir() && !metadata.file_type().is_symlink() => {
                        std::fs::remove_dir_all(path).into_diagnostic()?;
                    }
                    Ok(_) => std::fs::remove_file(path).into_diagnostic()?,
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                    Err(e) => return Err(e).into_diagnostic(),
                }
            }
        }
    }
    Ok(())
}

fn read_managed_bin_entry(path: &Path) -> miette::Result<Option<ManagedBinEntry>> {
    let metadata = match std::fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e).into_diagnostic(),
    };
    if metadata.file_type().is_symlink() {
        return std::fs::read_link(path)
            .map(ManagedBinEntry::Symlink)
            .map(Some)
            .into_diagnostic();
    }
    if metadata.is_file() {
        return std::fs::read(path)
            .map(ManagedBinEntry::File)
            .map(Some)
            .into_diagnostic();
    }
    Ok(Some(ManagedBinEntry::Other))
}

fn bin_link_paths(bin_dir: &Path, name: &str) -> Vec<PathBuf> {
    let link = bin_dir.join(name);
    #[cfg(windows)]
    return vec![
        link,
        bin_dir.join(format!("{name}.cmd")),
        bin_dir.join(format!("{name}.ps1")),
    ];
    #[cfg(not(windows))]
    vec![link]
}

/// Link the commands of the packages a dependency ships inside its own tarball
/// into that dependency's `node_modules/.bin`, as pnpm and npm do. They serve
/// the dependency's own scripts, so the project's `.bin` never holds them.
///
/// Every package in that directory counts, as in pnpm: a bundled package's own
/// dependencies sit beside it without being listed.
///
/// Projects can share this directory, and the build cache fingerprints it. So a
/// shim here says nothing about the project, which rules out the usual
/// `NODE_PATH`. Node finds the same packages by walking up.
fn link_bundled_bins(
    pkg_dir: &Path,
    shim_opts: aube_linker::BinShimOptions,
    managed: &mut ManagedBinLinks,
    preserved: Option<&PreservedBinLinks>,
) -> miette::Result<()> {
    let modules_dir = pkg_dir.join("node_modules");
    let mut claims = BinClaims::default();
    for (name, dir) in packages_in(&modules_dir) {
        let Ok(pkg_json) =
            aube_util::package_json::load::<serde_json::Value>(dir.join("package.json"))
        else {
            continue;
        };
        claims.offer_pkg(&dir, &name, &pkg_json)?;
    }
    let shim_opts = aube_linker::BinShimOptions {
        extend_node_path: false,
        hidden_modules_dir: None,
        ..shim_opts
    };
    claims.link(&modules_dir.join(".bin"), shim_opts, managed, preserved)
}

/// The name and path of every package directly inside a `node_modules`, or of
/// every command inside a `.bin`, which scopes its names the same way.
pub(crate) fn packages_in(modules_dir: &Path) -> Vec<(String, PathBuf)> {
    let entries = |dir: &Path| {
        let entries = std::fs::read_dir(dir).into_iter().flatten().flatten();
        entries.filter_map(|entry| Some((entry.file_name().into_string().ok()?, entry.path())))
    };
    let mut packages = Vec::new();
    for (name, dir) in entries(modules_dir) {
        if name.starts_with('@') {
            packages.extend(entries(&dir).map(|(child, dir)| (format!("{name}/{child}"), dir)));
        } else if !name.starts_with('.') {
            packages.push((name, dir));
        }
    }
    packages
}

/// Shim an importer's OWN `bin` field (the root, or a workspace member into
/// its own `.bin`): every name a dependency already
/// claimed in `bin_dir` during this install is skipped, so the importer's
/// entry — usually a build output that does not exist yet — never shadows
/// the tool its scripts mean to run.
fn link_importer_own_bins(
    bin_dir: &std::path::Path,
    pkg_dir: &std::path::Path,
    pkg_name: Option<&str>,
    bin: &serde_json::Value,
    shim_opts: aube_linker::BinShimOptions,
    managed: &mut ManagedBinLinks,
    preserved: Option<&PreservedBinLinks>,
) -> miette::Result<()> {
    for (bin_name, target) in bin_entries(pkg_dir, pkg_name, bin) {
        if managed.is_taken(bin_dir, &bin_name) {
            continue;
        }
        create_bin_link(bin_dir, &bin_name, &target, shim_opts, managed, preserved)?;
    }
    Ok(())
}

/// Every bin one package declares: `bin` when present, else `directories.bin`
/// as the fallback.
pub(super) fn declared_bins(
    pkg_dir: &Path,
    pkg_name: Option<&str>,
    pkg_json: &serde_json::Value,
) -> miette::Result<Vec<(String, PathBuf)>> {
    if let Some(bin) = pkg_json.get("bin") {
        Ok(bin_entries(pkg_dir, pkg_name, bin))
    } else if let Some(dir_bin) = pkg_json.get("directories").and_then(|d| d.get("bin")) {
        dir_bin_entries(pkg_dir, dir_bin)
    } else {
        Ok(Vec::new())
    }
}

/// The `(shim name, target path)` pairs a package.json `bin` field declares,
/// resolving relative targets against `pkg_dir`.
///
/// String-form `bin: "./x.js"` uses the basename of `pkg_name` as the
/// shim name (scope `@a/b` → `b`); the entry is silently skipped when
/// `pkg_name` is `None`. A dep's `pkg_name` is the name its own manifest
/// declares rather than the alias it was installed under, as in npm, pnpm
/// and bun: `"mk": "npm:mkdirp"` provides `mkdirp`. Object-form
/// `bin: { foo: "./f" }` uses each key as-is. Entries whose name or target
/// fail [`aube_linker::validate_bin_name`] /
/// [`aube_linker::validate_bin_target`] are dropped without error, matching
/// the pnpm/npm "silently ignore invalid bin" behavior.
fn bin_entries(
    pkg_dir: &std::path::Path,
    pkg_name: Option<&str>,
    bin: &serde_json::Value,
) -> Vec<(String, std::path::PathBuf)> {
    let mut entries = Vec::new();
    match bin {
        serde_json::Value::String(bin_path) => {
            let Some(name) = pkg_name else {
                return entries;
            };
            let bin_name = name.split('/').next_back().unwrap_or(name);
            if aube_linker::validate_bin_name(bin_name).is_ok()
                && aube_linker::validate_bin_target(bin_path).is_ok()
            {
                entries.push((bin_name.to_string(), pkg_dir.join(bin_path)));
            }
        }
        serde_json::Value::Object(bins) => {
            for (bin_name, path) in bins {
                if let Some(path_str) = path.as_str()
                    && aube_linker::validate_bin_name(bin_name).is_ok()
                    && aube_linker::validate_bin_target(path_str).is_ok()
                {
                    entries.push((bin_name.clone(), pkg_dir.join(path_str)));
                }
            }
        }
        _ => {}
    }
    entries
}

/// Fallback bin-linking for a package that declares no top-level
/// `bin` but DOES set `directories.bin`. Matches the dominant
/// reference PMs (npm 11, pnpm 10, yarn-classic, bun all link it;
/// only yarn-berry ignores it) and pnpm's exact rule in
/// `bins/resolver/src/index.ts`: when `bin` is absent and
/// `directories.bin` is present, every regular FILE under that
/// directory (recursive, files only, symlinks NOT followed) becomes a
/// bin named `basename(file)`.
///
/// `bin` always wins — this is invoked ONLY when `bin` is absent, so a
/// package shipping both is unaffected (npm errors on both anyway).
///
/// CONTAINMENT: `directories.bin` is a package-authored relative path,
/// so it is the attack surface. Two guards keep every shim inside the
/// package:
///
/// 1. the dir itself must canonicalize to a path inside `pkg_dir`
///    (rejects `../escape`, absolute, symlink-to-elsewhere) — pnpm's
///    `isSubdir(pkgPath, binDir)` check;
/// 2. each discovered file's basename is run through
///    [`aube_linker::validate_bin_name`], dropping anything unsafe,
///    same as the `bin`-field path.
///
/// The walk does not follow symlinks, so a symlinked subdir can't pull
/// the walk outside the tree.
fn dir_bin_entries(
    pkg_dir: &std::path::Path,
    directories_bin: &serde_json::Value,
) -> miette::Result<Vec<(String, std::path::PathBuf)>> {
    let Some(rel) = directories_bin.as_str() else {
        return Ok(Vec::new());
    };
    if rel.is_empty() {
        return Ok(Vec::new());
    }

    let bins_root = pkg_dir.join(rel);

    // Containment guard 1: the bin dir must resolve within the package
    // root. Canonicalize both sides so a `directories.bin` of `../x`,
    // an absolute path, or a symlink pointing elsewhere is rejected. If
    // the dir doesn't exist (`canonicalize` errors) there's nothing to
    // link — silently skip, matching pnpm's ENOENT-swallow in
    // `findFiles`.
    let (Ok(canon_root), Ok(canon_bins)) = (
        std::fs::canonicalize(pkg_dir),
        std::fs::canonicalize(&bins_root),
    ) else {
        return Ok(Vec::new());
    };
    // Reject both an escape (`../x`, absolute, symlink-elsewhere) AND
    // the package root itself: pnpm's `isSubdir(pkgPath, binDir)` is
    // false when the two are equal, so `directories.bin: "."` links
    // NOTHING rather than shimming every file in the package.
    if canon_bins == canon_root || !canon_bins.starts_with(&canon_root) {
        return Ok(Vec::new());
    }

    let mut files = Vec::new();
    collect_files_no_symlink_follow(&bins_root, &mut files)?;
    // Stable order so the result is deterministic regardless of
    // readdir order across platforms.
    files.sort();

    let mut entries = Vec::with_capacity(files.len());
    for file in files {
        let Some(file_name) = file.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        // Containment guard 2: drop any basename that isn't a safe bin
        // name (path separators, traversal, control chars, …). Same
        // gate the `bin`-field path applies.
        if aube_linker::validate_bin_name(file_name).is_err() {
            continue;
        }
        entries.push((file_name.to_string(), file.clone()));
    }
    Ok(entries)
}

/// Recursively collect regular files under `dir`, NOT following
/// symlinks (mirrors pnpm's `glob('**', { onlyFiles: true,
/// followSymbolicLinks: false })`). A symlinked subdirectory is left
/// unvisited, so the walk can never escape `dir`'s real subtree. A
/// symlinked file is skipped (it is not a regular file by
/// `is_file()` on the symlink's own metadata via `symlink_metadata`).
fn collect_files_no_symlink_follow(
    dir: &std::path::Path,
    out: &mut Vec<PathBuf>,
) -> miette::Result<()> {
    let entries = match std::fs::read_dir(dir) {
        Ok(e) => e,
        // The dir was guaranteed to exist by the canonicalize check in
        // the caller, but a concurrent removal could still race; treat
        // a vanished dir as empty rather than failing the install.
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => {
            return Err(miette!(
                "failed to read directories.bin dir {}: {e}",
                dir.display()
            ));
        }
    };
    for entry in entries {
        let entry = entry.into_diagnostic()?;
        let path = entry.path();
        // `symlink_metadata` does NOT follow the final component, so a
        // symlink is classified by its own type — a symlinked dir is
        // not a dir here (skipped, no recursion), a symlinked file is
        // not a regular file (skipped).
        let meta = match std::fs::symlink_metadata(&path) {
            Ok(m) => m,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => {
                return Err(miette!("failed to stat {}: {e}", path.display()));
            }
        };
        let ft = meta.file_type();
        if ft.is_dir() {
            collect_files_no_symlink_follow(&path, out)?;
        } else if ft.is_file() {
            out.push(path);
        }
        // symlinks (is_symlink) and other special files are skipped.
    }
    Ok(())
}

fn create_bin_link(
    bin_dir: &std::path::Path,
    name: &str,
    target: &std::path::Path,
    shim_opts: aube_linker::BinShimOptions,
    managed: &mut ManagedBinLinks,
    preserved: Option<&PreservedBinLinks>,
) -> miette::Result<()> {
    managed
        .taken
        .entry(aube_util::path::normalize_lexical(bin_dir))
        .or_default()
        .insert(name.to_string());
    if let Some(preserved) = preserved {
        managed
            .seen
            .entry(bin_dir.to_path_buf())
            .or_default()
            .insert(name.to_string());
        if preserved
            .get(bin_dir)
            .is_some_and(|names| names.contains(name))
        {
            return Ok(());
        }
    }
    // `link_dep_bins` skips eager `create_dir_all` on per-dep `.bin/`.
    // Deps whose children ship no bins stay empty on disk. First shim
    // write materializes the dir on demand.
    //
    // Windows `CreateDirectoryW` returns `ERROR_ALREADY_EXISTS` (os 183)
    // when the leaf sits behind a junction in the path, even when the
    // leaf is absent. The isolated layout's `.aube/<dep_path>` is a
    // junction into the global virtual store, so every `.bin/` under it
    // hits the quirk. Workaround: canonicalize the parent
    // (`crate::dirs::canonicalize` already strips the `\\?\` verbatim
    // prefix, which would otherwise trip CreateDirectoryW's own os-123
    // quirk, while keeping real `\\?\UNC\…` share paths intact), then
    // create everything down to `link_path.parent()` on that plain-drive
    // root. The leaf inode is shared with the surface side, so
    // `create_bin_shim` later writes through the surface path into the
    // same directory. Including the `link_path.parent()` here covers
    // scoped bin names (`@scope/foo`): we have to pre-create
    // `<bin_dir>/@scope/` on the canonical side too, because
    // `create_bin_shim`'s own `create_dir_all` would otherwise trip the
    // same quirk on the surface side and the shim's `@scope/foo.cmd`
    // write would fail with `NotFound`. No-op on Unix.
    //
    // Pass the *surface* `bin_dir` (not the canonicalized form) to
    // `create_bin_shim`: the shim's relative target is anchored on
    // `link_parent`, and the canonical form lives on a different
    // subtree (the GVS, e.g. `…\aube\virtual-store\…`) than the
    // surface invocation path (`…\.aube\<dep_path>\node_modules\.bin\`).
    // `pathdiff` would then find only `C:\Users\…\AppData\Local\` as a
    // common prefix and emit a long `..\..\..\…` traversal back down
    // through the surface tree, producing the duplicated install-root
    // path Node surfaces as `Cannot find module
    // '…\pnpm\global-aube\<hash>\pnpm\global-aube\<hash>\…'`
    // (Discussion #654).
    #[cfg(windows)]
    let mkdir_root_owned = bin_dir.parent().and_then(|parent| {
        let leaf = bin_dir.file_name()?;
        let canon = crate::dirs::canonicalize(parent).ok()?;
        Some(canon.join(leaf))
    });
    #[cfg(windows)]
    let mkdir_root: &std::path::Path = mkdir_root_owned.as_deref().unwrap_or(bin_dir);
    #[cfg(not(windows))]
    let mkdir_root = bin_dir;
    let mkdir_link_path = mkdir_root.join(name);
    let mkdir_target = mkdir_link_path.parent().unwrap_or(mkdir_root);
    if let Err(e) = std::fs::create_dir_all(mkdir_target) {
        let tolerated = e.kind() == std::io::ErrorKind::AlreadyExists && mkdir_target.is_dir();
        if !tolerated {
            return Err(e)
                .into_diagnostic()
                .wrap_err_with(|| format!("failed to create bin directory {}", bin_dir.display()));
        }
    }
    aube_linker::create_bin_shim(bin_dir, name, target, shim_opts)
        .into_diagnostic()
        .wrap_err_with(|| {
            format!(
                "failed to link bin `{name}` at {} -> {}",
                bin_dir.join(name).display(),
                target.display()
            )
        })?;
    if !managed.capture {
        return Ok(());
    }
    let mut files = BTreeMap::new();
    for path in bin_link_paths(bin_dir, name) {
        if let Some(entry) = read_managed_bin_entry(&path)? {
            files.insert(path, entry);
        }
    }
    managed
        .entries
        .entry(bin_dir.to_path_buf())
        .or_default()
        .insert(name.to_string(), files);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use aube_lockfile::{DepType, DirectDep, LockedPackage, LockfileGraph};

    fn locked(name: &str, version: &str, bin: BTreeMap<String, String>) -> LockedPackage {
        LockedPackage {
            name: name.to_string(),
            version: version.to_string(),
            dep_path: format!("{name}@{version}"),
            bin,
            ..Default::default()
        }
    }

    /// Materialize a parent dep that declares one child dep shipping a
    /// `bin`, then return everything `maybe_link_dep_bins` needs plus the
    /// path where the child's shim must land. The shape mirrors lmdb (the
    /// parent, whose postinstall shells out to a dep CLI) depending on
    /// `node-gyp-build-optional-packages` (the child that ships the CLI).
    fn fixture_parent_with_bin_bearing_child(
        aube_dir: &std::path::Path,
    ) -> (LockfileGraph, std::path::PathBuf) {
        let parent_dep_path = "lmdb@3.0.0";
        let child_dep_path = "node-gyp-build-optional-packages@5.2.0";

        // Parent on disk (must exist or `link_dep_bins` skips it).
        let parent_dir = materialized_pkg_dir(aube_dir, parent_dep_path, "lmdb", 120, None);
        std::fs::create_dir_all(&parent_dir).unwrap();
        std::fs::write(
            parent_dir.join("package.json"),
            r#"{"name":"lmdb","version":"3.0.0"}"#,
        )
        .unwrap();

        // Child on disk, declaring a bin + the target file the shim points at.
        let child_dir = materialized_pkg_dir(
            aube_dir,
            child_dep_path,
            "node-gyp-build-optional-packages",
            120,
            None,
        );
        std::fs::create_dir_all(child_dir.join("bin")).unwrap();
        std::fs::write(
            child_dir.join("package.json"),
            r#"{"name":"node-gyp-build-optional-packages","version":"5.2.0","bin":{"node-gyp-build-optional-packages":"bin/build.js"}}"#,
        )
        .unwrap();
        std::fs::write(child_dir.join("bin/build.js"), "#!/usr/bin/env node\n").unwrap();
        aube_linker::create_dir_link(
            &child_dir,
            &dep_modules_dir_for(&parent_dir, "lmdb").join("node-gyp-build-optional-packages"),
        )
        .unwrap();

        let mut parent = locked("lmdb", "3.0.0", BTreeMap::new());
        parent.dependencies.insert(
            "node-gyp-build-optional-packages".to_string(),
            "5.2.0".to_string(),
        );

        let mut packages = BTreeMap::new();
        packages.insert(parent_dep_path.to_string(), parent);
        packages.insert(
            child_dep_path.to_string(),
            locked("node-gyp-build-optional-packages", "5.2.0", {
                let mut b = BTreeMap::new();
                b.insert(
                    "node-gyp-build-optional-packages".to_string(),
                    "bin/build.js".to_string(),
                );
                b
            }),
        );

        let graph = LockfileGraph {
            packages,
            ..Default::default()
        };

        // Where the child's shim must land: in the PARENT's per-dep `.bin`,
        // so lmdb's postinstall finds it on PATH.
        let expected_shim = dep_modules_dir_for(&parent_dir, "lmdb")
            .join(".bin")
            .join("node-gyp-build-optional-packages");
        (graph, expected_shim)
    }

    /// `unlisted` is a dependency of the bundled `tool`, so it ships beside it
    /// without being in `bundleDependencies`.
    #[test]
    fn bundled_bins_go_inside_the_package_that_ships_them() {
        let bundled = ["tool", "unlisted", "@scope/scoped"];
        for node_linker in ["isolated", "hoisted"] {
            let project = tempfile::tempdir().unwrap();
            let modules = project.path().join("node_modules");
            let aube_dir = modules.join(".aube");

            let host = locked("host", "1.0.0", BTreeMap::new());
            let direct = DirectDep {
                name: "host".to_string(),
                dep_path: "host@1.0.0".to_string(),
                dep_type: DepType::Production,
                specifier: None,
            };
            let graph = LockfileGraph {
                importers: BTreeMap::from([(".".to_string(), vec![direct])]),
                packages: BTreeMap::from([("host@1.0.0".to_string(), host)]),
                ..Default::default()
            };
            let placements = (node_linker == "hoisted").then(|| {
                let dirs = vec![modules.join("host")];
                let placed = BTreeMap::from([("host@1.0.0".to_string(), dirs)]);
                aube_linker::HoistedPlacements::from_package_dirs(placed)
            });
            let host_dir =
                materialized_pkg_dir(&aube_dir, "host@1.0.0", "host", 120, placements.as_ref());
            let write = |dir: &Path, name: &str, bin: &str| {
                std::fs::create_dir_all(dir).unwrap();
                let manifest = format!(
                    r#"{{"name":"{name}","bin":{{"{bin}":"cli.js"}},"bundleDependencies":["tool","@scope/scoped"]}}"#
                );
                std::fs::write(dir.join("package.json"), manifest).unwrap();
                std::fs::write(dir.join("cli.js"), "#!/usr/bin/env node\n").unwrap();
            };
            write(&host_dir, "host", "host");
            for name in bundled {
                let bin = name.rsplit('/').next().unwrap();
                write(&host_dir.join("node_modules").join(name), name, bin);
            }

            let shim_opts = aube_linker::BinShimOptions {
                extend_node_path: true,
                prefer_symlinked_executables: Some(false),
                hidden_modules_dir: Some(&aube_dir),
            };
            let mut managed = ManagedBinLinks::default();
            let root_deps = graph.root_deps();
            link_importer_dep_bins(
                project.path(),
                &modules.join(".bin"),
                root_deps,
                &aube_dir,
                &graph,
                120,
                placements.as_ref(),
                shim_opts,
                &mut PkgJsonCache::new(),
                None,
                &mut WsPkgJsonCache::new(),
                &mut managed,
                None,
            )
            .unwrap();
            link_dep_bins(LinkDepBinsInput {
                aube_dir: &aube_dir,
                graph: &graph,
                virtual_store_dir_max_length: 120,
                placements: placements.as_ref(),
                shim_opts,
                cache: &mut PkgJsonCache::new(),
                managed: &mut managed,
                preserved: None,
            })
            .unwrap();

            let bins = |modules: &Path| {
                let names = packages_in(&modules.join(".bin")).into_iter();
                let mut names: Vec<_> = names.map(|(name, _)| name).collect();
                names.retain(|name| !name.contains('.'));
                names.sort();
                names
            };
            assert_eq!(bins(&modules), ["host"], "the project, {node_linker}");
            let host_modules = host_dir.join("node_modules");
            assert_eq!(
                bins(&host_modules),
                ["scoped", "tool", "unlisted"],
                "the package, {node_linker}"
            );
            let shim = std::fs::read_to_string(host_modules.join(".bin/tool")).unwrap();
            assert!(!shim.contains("NODE_PATH"), "{node_linker}: {shim}");
        }
    }

    /// THE LINK-SITE TRANSITIVE-BIN REGRESSION. `maybe_link_dep_bins` is
    /// the gate `run_link_phase` calls — it must shim a dep's child bins
    /// whenever those scripts *may* run, which on a pure trust-floor
    /// install means `floor_may_allow_any && !has_any_allow_rule`. The
    /// pre-fix gate checked `has_any_allow_rule` only, so this exact
    /// shape (lmdb on the `defaultTrust` floor, no explicit `allowBuilds`)
    /// ran lmdb's postinstall but never linked
    /// `node-gyp-build-optional-packages` into lmdb's `.bin` → exit 127.
    ///
    /// Load-bearing against re-drift: reverting the call-site gate to
    /// `has_any_allow_rule()`-only flips the floor-only case below from
    /// "shim present" to "shim absent" and FAILS this test. (The helper-
    /// in-isolation test in `default_trust.rs` does NOT — it never reaches
    /// `link_dep_bins`.)
    #[test]
    fn maybe_link_dep_bins_links_transitive_bins_on_a_pure_trust_floor() {
        // Trust-floor-only: no allow rule, but the floor could authorize a
        // build → scripts run → their deps' bins MUST be linked.
        let dir = tempfile::tempdir().unwrap();
        let aube_dir = dir.path().join("node_modules/.aube");
        let (graph, expected_shim) = fixture_parent_with_bin_bearing_child(&aube_dir);
        maybe_link_dep_bins(
            /* ignore_scripts */ false,
            /* has_any_allow_rule */ false,
            /* floor_may_allow_any */ true,
            &aube_dir,
            &graph,
            120,
            None,
            aube_linker::BinShimOptions::default(),
            &mut PkgJsonCache::new(),
            &mut ManagedBinLinks::default(),
            None,
        )
        .unwrap();
        assert!(
            expected_shim.exists(),
            "trust-floor-only install must link the dep's transitive bin \
             into the parent's .bin so its postinstall finds it on PATH; \
             expected shim at {}",
            expected_shim.display()
        );

        // Fast-path: nothing may run (no allow rule, floor closed,
        // scripts not ignored) → the pass is skipped, no shim written.
        let dir2 = tempfile::tempdir().unwrap();
        let aube_dir2 = dir2.path().join("node_modules/.aube");
        let (graph2, expected_shim2) = fixture_parent_with_bin_bearing_child(&aube_dir2);
        maybe_link_dep_bins(
            false,
            false,
            false,
            &aube_dir2,
            &graph2,
            120,
            None,
            aube_linker::BinShimOptions::default(),
            &mut PkgJsonCache::new(),
            &mut ManagedBinLinks::default(),
            None,
        )
        .unwrap();
        assert!(
            !expected_shim2.exists(),
            "with no allow rule and the floor closed, no scripts run, so the \
             dep-bin pass must be skipped (fast path) — no shim should appear"
        );
    }

    /// The package's own files are at that name, and they don't have the command.
    #[test]
    fn a_dependency_on_another_version_of_itself_keeps_its_commands() {
        let dir = tempfile::tempdir().unwrap();
        let aube_dir = dir.path().join("node_modules/.aube");
        let package = |version: &str, manifest: &str| {
            let dir =
                materialized_pkg_dir(&aube_dir, &format!("tool@{version}"), "tool", 120, None);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("package.json"), manifest).unwrap();
            std::fs::write(dir.join("old.js"), "#!/usr/bin/env node\n").unwrap();
            dir
        };
        let old = r#"{"name":"tool","version":"1.0.0","bin":{"old-tool":"old.js"}}"#;
        let old = package("1.0.0", old);
        let new = package("2.0.0", r#"{"name":"tool","version":"2.0.0"}"#);
        let mut parent = locked("tool", "2.0.0", BTreeMap::new());
        parent
            .dependencies
            .insert("tool".to_string(), "1.0.0".to_string());
        let graph = LockfileGraph {
            packages: BTreeMap::from([
                (
                    "tool@1.0.0".to_string(),
                    locked("tool", "1.0.0", BTreeMap::new()),
                ),
                ("tool@2.0.0".to_string(), parent),
            ]),
            ..Default::default()
        };
        maybe_link_dep_bins(
            false,
            true,
            false,
            &aube_dir,
            &graph,
            120,
            None,
            aube_linker::BinShimOptions {
                prefer_symlinked_executables: Some(false),
                ..Default::default()
            },
            &mut PkgJsonCache::new(),
            &mut ManagedBinLinks::default(),
            None,
        )
        .unwrap();
        // Only the `.cmd` form is read back on Windows.
        let shim = if cfg!(windows) {
            "old-tool.cmd"
        } else {
            "old-tool"
        };
        let shim = new.with_file_name(".bin").join(shim);
        let target = aube_linker::sys::resolve_bin_shim(&shim)
            .unwrap()
            .unwrap()
            .target;
        assert_eq!(
            std::fs::canonicalize(target).unwrap(),
            std::fs::canonicalize(old.join("old.js")).unwrap()
        );
    }

    #[test]
    fn managed_bin_cleanup_removes_owned_shims_and_preserves_replacements() {
        let dir = tempfile::tempdir().unwrap();
        let bin_dir = dir.path().join("node_modules/.bin");
        let pkg_dir = dir.path().join("pkg");
        std::fs::create_dir_all(&pkg_dir).unwrap();
        let removed_target = pkg_dir.join("removed.js");
        let replaced_target = pkg_dir.join("replaced.js");
        std::fs::write(&removed_target, "#!/usr/bin/env node\n").unwrap();
        std::fs::write(&replaced_target, "#!/usr/bin/env node\n").unwrap();

        let opts = aube_linker::BinShimOptions {
            prefer_symlinked_executables: Some(false),
            ..Default::default()
        };
        let mut managed = ManagedBinLinks::capturing();
        create_bin_link(
            &bin_dir,
            "removed",
            &removed_target,
            opts,
            &mut managed,
            None,
        )
        .unwrap();
        create_bin_link(
            &bin_dir,
            "replaced",
            &replaced_target,
            opts,
            &mut managed,
            None,
        )
        .unwrap();

        std::fs::write(bin_dir.join("replaced"), "#!/bin/sh\necho custom\n").unwrap();
        let preserved = remove_managed_bin_links(&managed).unwrap();
        create_bin_link(
            &bin_dir,
            "replaced",
            &replaced_target,
            opts,
            &mut ManagedBinLinks::default(),
            Some(&preserved),
        )
        .unwrap();

        assert!(!bin_dir.join("removed").exists());
        assert_eq!(
            std::fs::read_to_string(bin_dir.join("replaced")).unwrap(),
            "#!/bin/sh\necho custom\n"
        );
    }

    #[test]
    fn managed_bin_cleanup_preserves_siblings_of_a_replaced_launcher() {
        let dir = tempfile::tempdir().unwrap();
        let bin_dir = dir.path().join("node_modules/.bin");
        std::fs::create_dir_all(&bin_dir).unwrap();
        let launcher = bin_dir.join("tool");
        let sibling = bin_dir.join("tool.cmd");
        std::fs::write(&launcher, "generated launcher\n").unwrap();
        std::fs::write(&sibling, "generated sibling\n").unwrap();

        let mut expected_files = BTreeMap::new();
        expected_files.insert(
            launcher.clone(),
            read_managed_bin_entry(&launcher).unwrap().unwrap(),
        );
        expected_files.insert(
            sibling.clone(),
            read_managed_bin_entry(&sibling).unwrap().unwrap(),
        );
        let mut commands = BTreeMap::new();
        commands.insert("tool".to_string(), expected_files);
        let mut managed = ManagedBinLinks::capturing();
        managed.entries.insert(bin_dir.clone(), commands);

        std::fs::write(&launcher, "lifecycle replacement\n").unwrap();
        let preserved = remove_managed_bin_links(&managed).unwrap();

        assert!(preserved[&bin_dir].contains("tool"));
        assert_eq!(
            std::fs::read_to_string(launcher).unwrap(),
            "lifecycle replacement\n"
        );
        assert_eq!(
            std::fs::read_to_string(sibling).unwrap(),
            "generated sibling\n"
        );
    }

    #[test]
    fn managed_bin_cleanup_preserves_siblings_of_a_deleted_launcher() {
        let dir = tempfile::tempdir().unwrap();
        let bin_dir = dir.path().join("node_modules/.bin");
        std::fs::create_dir_all(&bin_dir).unwrap();
        let launcher = bin_dir.join("tool");
        let sibling = bin_dir.join("tool.cmd");
        std::fs::write(&launcher, "generated launcher\n").unwrap();
        std::fs::write(&sibling, "generated sibling\n").unwrap();

        let mut expected_files = BTreeMap::new();
        expected_files.insert(
            launcher.clone(),
            read_managed_bin_entry(&launcher).unwrap().unwrap(),
        );
        expected_files.insert(
            sibling.clone(),
            read_managed_bin_entry(&sibling).unwrap().unwrap(),
        );
        let mut commands = BTreeMap::new();
        commands.insert("tool".to_string(), expected_files);
        let mut managed = ManagedBinLinks::capturing();
        managed.entries.insert(bin_dir.clone(), commands);

        std::fs::remove_file(&launcher).unwrap();
        let preserved = remove_managed_bin_links(&managed).unwrap();
        let mut relinked = ManagedBinLinks::default();
        create_bin_link(
            &bin_dir,
            "tool",
            dir.path().join("target.js").as_path(),
            Default::default(),
            &mut relinked,
            Some(&preserved),
        )
        .unwrap();
        remove_unclaimed_preserved_bin_links(&managed, &preserved, &relinked).unwrap();

        assert!(preserved[&bin_dir].contains("tool"));
        assert!(!launcher.exists());
        assert_eq!(
            std::fs::read_to_string(sibling).unwrap(),
            "generated sibling\n"
        );
    }

    #[test]
    fn post_lifecycle_relink_removes_deleted_bin_declaration() {
        let dir = tempfile::tempdir().unwrap();
        let project_dir = dir.path();
        let aube_dir = project_dir.join("node_modules/.aube");
        let dep_path = "removes-bin@1.0.0";
        let pkg_dir = materialized_pkg_dir(&aube_dir, dep_path, "removes-bin", 120, None);
        std::fs::create_dir_all(&pkg_dir).unwrap();
        std::fs::write(pkg_dir.join("cli.js"), "#!/usr/bin/env node\n").unwrap();
        std::fs::write(
            pkg_dir.join("package.json"),
            r#"{"name":"removes-bin","version":"1.0.0","bin":{"removed-bin":"cli.js"}}"#,
        )
        .unwrap();

        let mut packages = BTreeMap::new();
        packages.insert(
            dep_path.to_string(),
            locked("removes-bin", "1.0.0", BTreeMap::new()),
        );
        let mut importers = BTreeMap::new();
        importers.insert(
            ".".to_string(),
            vec![DirectDep {
                name: "removes-bin".to_string(),
                dep_path: dep_path.to_string(),
                dep_type: DepType::Production,
                specifier: Some("1.0.0".to_string()),
            }],
        );
        let graph = LockfileGraph {
            importers,
            packages,
            ..Default::default()
        };
        let opts = aube_linker::BinShimOptions {
            prefer_symlinked_executables: Some(false),
            ..Default::default()
        };
        let mut managed = ManagedBinLinks::capturing();
        link_bins(
            project_dir,
            "node_modules",
            &aube_dir,
            &graph,
            120,
            None,
            opts,
            &mut PkgJsonCache::new(),
            None,
            &mut WsPkgJsonCache::new(),
            &mut managed,
            None,
        )
        .unwrap();
        let shim = project_dir.join("node_modules/.bin/removed-bin");
        assert!(shim.exists());

        // Simulate an approved dependency lifecycle script removing its bin
        // declaration before the post-build refresh.
        std::fs::write(
            pkg_dir.join("package.json"),
            r#"{"name":"removes-bin","version":"1.0.0"}"#,
        )
        .unwrap();
        std::fs::remove_file(&shim).unwrap();
        let preserved = remove_managed_bin_links(&managed).unwrap();
        let mut relinked = ManagedBinLinks::default();
        link_bins(
            project_dir,
            "node_modules",
            &aube_dir,
            &graph,
            120,
            None,
            opts,
            &mut PkgJsonCache::new(),
            None,
            &mut WsPkgJsonCache::new(),
            &mut relinked,
            Some(&preserved),
        )
        .unwrap();
        remove_unclaimed_preserved_bin_links(&managed, &preserved, &relinked).unwrap();

        assert!(!shim.exists());
    }

    #[test]
    fn link_bins_reads_manifest_when_lockfile_metadata_is_mixed() {
        let dir = tempfile::tempdir().unwrap();
        let project_dir = dir.path();
        let aube_dir = project_dir.join("node_modules/.aube");
        let dep_path = "vitepress@1.6.4";
        let pkg_dir = materialized_pkg_dir(&aube_dir, dep_path, "vitepress", 120, None);
        std::fs::create_dir_all(pkg_dir.join("bin")).unwrap();
        std::fs::write(
            pkg_dir.join("package.json"),
            r#"{"name":"vitepress","bin":{"vitepress":"bin/vitepress.js"}}"#,
        )
        .unwrap();
        std::fs::write(pkg_dir.join("bin/vitepress.js"), "#!/usr/bin/env node\n").unwrap();

        let mut semver_bin = BTreeMap::new();
        semver_bin.insert("semver".to_string(), "bin/semver.js".to_string());

        let mut packages = BTreeMap::new();
        packages.insert(
            dep_path.to_string(),
            locked("vitepress", "1.6.4", BTreeMap::new()),
        );
        packages.insert(
            "semver@7.7.4".to_string(),
            locked("semver", "7.7.4", semver_bin),
        );

        let mut importers = BTreeMap::new();
        importers.insert(
            ".".to_string(),
            vec![DirectDep {
                name: "vitepress".to_string(),
                dep_path: dep_path.to_string(),
                dep_type: DepType::Dev,
                specifier: Some("^1.5.0".to_string()),
            }],
        );

        let graph = LockfileGraph {
            importers,
            packages,
            ..Default::default()
        };

        link_bins(
            project_dir,
            "node_modules",
            &aube_dir,
            &graph,
            120,
            None,
            aube_linker::BinShimOptions::default(),
            &mut PkgJsonCache::new(),
            None,
            &mut WsPkgJsonCache::new(),
            &mut ManagedBinLinks::default(),
            None,
        )
        .unwrap();

        assert!(project_dir.join("node_modules/.bin/vitepress").exists());
    }

    /// Regression for Discussion #654. The isolated layout puts
    /// `.aube/<dep_path>` as an NTFS junction into the global virtual
    /// store, and per-dep `.bin/` lives under that junction. The
    /// previous `create_bin_link` body canonicalized the bin-dir parent
    /// (workaround for `CreateDirectoryW`'s ERROR_ALREADY_EXISTS quirk)
    /// and *also* handed that canonical path to `create_bin_shim`. The
    /// generated `.cmd` then anchored its relative target on the GVS
    /// subtree, but `%~dp0` at runtime is the surface invocation path —
    /// so the combined path re-descended through the install root and
    /// Node surfaced `Cannot find module
    /// '…\pnpm\global-aube\<hash>\pnpm\global-aube\<hash>\…'`. The fix
    /// keeps the canonical mkdir but routes the shim writer through
    /// the surface `bin_dir`, so `pathdiff` sees a short common prefix
    /// and emits the expected `..\..\..\…` form.
    #[cfg(windows)]
    #[test]
    fn create_bin_link_surface_relative_path_when_dep_dir_is_a_junction() {
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path();
        let aube_dir = project.join("node_modules/.aube");
        std::fs::create_dir_all(&aube_dir).unwrap();

        // Stand-in for the GVS: a separate subtree the dep_path junction
        // points at.
        let gvs = project.join("gvs");
        let gvs_dep = gvs.join("node-liblzma@2.2.0/node_modules");
        std::fs::create_dir_all(&gvs_dep).unwrap();
        aube_linker::create_dir_link(
            &gvs.join("node-liblzma@2.2.0"),
            &aube_dir.join("node-liblzma@2.2.0"),
        )
        .unwrap();

        // Sibling `.aube/` entry housing the bin we want to shim into
        // the junction's `.bin/`. Lives on the surface tree, not under
        // the junction.
        let target_pkg = aube_dir.join("prebuild-install@7.1.3/node_modules/prebuild-install");
        std::fs::create_dir_all(&target_pkg).unwrap();
        let target = target_pkg.join("bin.js");
        std::fs::write(&target, "#!/usr/bin/env node\n").unwrap();

        // Surface bin dir: traverses the junction. Pre-fix, the canonical
        // form lived under `gvs/…`, which is precisely the mismatch this
        // test pins down.
        let bin_dir = aube_dir.join("node-liblzma@2.2.0/node_modules/.bin");

        create_bin_link(
            &bin_dir,
            "prebuild-install",
            &target,
            aube_linker::BinShimOptions::default(),
            &mut ManagedBinLinks::default(),
            None,
        )
        .unwrap();

        let cmd = std::fs::read_to_string(bin_dir.join("prebuild-install.cmd")).unwrap();
        // Three uplevels out of `.bin/`: `.bin` → `node_modules` →
        // `node-liblzma@2.2.0` → `.aube`, then descend into the sibling
        // `prebuild-install@7.1.3` entry.
        let expected = r"..\..\..\prebuild-install@7.1.3\node_modules\prebuild-install\bin.js";
        assert!(
            cmd.contains(expected),
            ".cmd shim should embed surface-tree relative path `{expected}`; got:\n{cmd}"
        );
        // Belt-and-braces: the pre-fix bug embedded a path that re-descended
        // through the project root after a long `..\` chain. Reject any
        // absolute-style fragment or a relative path that escapes far enough
        // to climb above `.aube/`.
        assert!(
            !cmd.contains(r"..\..\..\..\"),
            ".cmd shim should not climb above the `.aube/` root; got:\n{cmd}"
        );
    }

    /// Companion to the case above: scoped bin name (`@scope/foo`)
    /// behind the same junction. The pre-fix code routed shim writes
    /// through the canonical bin dir, so `create_bin_shim`'s internal
    /// `create_dir_all(<bin>\@scope)` ran on the GVS subtree where no
    /// junction is in the path — it just worked. With the fix, the
    /// shim writer sees the *surface* path and would hit the same
    /// "leaf behind junction" `ERROR_ALREADY_EXISTS` quirk on the
    /// `@scope/` mkdir. The fix's other half is pre-creating
    /// `link_path.parent()` on the canonical side; this test pins
    /// that behavior — without it, `@scope/foo.cmd` would fail to
    /// write through the junction with `NotFound`.
    #[cfg(windows)]
    #[test]
    fn create_bin_link_creates_scoped_parent_when_dep_dir_is_a_junction() {
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path();
        let aube_dir = project.join("node_modules/.aube");
        std::fs::create_dir_all(&aube_dir).unwrap();

        let gvs = project.join("gvs");
        let gvs_dep = gvs.join("node-liblzma@2.2.0/node_modules");
        std::fs::create_dir_all(&gvs_dep).unwrap();
        aube_linker::create_dir_link(
            &gvs.join("node-liblzma@2.2.0"),
            &aube_dir.join("node-liblzma@2.2.0"),
        )
        .unwrap();

        // Scoped sibling: target lives at
        // `.aube/@scope+tool@1.0.0/node_modules/@scope/tool/cli.js` on
        // the surface tree (the linker escapes `/` as `+` in the
        // dep_path filename).
        let target_pkg = aube_dir.join("@scope+tool@1.0.0/node_modules/@scope/tool");
        std::fs::create_dir_all(&target_pkg).unwrap();
        let target = target_pkg.join("cli.js");
        std::fs::write(&target, "#!/usr/bin/env node\n").unwrap();

        let bin_dir = aube_dir.join("node-liblzma@2.2.0/node_modules/.bin");

        create_bin_link(
            &bin_dir,
            "@scope/tool",
            &target,
            aube_linker::BinShimOptions::default(),
            &mut ManagedBinLinks::default(),
            None,
        )
        .unwrap();

        // `@scope/` must exist as an actual directory on the surface
        // side (visible via the junction) so the shim file landed.
        assert!(
            bin_dir.join("@scope").is_dir(),
            "scoped parent `@scope/` should be pre-created through the junction"
        );
        let cmd = std::fs::read_to_string(bin_dir.join("@scope/tool.cmd")).unwrap();
        // Four uplevels out of `.bin/@scope/`: `@scope` → `.bin` →
        // `node_modules` → `node-liblzma@2.2.0` → `.aube`, then descend
        // into the sibling scoped entry.
        let expected = r"..\..\..\..\@scope+tool@1.0.0\node_modules\@scope\tool\cli.js";
        assert!(
            cmd.contains(expected),
            ".cmd shim should embed surface-tree relative path `{expected}`; got:\n{cmd}"
        );
        assert!(
            !cmd.contains(r"..\..\..\..\..\"),
            ".cmd shim should not climb above the `.aube/` root; got:\n{cmd}"
        );
    }

    /// Build a materialized dep that declares NO top-level `bin` but a
    /// `directories.bin` pointing at `mybins/`, containing executable
    /// files (incl. a nested subdir), and return the graph + project
    /// dir so a `link_bins` pass can be run end-to-end. This is the
    /// differential repro: npm 11 / pnpm 10 / yarn-classic / bun all
    /// link `directories.bin`; pre-fix aube linked nothing.
    fn fixture_dep_with_directories_bin(
        project_dir: &std::path::Path,
        manifest: &str,
    ) -> (LockfileGraph, PathBuf) {
        let aube_dir = project_dir.join("node_modules/.aube");
        let dep_path = "dep-dirbin@1.0.0";
        let pkg_dir = materialized_pkg_dir(&aube_dir, dep_path, "dep-dirbin", 120, None);
        std::fs::create_dir_all(pkg_dir.join("mybins/nested")).unwrap();
        std::fs::write(pkg_dir.join("package.json"), manifest).unwrap();
        std::fs::write(pkg_dir.join("mybins/alpha"), "#!/usr/bin/env node\n").unwrap();
        std::fs::write(pkg_dir.join("mybins/beta"), "#!/usr/bin/env node\n").unwrap();
        // Recursive: a file in a subdir must also be linked (by basename).
        std::fs::write(pkg_dir.join("mybins/nested/gamma"), "#!/usr/bin/env node\n").unwrap();

        let mut importers = BTreeMap::new();
        importers.insert(
            ".".to_string(),
            vec![DirectDep {
                name: "dep-dirbin".to_string(),
                dep_path: dep_path.to_string(),
                dep_type: DepType::Production,
                specifier: Some("1.0.0".to_string()),
            }],
        );
        let mut packages = BTreeMap::new();
        packages.insert(
            dep_path.to_string(),
            locked("dep-dirbin", "1.0.0", BTreeMap::new()),
        );
        let graph = LockfileGraph {
            importers,
            packages,
            ..Default::default()
        };
        (graph, aube_dir)
    }

    fn run_link_bins(
        project_dir: &std::path::Path,
        graph: &LockfileGraph,
        aube_dir: &std::path::Path,
    ) {
        link_bins(
            project_dir,
            "node_modules",
            aube_dir,
            graph,
            120,
            None,
            aube_linker::BinShimOptions::default(),
            &mut PkgJsonCache::new(),
            None,
            &mut WsPkgJsonCache::new(),
            &mut ManagedBinLinks::default(),
            None,
        )
        .unwrap();
    }

    /// Materialize root deps from `(install name, manifest)` pairs, each with
    /// `cli.js` as its only bin target, and link them.
    fn link_root_deps(deps: &[(&str, &str)]) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let project_dir = dir.path();
        let aube_dir = project_dir.join("node_modules/.aube");
        let mut packages = BTreeMap::new();
        let mut direct = Vec::new();
        for (name, manifest) in deps {
            let dep_path = format!("{name}@1.0.0");
            let pkg_dir = materialized_pkg_dir(&aube_dir, &dep_path, name, 120, None);
            std::fs::create_dir_all(&pkg_dir).unwrap();
            std::fs::write(pkg_dir.join("package.json"), manifest).unwrap();
            std::fs::write(pkg_dir.join("cli.js"), "#!/usr/bin/env node\n").unwrap();
            packages.insert(dep_path.clone(), locked(name, "1.0.0", BTreeMap::new()));
            direct.push(DirectDep {
                name: name.to_string(),
                dep_path,
                dep_type: DepType::Dev,
                specifier: None,
            });
        }
        let graph = LockfileGraph {
            importers: BTreeMap::from([(".".to_string(), direct)]),
            packages,
            ..Default::default()
        };
        run_link_bins(project_dir, &graph, &aube_dir);
        dir
    }

    /// The install name of the dep a `.bin` entry runs, read from its target:
    /// `…/node_modules/<install name>/cli.js`. `.bin` holds a symlink or a shim
    /// that records the target in its marker line, depending on the options.
    #[cfg(unix)]
    fn bin_owner(project: &tempfile::TempDir, bin_name: &str) -> String {
        let shim = project.path().join("node_modules/.bin").join(bin_name);
        let target = match std::fs::read_link(&shim) {
            Ok(target) => target,
            Err(_) => {
                let content = std::fs::read_to_string(&shim).unwrap();
                let marker = content
                    .lines()
                    .find_map(|line| line.strip_prefix(aube_linker::sys::POSIX_SHIM_MARKER_PREFIX))
                    .unwrap_or_else(|| panic!("no shim marker in {content}"));
                PathBuf::from(marker)
            }
        };
        target
            .parent()
            .and_then(Path::file_name)
            .and_then(|name| name.to_str())
            .unwrap_or_else(|| panic!("unexpected bin target {}", target.display()))
            .to_string()
    }

    fn manifest(name: &str, version: &str, bin: &str) -> String {
        format!(r#"{{"name":"{name}","version":"{version}","bin":{bin}}}"#)
    }

    #[cfg(unix)]
    #[test]
    fn alias_never_takes_a_bin_from_the_dep_installed_under_its_own_name() {
        const BIN: &str = r#"{"tsc":"cli.js"}"#;
        // Install names cover the alias sorting on each side of `typescript`,
        // and versions cover it being older and newer: pnpm's rule would pick
        // the newer copy, and a last-writer-wins pass the later name.
        for (alias, direct_version, alias_version) in [
            ("typescript5", "7.1.0", "5.9.3"),
            ("typescript7", "5.9.3", "7.1.0"),
            ("ats5", "7.1.0", "5.9.3"),
            ("ats7", "5.9.3", "7.1.0"),
        ] {
            let project = link_root_deps(&[
                ("typescript", &manifest("typescript", direct_version, BIN)),
                (alias, &manifest("typescript", alias_version, BIN)),
            ]);
            assert_eq!(
                bin_owner(&project, "tsc"),
                "typescript",
                "alias {alias}@{alias_version} against typescript@{direct_version}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_bin_only_the_alias_ships_still_links() {
        let project = link_root_deps(&[
            (
                "typescript",
                &manifest("typescript", "7.1.0", r#"{"tsc":"cli.js"}"#),
            ),
            (
                "typescript5",
                &manifest(
                    "typescript",
                    "5.9.3",
                    r#"{"tsc":"cli.js","tsserver":"cli.js"}"#,
                ),
            ),
        ]);
        assert_eq!(bin_owner(&project, "tsc"), "typescript");
        assert_eq!(bin_owner(&project, "tsserver"), "typescript5");
    }

    /// `pkgOwnsBin`, then the greater name, then the greater version: pnpm's
    /// `compareCommandsInConflict`, checked against pnpm 10 and 11.
    #[cfg(unix)]
    #[test]
    fn collisions_the_alias_rule_does_not_settle_follow_pnpm() {
        const PROBE: &str = r#"{"probe":"cli.js"}"#;
        let by_ownership = link_root_deps(&[
            ("probe", &manifest("probe", "1.0.0", PROBE)),
            ("zzz", &manifest("zzz", "1.0.0", PROBE)),
        ]);
        assert_eq!(bin_owner(&by_ownership, "probe"), "probe");

        let by_name = link_root_deps(&[
            ("zzz", &manifest("zzz", "1.0.0", PROBE)),
            ("aaa", &manifest("aaa", "1.0.0", PROBE)),
        ]);
        assert_eq!(bin_owner(&by_name, "probe"), "zzz");

        let owner_alias_beats_plain_non_owner = link_root_deps(&[
            ("aaa", &manifest("aaa", "1.0.0", PROBE)),
            ("alias", &manifest("probe", "1.0.0", PROBE)),
        ]);
        assert_eq!(
            bin_owner(&owner_alias_beats_plain_non_owner, "probe"),
            "alias"
        );

        let by_version = link_root_deps(&[
            ("older", &manifest("same", "1.0.0", PROBE)),
            ("newer", &manifest("same", "10.0.0-beta.1", PROBE)),
        ]);
        assert_eq!(bin_owner(&by_version, "probe"), "newer");
    }

    /// Each package deserves a different one of the two names they share, so no
    /// order of writing whole packages can get both right.
    #[cfg(unix)]
    #[test]
    fn each_shared_bin_name_is_decided_on_its_own() {
        let project = link_root_deps(&[
            (
                "left",
                &manifest("left", "1.0.0", r#"{"left":"cli.js","right":"cli.js"}"#),
            ),
            (
                "right",
                &manifest("right", "1.0.0", r#"{"left":"cli.js","right":"cli.js"}"#),
            ),
        ]);
        assert_eq!(bin_owner(&project, "left"), "left");
        assert_eq!(bin_owner(&project, "right"), "right");
    }

    #[test]
    fn string_form_bin_is_named_after_the_package_not_the_alias() {
        let project = link_root_deps(&[("mk", &manifest("mkdirp", "0.5.6", r#""cli.js""#))]);
        let bin = project.path().join("node_modules/.bin");
        assert!(bin.join("mkdirp").exists(), "the package's own name links");
        assert!(!bin.join("mk").exists(), "the alias is not a bin name");
    }

    /// THE PARITY REPRO. A dep with only `directories.bin` (no `bin`)
    /// must get every regular file under that dir linked into
    /// `.bin/<basename>`, recursively. Fails on pre-fix main (empty
    /// `.bin/`), passes after the fallback lands.
    #[test]
    fn links_directories_bin_when_top_level_bin_absent() {
        let dir = tempfile::tempdir().unwrap();
        let project_dir = dir.path();
        let (graph, aube_dir) = fixture_dep_with_directories_bin(
            project_dir,
            r#"{"name":"dep-dirbin","version":"1.0.0","directories":{"bin":"./mybins"}}"#,
        );
        run_link_bins(project_dir, &graph, &aube_dir);

        let bin = project_dir.join("node_modules/.bin");
        assert!(
            bin.join("alpha").exists(),
            "alpha (top-level file) must link"
        );
        assert!(bin.join("beta").exists(), "beta (top-level file) must link");
        assert!(
            bin.join("gamma").exists(),
            "gamma (nested file) must link recursively by basename"
        );
    }

    /// `bin` wins: when BOTH `bin` and `directories.bin` are present,
    /// only the `bin` field is honored (npm errors on both; we match
    /// pnpm's precedence — `bin` short-circuits `directories.bin`).
    #[test]
    fn top_level_bin_wins_over_directories_bin() {
        let dir = tempfile::tempdir().unwrap();
        let project_dir = dir.path();
        let (graph, aube_dir) = fixture_dep_with_directories_bin(
            project_dir,
            r#"{"name":"dep-dirbin","version":"1.0.0","bin":{"only-this":"mybins/alpha"},"directories":{"bin":"./mybins"}}"#,
        );
        run_link_bins(project_dir, &graph, &aube_dir);

        let bin = project_dir.join("node_modules/.bin");
        assert!(bin.join("only-this").exists(), "the `bin` entry must link");
        assert!(
            !bin.join("beta").exists() && !bin.join("gamma").exists(),
            "directories.bin must be ignored when `bin` is present"
        );
    }

    /// CONTAINMENT GUARD. A `directories.bin` that escapes the package
    /// root (`../escape`) must link nothing — the canonicalized bin dir
    /// is not a subdir of the package, so it is rejected wholesale.
    #[test]
    fn directories_bin_escaping_package_root_links_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let project_dir = dir.path();
        let aube_dir = project_dir.join("node_modules/.aube");
        let dep_path = "evil@1.0.0";
        let pkg_dir = materialized_pkg_dir(&aube_dir, dep_path, "evil", 120, None);
        std::fs::create_dir_all(&pkg_dir).unwrap();
        std::fs::write(
            pkg_dir.join("package.json"),
            r#"{"name":"evil","version":"1.0.0","directories":{"bin":"../escape"}}"#,
        )
        .unwrap();
        // A sibling `escape/` dir holding a file the attacker wants linked.
        // It lives OUTSIDE the package root (one level up).
        let escape = pkg_dir.parent().unwrap().join("escape");
        std::fs::create_dir_all(&escape).unwrap();
        std::fs::write(escape.join("pwned"), "#!/usr/bin/env node\n").unwrap();

        let mut importers = BTreeMap::new();
        importers.insert(
            ".".to_string(),
            vec![DirectDep {
                name: "evil".to_string(),
                dep_path: dep_path.to_string(),
                dep_type: DepType::Production,
                specifier: Some("1.0.0".to_string()),
            }],
        );
        let mut packages = BTreeMap::new();
        packages.insert(
            dep_path.to_string(),
            locked("evil", "1.0.0", BTreeMap::new()),
        );
        let graph = LockfileGraph {
            importers,
            packages,
            ..Default::default()
        };
        run_link_bins(project_dir, &graph, &aube_dir);

        let bin = project_dir.join("node_modules/.bin");
        assert!(
            !bin.join("pwned").exists(),
            "a directories.bin that escapes the package root must link nothing"
        );
    }

    /// `directories.bin: "."` (the package root itself) links NOTHING,
    /// matching pnpm's `isSubdir`, which is false for equal paths. The
    /// reflexive `starts_with` would otherwise shim every file in the
    /// package (package.json, sources, …) into `.bin/`.
    #[test]
    fn directories_bin_pointing_at_package_root_links_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let project_dir = dir.path();
        let aube_dir = project_dir.join("node_modules/.aube");
        let dep_path = "rootdep@1.0.0";
        let pkg_dir = materialized_pkg_dir(&aube_dir, dep_path, "rootdep", 120, None);
        std::fs::create_dir_all(&pkg_dir).unwrap();
        std::fs::write(
            pkg_dir.join("package.json"),
            r#"{"name":"rootdep","version":"1.0.0","directories":{"bin":"."}}"#,
        )
        .unwrap();
        std::fs::write(pkg_dir.join("index.js"), "module.exports = {}\n").unwrap();

        let mut importers = BTreeMap::new();
        importers.insert(
            ".".to_string(),
            vec![DirectDep {
                name: "rootdep".to_string(),
                dep_path: dep_path.to_string(),
                dep_type: DepType::Production,
                specifier: Some("1.0.0".to_string()),
            }],
        );
        let mut packages = BTreeMap::new();
        packages.insert(
            dep_path.to_string(),
            locked("rootdep", "1.0.0", BTreeMap::new()),
        );
        let graph = LockfileGraph {
            importers,
            packages,
            ..Default::default()
        };
        run_link_bins(project_dir, &graph, &aube_dir);

        let bin = project_dir.join("node_modules/.bin");
        assert!(
            !bin.join("index.js").exists() && !bin.join("package.json").exists(),
            "directories.bin pointing at the package root must link nothing"
        );
    }

    /// A symlinked subdirectory inside `directories.bin` is NOT
    /// followed, so files reached only via the symlink are not linked
    /// (pnpm: `followSymbolicLinks: false`). This stops a symlink from
    /// pulling the walk outside the package tree.
    #[cfg(unix)]
    #[test]
    fn directories_bin_does_not_follow_symlinked_subdir() {
        let dir = tempfile::tempdir().unwrap();
        let project_dir = dir.path();
        let aube_dir = project_dir.join("node_modules/.aube");
        let dep_path = "symdep@1.0.0";
        let pkg_dir = materialized_pkg_dir(&aube_dir, dep_path, "symdep", 120, None);
        std::fs::create_dir_all(pkg_dir.join("mybins")).unwrap();
        std::fs::write(
            pkg_dir.join("package.json"),
            r#"{"name":"symdep","version":"1.0.0","directories":{"bin":"./mybins"}}"#,
        )
        .unwrap();
        std::fs::write(pkg_dir.join("mybins/real"), "#!/usr/bin/env node\n").unwrap();
        // Outside-the-package dir with a tempting file, reachable only
        // via a symlink planted inside mybins/.
        let outside = project_dir.join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("escaped"), "#!/usr/bin/env node\n").unwrap();
        std::os::unix::fs::symlink(&outside, pkg_dir.join("mybins/link")).unwrap();

        let mut importers = BTreeMap::new();
        importers.insert(
            ".".to_string(),
            vec![DirectDep {
                name: "symdep".to_string(),
                dep_path: dep_path.to_string(),
                dep_type: DepType::Production,
                specifier: Some("1.0.0".to_string()),
            }],
        );
        let mut packages = BTreeMap::new();
        packages.insert(
            dep_path.to_string(),
            locked("symdep", "1.0.0", BTreeMap::new()),
        );
        let graph = LockfileGraph {
            importers,
            packages,
            ..Default::default()
        };
        run_link_bins(project_dir, &graph, &aube_dir);

        let bin = project_dir.join("node_modules/.bin");
        assert!(bin.join("real").exists(), "the real in-tree file must link");
        assert!(
            !bin.join("escaped").exists(),
            "a file reachable only through a symlinked subdir must NOT link"
        );
    }

    /// Hoisted precedence. Both passes write `node_modules/.bin/probe`;
    /// the ORDER in `link_all_bins` is what resolves the collision, so a
    /// direct dep's bin must survive a hoisted transitive's. Names are
    /// chosen so dep_path order alone would pick the WRONG winner:
    /// `z-transitive` sorts last, so it wins inside the placements pass
    /// and only the later direct-dep pass can dislodge it. Reordering the
    /// two calls flips this assertion.
    ///
    /// Unix-only: it reads the winner back by canonicalizing the `.bin`
    /// entry, which requires the symlink layout. On Windows
    /// `create_bin_shim` writes `probe`/`probe.cmd`/`probe.ps1` as regular
    /// files, so `canonicalize` would resolve to the shim itself.
    #[cfg(unix)]
    #[test]
    fn hoisted_direct_dep_bin_beats_a_hoisted_transitive_of_the_same_name() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let modules = root.join("node_modules");

        let write_pkg = |name: &str| {
            let pkg_dir = modules.join(name);
            std::fs::create_dir_all(&pkg_dir).unwrap();
            std::fs::write(
                pkg_dir.join("package.json"),
                format!(r#"{{"name":"{name}","version":"1.0.0","bin":{{"probe":"cli.js"}}}}"#),
            )
            .unwrap();
            std::fs::write(pkg_dir.join("cli.js"), "#!/usr/bin/env node\n").unwrap();
        };
        write_pkg("a-direct");
        write_pkg("z-transitive");

        let bin_with_probe = || {
            let mut b = BTreeMap::new();
            b.insert("probe".to_string(), "cli.js".to_string());
            b
        };
        let mut direct = locked("a-direct", "1.0.0", bin_with_probe());
        direct
            .dependencies
            .insert("z-transitive".to_string(), "1.0.0".to_string());

        let mut packages = BTreeMap::new();
        packages.insert("a-direct@1.0.0".to_string(), direct);
        packages.insert(
            "z-transitive@1.0.0".to_string(),
            locked("z-transitive", "1.0.0", bin_with_probe()),
        );
        let mut importers = BTreeMap::new();
        importers.insert(
            ".".to_string(),
            vec![DirectDep {
                name: "a-direct".to_string(),
                dep_path: "a-direct@1.0.0".to_string(),
                dep_type: DepType::Production,
                specifier: Some("^1.0.0".to_string()),
            }],
        );
        let graph = LockfileGraph {
            packages,
            importers,
            ..Default::default()
        };

        let placements = aube_linker::HoistedPlacements::from_graph(
            root,
            &graph,
            "node_modules",
            aube_linker::HoistingLimits::None,
        )
        .unwrap();
        assert!(
            placements.package_dir("z-transitive@1.0.0").is_some(),
            "fixture is inert unless the transitive was actually placed"
        );

        let aube_dir = modules.join(".aube");
        let shim_opts = aube_linker::BinShimOptions::default();
        let mut cache = PkgJsonCache::new();
        // Same order as `link_all_bins`: placements, then direct deps.
        let mut managed = ManagedBinLinks::default();
        link_hoisted_placement_bins(
            &aube_dir,
            &graph,
            120,
            &placements,
            shim_opts,
            &mut cache,
            &mut managed,
            None,
        )
        .unwrap();
        assert!(
            modules.join(".bin/probe").symlink_metadata().is_ok(),
            "the hoisted transitive's bin must be linked at all (the bug)"
        );
        link_bins(
            root,
            "node_modules",
            &aube_dir,
            &graph,
            120,
            Some(&placements),
            shim_opts,
            &mut cache,
            None,
            &mut WsPkgJsonCache::new(),
            &mut managed,
            None,
        )
        .unwrap();

        // Canonicalize BOTH sides: on macOS a tempdir lives under `/var`, a
        // symlink to `/private/var`, so resolving only one side fails the
        // prefix check on the path spelling rather than on the behavior.
        let resolved = std::fs::canonicalize(modules.join(".bin/probe")).unwrap();
        let expected_owner = std::fs::canonicalize(modules.join("a-direct")).unwrap();
        assert!(
            resolved.starts_with(&expected_owner),
            "direct dep must win the name collision; `probe` resolved to {}, expected a target under {}",
            resolved.display(),
            expected_owner.display()
        );
    }
}
