//! Shared helpers for the `patch` / `patch-commit` / `patch-remove`
//! commands and the install-time patch application path.
//!
//! Patches are stored alongside the project (default `patches/`) and
//! tracked as `{ "name@version": "patches/name@version.patch" }`.
//! Sources are Bun's top-level `patchedDependencies`, the
//! `pnpm.patchedDependencies` / `aube.patchedDependencies` of `package.json`,
//! and the workspace file's. Which of the last two counts in a pnpm project is
//! settled where they are parsed: see `aube_manifest::workspace::yaml_setting_counts`.

use crate::diagnostic::IntoDiagnostic;
use aube_lockfile::patch_groups::{PatchNames, resolve_patched_by_version};
use aube_lockfile::pnpm::RecordedHash;
use miette::{Context, Result, miette};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// One resolved patch entry. `key` is the VERBATIM declared
/// `patchedDependencies` key — exact (`ms@2.1.3`), range (`ms@>=2`),
/// wildcard (`ms@*`), bare name (`ms`), or a source identity
/// (`pkg@github:owner/repo#sha`) — and is the string the
/// lockfile's `patchedDependencies:` block records unresolved, matching
/// pnpm. `path` is the absolute path on disk, `content` is the raw
/// patch text the linker applies. Mapping a concrete resolved
/// `name@version` to the entry that applies is
/// [`aube_lockfile::patch_groups`]'s job.
#[derive(Debug, Clone)]
pub struct ResolvedPatch {
    pub key: String,
    #[allow(dead_code)]
    pub path: PathBuf,
    /// The project-relative patch path exactly as declared
    /// (`patches/ms@2.1.3.patch`, forward slashes) — the string the
    /// lockfile's `patchedDependencies:` block records.
    pub rel: String,
    pub content: String,
    /// sha512 of the file as it is, which is what npm records.
    pub integrity: String,
    /// See [`aube_util::EngineContext::is_patch_lenient`].
    pub is_lenient: bool,
}

impl ResolvedPatch {
    pub fn to_linker(&self) -> aube_linker::Patch {
        aube_linker::Patch {
            text: self.content.clone(),
            file: self.rel.clone(),
            is_lenient: self.is_lenient,
        }
    }
}

/// True when `rel` is a project-relative patch path that stays within
/// the project root. Refuses absolute paths, Windows drive or UNC
/// prefixes, NUL bytes, and any `..` component. Used as a read-side
/// guard so a hostile manifest cannot point the patch loader at
/// arbitrary files (e.g. `/etc/passwd` or `\\server\share\secret`).
pub(crate) fn is_safe_patch_rel(rel: &str) -> bool {
    if rel.is_empty() || rel.contains('\0') {
        return false;
    }
    let p = Path::new(rel);
    if p.is_absolute() || p.has_root() {
        return false;
    }
    // Reject a leading drive letter (`C:foo`) that `is_absolute` does
    // not always catch on the non-Windows host that rendered the
    // lockfile.
    if rel.len() >= 2 && rel.as_bytes()[1] == b':' {
        return false;
    }
    p.components().all(|c| {
        matches!(
            c,
            std::path::Component::Normal(_) | std::path::Component::CurDir
        )
    })
}

/// Validate a `patchedDependencies` key's shape, rejecting only a
/// non-`*` selector that is neither a valid semver range nor an
/// address (pnpm's `PATCH_NON_SEMVER_RANGE`).
/// Every other shape — exact, range, `*`, bare name, and a bun-style
/// `name@github:owner/repo#sha` — is accepted; mapping the key to
/// concrete resolved versions is [`aube_lockfile::patch_groups`]'s job.
/// Kept a thin wrapper so the invalid-range error carries the branded
/// code.
fn validate_patch_key(key: &str) -> Result<()> {
    aube_lockfile::patch_groups::classify_patch_key(key).map_err(|e| {
        miette!(
            code = aube_codes::errors::ERR_AUBE_PATCH_NON_SEMVER_RANGE,
            "{}",
            e.message()
        )
    })?;
    Ok(())
}

/// The same gate under **pnpm's grammar only**, for a key that did not
/// come from bun's field — the branded `pnpm.*` object and this tool's
/// own namespace (`pnpm_patched_dependencies`), plus the workspace yaml.
///
/// `load_declared_patch_paths` merges all of those with bun's into one
/// map and the origin is gone after that, so the check happens here, as
/// each is read. Otherwise bun's source-identity key shape would
/// silently become legal in a pnpm project, which pnpm itself refuses:
/// `groupPatchedDependencies` runs `validRange` on the selector and
/// throws `PATCH_NON_SEMVER_RANGE`.
fn validate_pnpm_patch_key(key: &str) -> Result<()> {
    aube_lockfile::patch_groups::classify_pnpm_patch_key(key).map_err(|e| {
        miette!(
            code = aube_codes::errors::ERR_AUBE_PATCH_NON_SEMVER_RANGE,
            "{}",
            e.message()
        )
    })?;
    Ok(())
}

/// Build the two shapes the linker + GVS-prewarm materializer want,
/// keyed by the CONCRETE resolved `name@version` those stages apply
/// patches by: a `(name@version, content)` content map and a
/// `(name@version, fingerprint)` fold map. The declared keys may be
/// exact (`ms@2.1.3`), a range (`ms@>=2`), a wildcard (`ms@*`), a bare
/// name (`ms`), or a source identity (`pkg@github:owner/repo#sha`, which
/// matches through the exact branch because that string is what the
/// lockfile records as such a package's version); each graph package
/// resolves to at most one patch by pnpm's `getPatchInfo` priority
/// (exact > range > all). An all-exact project resolves each key to its
/// own `name@version`, so the maps are byte-identical to the
/// pre-resolution behavior.
///
/// Two ranges matching one version → [`aube_codes::errors::ERR_AUBE_PATCH_KEY_CONFLICT`];
/// an invalid non-`*` range → [`aube_codes::errors::ERR_AUBE_PATCH_NON_SEMVER_RANGE`].
pub fn load_patches_for_linker(
    cwd: &Path,
    graph: &aube_lockfile::LockfileGraph,
) -> Result<(aube_linker::Patches, BTreeMap<String, String>)> {
    let resolved = load_resolved_patches_cached(cwd, &graph.patched_dependencies)?;
    if graph.stacked_patches.is_empty() {
        return resolve_patches_against_graph(&resolved, graph);
    }
    let mut resolved = BTreeMap::clone(&resolved);
    for (key, files) in &graph.stacked_patches {
        let first = graph.patched_dependencies.get(key);
        // What the project declares itself counts instead of Yarn's.
        let Some(patch) = resolved.get_mut(key).filter(|it| Some(&it.rel) == first) else {
            continue;
        };
        for file in files {
            let next = resolve_patch_entries(cwd, [(key.clone(), file.clone())].into())?;
            for next in next.values() {
                if !patch.content.ends_with('\n') {
                    patch.content.push('\n');
                }
                patch.content.push_str(&next.content);
            }
        }
    }
    resolve_patches_against_graph(&resolved, graph)
}

/// Cache the DISK read of the declared patch set (source key →
/// [`ResolvedPatch`]) per cwd for the process lifetime. The 2-3 link /
/// materialize / prewarm call sites within one install hit the cache on
/// calls 2+ instead of re-walking `patches/` from disk. Resolving the
/// cached set against the graph is cheap and stays out of the cache, so
/// the cache is correctly graph-independent (the same cwd is only ever
/// queried with one graph per install process anyway).
fn load_resolved_patches_cached(
    cwd: &Path,
    lockfile_patched_dependencies: &BTreeMap<String, String>,
) -> Result<std::sync::Arc<BTreeMap<String, ResolvedPatch>>> {
    use std::sync::{Arc, Mutex, OnceLock};
    type CacheKey = (PathBuf, BTreeMap<String, String>);
    #[allow(clippy::type_complexity)]
    static CACHE: OnceLock<
        Mutex<std::collections::HashMap<CacheKey, Arc<BTreeMap<String, ResolvedPatch>>>>,
    > = OnceLock::new();
    let cache = CACHE.get_or_init(|| Mutex::new(std::collections::HashMap::new()));
    // Canonicalize so `cwd` and `cwd.canonicalize()` collapse to one
    // key. Windows `\\?\C:\foo` vs `C:\foo`, Unix `cwd` vs `cwd/.`
    // would otherwise miss the cache. Falls back to the raw path when
    // canonicalize fails (e.g. cwd is the parent of a not-yet-created
    // workspace dir).
    let key = (
        cwd.canonicalize().unwrap_or_else(|_| cwd.to_path_buf()),
        lockfile_patched_dependencies.clone(),
    );
    if let Ok(guard) = cache.lock()
        && let Some(hit) = guard.get(&key)
    {
        return Ok(hit.clone());
    }
    let resolved = Arc::new(load_patches_with_lockfile_entries(
        cwd,
        lockfile_patched_dependencies,
    )?);
    if let Ok(mut guard) = cache.lock() {
        guard.insert(key, resolved.clone());
    }
    Ok(resolved)
}

/// Map every resolved graph package to the declared patch that applies
/// (pnpm's `getPatchInfo` priority), keying the linker's content map
/// and the graph-hash fold map by the concrete `name@version` those
/// stages look up. No `local_source` filter — the linker applies to any
/// `spec_key` match, matching the pre-resolution unfiltered behavior.
fn resolve_patches_against_graph(
    resolved: &BTreeMap<String, ResolvedPatch>,
    graph: &aube_lockfile::LockfileGraph,
) -> Result<(aube_linker::Patches, BTreeMap<String, String>)> {
    let by_version = resolve_patched_by_version(resolved, &graph.packages, patch_names())
        .map_err(map_patch_resolve_err)?;
    let mut patches = aube_linker::Patches::new();
    let mut hashes = BTreeMap::new();
    for (spec, patch) in by_version {
        let patch = patch.to_linker();
        // Folded into the graph hash, so a patched package lives at its own path in the
        // shared store.
        hashes.insert(spec.clone(), patch.fingerprint());
        patches.insert(spec, patch);
    }
    Ok((patches, hashes))
}

/// Brand a patch-group resolution failure with the matching
/// `ERR_AUBE_PATCH_*` code (rewritten to `ERR_NUB_*` by the embedder).
pub(crate) fn map_patch_resolve_err(
    e: aube_lockfile::patch_groups::PatchResolveError,
) -> miette::Report {
    use aube_lockfile::patch_groups::PatchResolveError;
    match e {
        PatchResolveError::InvalidRange(r) => miette!(
            code = aube_codes::errors::ERR_AUBE_PATCH_NON_SEMVER_RANGE,
            "{}",
            r.message()
        ),
        PatchResolveError::Conflict(c) => miette!(
            code = aube_codes::errors::ERR_AUBE_PATCH_KEY_CONFLICT,
            help = c.hint(),
            "{}",
            c.message()
        ),
    }
}

/// Read patch declarations from the project manifest and workspace config
/// without touching their files. Deploy filters this map to each selected
/// importer's closure before validating paths and loading content.
pub(crate) fn load_declared_patch_paths(cwd: &Path) -> Result<BTreeMap<String, String>> {
    let mut entries = BTreeMap::new();
    let manifest_path = cwd.join("package.json");
    if manifest_path.exists() {
        let manifest = aube_manifest::PackageJson::from_path(&manifest_path)
            .map_err(miette::Report::new)
            .wrap_err("failed to read package.json")?;
        entries.extend(manifest.bun_patched_dependencies());
        let pnpm_declared = manifest.pnpm_patched_dependencies();
        for key in pnpm_declared.keys() {
            validate_pnpm_patch_key(key)?;
        }
        entries.extend(pnpm_declared);
    }

    let ws_config = aube_manifest::workspace::WorkspaceConfig::load(cwd)
        .map_err(miette::Report::new)
        .wrap_err("failed to read pnpm-workspace.yaml")?;
    for key in ws_config.patched_dependencies.keys() {
        validate_pnpm_patch_key(key)?;
    }
    entries.extend(ws_config.patched_dependencies);
    Ok(entries)
}

pub(crate) fn resolve_declared_patches(
    cwd: &Path,
    entries: BTreeMap<String, String>,
) -> Result<BTreeMap<String, ResolvedPatch>> {
    resolve_patch_entries(cwd, entries)
}

#[cfg(test)]
fn load_patches(cwd: &Path) -> Result<BTreeMap<String, ResolvedPatch>> {
    load_patches_with_lockfile_entries(cwd, &BTreeMap::new())
}

fn load_patches_with_lockfile_entries(
    cwd: &Path,
    lockfile_patched_dependencies: &BTreeMap<String, String>,
) -> Result<BTreeMap<String, ResolvedPatch>> {
    let mut entries = BTreeMap::new();
    entries.extend(lockfile_patched_dependencies.clone());
    entries.extend(load_declared_patch_paths(cwd)?);
    resolve_patch_entries(cwd, entries)
}

fn resolve_patch_entries(
    cwd: &Path,
    entries: BTreeMap<String, String>,
) -> Result<BTreeMap<String, ResolvedPatch>> {
    let mut out = BTreeMap::new();
    if entries.is_empty() {
        return Ok(out);
    }
    let ignores_failures = patch_setting(
        cwd,
        |yaml| yaml.ignore_patch_failures,
        |manifest| manifest.ignore_patch_failures(),
    );
    for (key, rel) in entries {
        validate_patch_key(&key)?;
        // Refuse absolute paths and `..` traversal in the manifest-
        // declared patch path so a hostile `package.json` cannot
        // coerce `aube install` into reading an arbitrary file off
        // disk. The linker already guards the *apply* side with
        // `is_safe_rel_component`, and mirroring the same check on
        // the *read* side keeps the trust boundary uniform.
        if !is_safe_patch_rel(&rel) {
            return Err(miette!(
                "refusing unsafe patch path for {key}: {rel:?} (absolute, UNC, or contains `..`)"
            ));
        }
        let path = cwd.join(&rel);
        // Read raw bytes and decode lossily, matching pnpm/Node's
        // `fs.readFile(path, 'utf8')`: a patch file with stray non-UTF-8
        // bytes works under pnpm (replaced with U+FFFD) rather than
        // erroring, and the patch *hash* must agree with pnpm's
        // `createHexHashFromFile` for `--frozen-lockfile` parity.
        let raw = std::fs::read(&path).into_diagnostic().map_err(|e| {
            miette!(
                "failed to read patch file {} for {key}: {e}",
                path.display()
            )
        })?;
        let content = String::from_utf8_lossy(&raw).into_owned();
        // The first character of the name can be the `@` of a scope.
        let names_version = key.get(1..).is_some_and(|rest| rest.contains('@'));
        let is_lenient =
            aube_util::engine_context().is_patch_lenient(names_version, ignores_failures);
        out.insert(
            key.clone(),
            ResolvedPatch {
                key,
                path,
                rel,
                content,
                integrity: aube_store::sha512_integrity(&raw),
                is_lenient,
            },
        );
    }
    Ok(out)
}

/// Add or replace an entry in `patchedDependencies`. The entry goes
/// where the package manager that owns the project's lockfile reads
/// it from: a bun-format project gets `package.json`'s top-level
/// `patchedDependencies` (the only location real bun consults — an
/// entry under `pnpm.patchedDependencies` would leave a frozen
/// `bun install` linking unpatched content). Everything else routes
/// through the shared
/// [`aube_manifest::workspace::config_write_target`] rule: workspace
/// yaml when one is present, otherwise `package.json`'s
/// `pnpm`/`aube` namespace. Returns the path that was rewritten so
/// the caller can report it to the user.
pub fn upsert_patched_dependency(cwd: &Path, key: &str, rel_patch_path: &str) -> Result<PathBuf> {
    use aube_manifest::workspace::{ConfigWriteTarget, extend_manifest_map, extend_pnpm_setting};
    let entry = [(key, rel_patch_path.into())];
    // Interop routing by the project's lockfile format. bun reads only
    // the top-level `patchedDependencies`, and pnpm only its own settings — an
    // entry under the `aube` namespace would make the real PM reject the
    // very lockfile we write for it (pnpm:
    // ERR_PNPM_LOCKFILE_CONFIG_MISMATCH) or silently link unpatched
    // content (bun). aube-native projects keep the configured
    // namespace rule below, and so does an embedder that reads none of pnpm's
    // files: an entry there would be declared where the engine ignores it.
    match aube_lockfile::detect_existing_lockfile_kind(cwd) {
        Some(aube_lockfile::LockfileKind::Bun) => {
            return extend_manifest_map(cwd, None, "patchedDependencies", entry)
                .map_err(miette::Report::new)
                .wrap_err("failed to write package.json");
        }
        Some(aube_lockfile::LockfileKind::Pnpm)
            if aube_util::engine_context().read_branded_pnpm_config =>
        {
            let written = extend_pnpm_setting(cwd, "patchedDependencies", entry);
            return written
                .map(|(path, _)| path)
                .map_err(miette::Report::new)
                .wrap_err("failed to write the patch into pnpm's settings");
        }
        _ => {}
    }
    match aube_manifest::workspace::config_write_target(cwd) {
        ConfigWriteTarget::PackageJson => {
            aube_manifest::workspace::edit_setting_map(cwd, "patchedDependencies", |map| {
                map.insert(
                    key.to_string(),
                    serde_json::Value::String(rel_patch_path.to_string()),
                );
            })
            .map_err(miette::Report::new)
            .wrap_err("failed to write package.json")?;
            Ok(cwd.join("package.json"))
        }
        ConfigWriteTarget::WorkspaceYaml(path) => {
            aube_manifest::workspace::upsert_workspace_patched_dependency(
                &path,
                key,
                rel_patch_path,
            )
            .map_err(miette::Report::new)
            .wrap_err_with(|| format!("failed to write {}", path.display()))?;
            Ok(path)
        }
    }
}

/// The manifest/workspace-declared patch config — `(selector → rel
/// path, selector → hash of the patch file's current contents)`
/// — for install's lockfile drift check
/// ([`aube_lockfile::LockfileGraph::check_patched_dependencies_drift`]).
/// Deliberately excludes lockfile-carried entries: drift compares the
/// project's declared intent against what the lockfile recorded.
/// Errors on a declared-but-missing patch file, same as the linker.
pub fn effective_patch_config(
    cwd: &Path,
) -> Result<(BTreeMap<String, String>, BTreeMap<String, RecordedHash>)> {
    let resolved = load_patches_with_lockfile_entries(cwd, &BTreeMap::new())?;
    Ok(paths_and_hashes(&resolved))
}

fn paths_and_hashes(
    resolved: &BTreeMap<String, ResolvedPatch>,
) -> (BTreeMap<String, String>, BTreeMap<String, RecordedHash>) {
    let mut paths = BTreeMap::new();
    let mut hashes = BTreeMap::new();
    for patch in resolved.values() {
        paths.insert(patch.key.clone(), patch.rel.clone());
        hashes.insert(
            patch.key.clone(),
            aube_lockfile::pnpm::patch_hash(&patch.content),
        );
    }
    (paths, hashes)
}

/// In a project whose npm patches packages itself, as 12 and later do, whether it pins
/// such a one. npm began that along with `packageExtensions`, so what says which npm it is
/// for these ([`aube_util::EngineContext::manifest_extensions`]) says it here.
fn npm_with_patches() -> Option<bool> {
    let context = aube_util::engine_context();
    let npm = context.manifest_extensions.as_ref()?;
    (npm.dialect == aube_util::ExtensionDialect::Npm).then_some(npm.is_pinned)
}

/// The name by which the project's patches find a package that has an alias.
pub(crate) fn patch_names() -> PatchNames {
    if npm_with_patches().is_some() {
        PatchNames::Folder
    } else {
        PatchNames::Registry
    }
}

/// What npm 12 records of the patch of each package, by dep path. It patches only what a
/// registry gives it.
fn npm_patches(
    resolved: &BTreeMap<String, ResolvedPatch>,
    graph: &aube_lockfile::LockfileGraph,
) -> Result<BTreeMap<String, aube_lockfile::NpmPatch>> {
    let record = |patch: &ResolvedPatch| aube_lockfile::NpmPatch {
        path: patch.rel.clone(),
        integrity: patch.integrity.clone(),
    };
    let records = resolved.iter().map(|(key, it)| (key.clone(), record(it)));
    let by_version =
        resolve_patched_by_version(&records.collect(), &graph.packages, PatchNames::Folder)
            .map_err(map_patch_resolve_err)?;
    let packages = graph.packages.iter();
    Ok(packages
        .filter(|(_, pkg)| pkg.local_source.is_none())
        .filter_map(|(path, pkg)| Some((path.clone(), pkg.lookup_patch(&by_version)?.1.clone())))
        .collect())
}

/// Whether the patches recorded in `graph`, read from the project's `kind` lockfile, are
/// those of the project. For `frozen` see [`npm_patch_drift`].
pub(crate) fn patch_drift(
    cwd: &Path,
    graph: &aube_lockfile::LockfileGraph,
    kind: aube_lockfile::LockfileKind,
    frozen: bool,
) -> Result<aube_lockfile::DriftStatus> {
    let resolved = load_patches_with_lockfile_entries(cwd, &BTreeMap::new())?;
    if kind.is_npm() {
        return npm_patch_drift(&resolved, graph, frozen);
    }
    let (paths, hashes) = paths_and_hashes(&resolved);
    Ok(graph.check_patched_dependencies_drift(kind, &paths, &hashes))
}

/// `npm ci` compares the patch of each package, its path too.
///
/// An npm before 12 drops the record, and earlier versions of this tool wrote none. So
/// where the project doesn't rule these out, a `frozen` install takes a lockfile without a
/// single one, and the next plain install writes them.
fn npm_patch_drift(
    resolved: &BTreeMap<String, ResolvedPatch>,
    graph: &aube_lockfile::LockfileGraph,
    frozen: bool,
) -> Result<aube_lockfile::DriftStatus> {
    let Some(is_pinned) = npm_with_patches() else {
        return Ok(aube_lockfile::DriftStatus::Fresh);
    };
    let mut packages = graph.packages.values();
    if frozen && !is_pinned && packages.all(|pkg| pkg.npm_patch.is_none()) {
        return Ok(aube_lockfile::DriftStatus::Fresh);
    }
    npm_records_drift(resolved, graph)
}

fn npm_records_drift(
    resolved: &BTreeMap<String, ResolvedPatch>,
    graph: &aube_lockfile::LockfileGraph,
) -> Result<aube_lockfile::DriftStatus> {
    let wanted = npm_patches(resolved, graph)?;
    for (dep_path, pkg) in &graph.packages {
        let (name, recorded) = (pkg.spec_key(), pkg.npm_patch.as_deref());
        let reason = match (recorded, wanted.get(dep_path)) {
            (recorded, wanted) if recorded == wanted => continue,
            (None, _) => format!("the lockfile doesn't record the patch of {name}"),
            (_, None) => format!("package.json no longer has the patch of {name}"),
            _ => format!("the patch of {name} changed since the lockfile was written"),
        };
        return Ok(aube_lockfile::DriftStatus::Stale { reason });
    }
    Ok(aube_lockfile::DriftStatus::Fresh)
}

/// The hashes of [`effective_patch_config`] as the project's pnpm writes them.
pub(crate) fn written_patch_hashes(
    hashes: BTreeMap<String, RecordedHash>,
) -> BTreeMap<String, String> {
    hashes
        .into_iter()
        .map(|(key, hash)| (key, hash.written().to_string()))
        .collect()
}

/// Record the project's patch configuration on a freshly resolved
/// graph so the lockfile writers emit it the way the owning package
/// manager does: pnpm 10's `patchedDependencies: { hash, path }` block
/// plus `(patch_hash=…)` dep-path suffixes, bun's path-form
/// `patchedDependencies` block, npm 12's record in each patched package's
/// entry. The config — Bun's top-level
/// `patchedDependencies`, `pnpm.patchedDependencies` /
/// `aube.patchedDependencies`, then workspace yaml — *replaces*
/// whatever the graph carried: it is the user's intent, and keeping
/// stale lockfile-carried entries would resurrect patches the user
/// just `patch-remove`d. The hash is the one the project's pnpm computes
/// and verifies on a frozen install. `kind` is the format the graph is written in.
pub fn record_patches_on_graph(
    cwd: &Path,
    graph: &mut aube_lockfile::LockfileGraph,
    kind: aube_lockfile::LockfileKind,
) -> Result<()> {
    let resolved = load_patches_with_lockfile_entries(cwd, &BTreeMap::new())?;
    let (mut paths, mut hashes) = paths_and_hashes(&resolved);
    // Surface a range CONFLICT (two ranges matching one resolved
    // version) here at resolve time — the earliest, most uniform gate,
    // matching pnpm's "raise during config grouping". Without it the
    // conflict would only surface later at link / write, and a
    // `--lockfile-only` no-op write could suppress it entirely. An
    // invalid range already errored when the patches were read.
    resolve_patched_by_version(&paths, &graph.packages, patch_names())
        .map_err(map_patch_resolve_err)?;
    let unused = verify_patches_used(cwd, &paths, graph, kind)?;
    // Bun records only the patches that match an installed package.
    if kind == aube_lockfile::LockfileKind::Bun {
        for key in &unused {
            paths.remove(key);
            hashes.remove(key);
        }
    }
    graph.patched_dependencies = paths;
    graph.patched_dependency_hashes = written_patch_hashes(hashes);
    record_npm_patches(&resolved, graph, kind)
}

/// Give each package in `graph` what npm 12 records of its patch, if a lockfile of this
/// `kind` has that in the project.
fn record_npm_patches(
    resolved: &BTreeMap<String, ResolvedPatch>,
    graph: &mut aube_lockfile::LockfileGraph,
    kind: aube_lockfile::LockfileKind,
) -> Result<()> {
    let mut records = if kind.is_npm() && npm_with_patches().is_some() {
        npm_patches(resolved, graph)?
    } else {
        BTreeMap::new()
    };
    for (dep_path, pkg) in &mut graph.packages {
        pkg.npm_patch = records.remove(dep_path).map(Box::new);
    }
    Ok(())
}

/// Complete the patches in `graph`, a lockfile read for a `target` one, that the project at
/// `cwd` declares as well. A `bun.lock` has the path of each, the newer pnpm's lockfile its
/// hash, the older one's both, and npm's has them with the packages. One that only the
/// lockfile or the project has stays as it is, and so does another path, so a frozen install
/// refuses them.
pub(crate) fn complete_recorded_patches(
    cwd: &Path,
    graph: &mut aube_lockfile::LockfileGraph,
    target: aube_lockfile::LockfileKind,
) {
    // A patch that can't be read is the next install's error.
    let Ok(mut resolved) = load_patches_with_lockfile_entries(cwd, &BTreeMap::new()) else {
        return;
    };
    let (paths, hashes) = paths_and_hashes(&resolved);
    let is_from_npm_12 = graph.packages.values().any(|pkg| pkg.npm_patch.is_some());
    let npms = is_from_npm_12.then(|| npm_records_drift(&resolved, graph));
    if let Some(Ok(aube_lockfile::DriftStatus::Fresh)) = npms {
        graph.patched_dependencies = paths;
        graph.patched_dependency_hashes = written_patch_hashes(hashes);
        return;
    }
    let recorded = graph.patched_dependencies.keys();
    let recorded: Vec<String> = recorded
        .chain(graph.patched_dependency_hashes.keys())
        .cloned()
        .collect();
    for key in recorded {
        let (Some(path), Some(hash)) = (paths.get(&key), hashes.get(&key)) else {
            continue;
        };
        let known = graph.patched_dependencies.entry(key.clone());
        if known.or_insert_with(|| path.clone()) == path {
            let known = graph.patched_dependency_hashes.entry(key);
            known.or_insert_with(|| hash.written().to_string());
        }
    }
    resolved.retain(|key, _| {
        let recorded = graph.patched_dependency_hashes.get(key);
        let is_same = |(recorded, hash): (&String, &RecordedHash)| hash.is_either(recorded);
        graph.patched_dependencies.get(key) == paths.get(key)
            && recorded.zip(hashes.get(key)).is_some_and(is_same)
    });
    if let Err(error) = record_npm_patches(&resolved, graph, target) {
        tracing::debug!("npm's records of the patches left out: {error}");
    }
}

/// Reject a `yarn.lock` with patches of the project that its config doesn't declare for the
/// other package managers. `package.json` has these in Yarn's `patch:` ranges, which none of
/// them reads, and an import leaves it as it is.
pub fn refuse_yarn_patches(cwd: &Path, graph: &aube_lockfile::LockfileGraph) -> Result<()> {
    graph
        .check_for_stacked_patches()
        .map_err(|why| miette!("{why}"))?;
    let (declared, _) = effective_patch_config(cwd)?;
    let patches = graph.patched_dependencies.iter();
    let undeclared: Vec<_> = patches
        .filter(|(key, file)| declared.get(*key) != Some(file))
        .map(|(key, file)| format!("{key} ({file})"))
        .collect();
    if undeclared.is_empty() {
        return Ok(());
    }
    Err(miette!(
        "package.json has these patches as Yarn's `patch:` ranges, which pnpm can't read, and \
         an import doesn't change it:\n  {}\nRun `{}` instead. It moves them to \
         patchedDependencies and converts the lockfile.",
        undeclared.join("\n  "),
        aube_util::cmd("pm use pnpm")
    ))
}

/// pnpm's `verifyPatches`: a declared `patchedDependencies` key that
/// matches no installed package fails the install, unless
/// `allowUnusedPatches` downgrades it to a warning. Bun only ever warns.
/// Returns the keys that matched nothing.
///
/// Runs here, at the resolve gate, because that is where pnpm runs it —
/// inside the resolution step, which a warm "lockfile is up to date"
/// install skips entirely (verified against pnpm 10.15.1). Reporting
/// every unused key at once, rather than the first, also matches pnpm,
/// and firing before the graph is handed on keeps the failure ahead of
/// any linking or lockfile write.
fn verify_patches_used(
    cwd: &Path,
    paths: &BTreeMap<String, String>,
    graph: &aube_lockfile::LockfileGraph,
    kind: aube_lockfile::LockfileKind,
) -> Result<Vec<String>> {
    // `bun.lock` has an address for the version of an archive or a git package, and Bun's key
    // for its patch has the same.
    let as_locked = if kind == aube_lockfile::LockfileKind::Bun && !paths.is_empty() {
        let manifest = aube_manifest::PackageJson::from_path(&cwd.join("package.json")).ok();
        manifest.and_then(|it| aube_lockfile::as_locked(cwd, graph, &it, kind).ok())
    } else {
        None
    };
    let unused = aube_lockfile::patch_groups::unused_patch_keys(
        paths.keys().map(String::as_str),
        &as_locked.as_ref().unwrap_or(graph).packages,
        patch_names(),
    )
    // An invalid range is an error where the patches are read; nothing here
    // can add to it.
    .unwrap_or_default();
    let keys: Vec<String> = unused.iter().map(|u| u.source_key.to_string()).collect();
    if keys.is_empty() {
        return Ok(keys);
    }
    // Byte-identical to pnpm's ERR_PNPM_UNUSED_PATCH wording so a user
    // moving between the two reads the same sentence.
    let message = format!("The following patches were not used: {}", keys.join(", "));
    // An alias-named key is the one unused shape with a mechanical fix,
    // so it carries the exact replacement rather than the generic hint.
    let hint = unused
        .iter()
        .find_map(|u| {
            let spelling = u.registry_name_spelling.as_deref()?;
            Some(format!(
                "Patches resolve against a package's registry name, not the npm alias it is \
                 installed as — declare {:?} as {spelling:?}.",
                u.source_key
            ))
        })
        .unwrap_or_else(|| {
            "Either remove them from \"patchedDependencies\" or update them to match packages \
             in your dependencies."
                .to_string()
        });
    let allows_unused = patch_setting(
        cwd,
        |yaml| yaml.allow_unused_patches,
        |manifest| manifest.allow_unused_patches(),
    );
    if kind == aube_lockfile::LockfileKind::Bun || allows_unused.unwrap_or(false) {
        tracing::warn!(
            code = aube_codes::warnings::WARN_AUBE_UNUSED_PATCH,
            "{message} {hint}"
        );
        return Ok(keys);
    }
    Err(miette!(
        code = aube_codes::errors::ERR_AUBE_UNUSED_PATCH,
        help = hint,
        "{message}"
    ))
}

/// A setting for patches, from the two homes pnpm 10 honors it in — the workspace yaml and
/// the manifest. Each reader applies its own brand gating, so a nub-identity project sees
/// only neutral, un-branded config.
fn patch_setting(
    cwd: &Path,
    in_yaml: impl FnOnce(&aube_manifest::workspace::WorkspaceConfig) -> Option<bool>,
    in_manifest: impl FnOnce(&aube_manifest::PackageJson) -> Option<bool>,
) -> Option<bool> {
    let yaml = aube_manifest::workspace::WorkspaceConfig::load(cwd).ok();
    yaml.as_ref().and_then(in_yaml).or_else(|| {
        let manifest = aube_manifest::PackageJson::from_path(&cwd.join("package.json")).ok();
        in_manifest(&manifest?)
    })
}

/// Drop an entry from `patchedDependencies` in whichever file declares
/// it (workspace yaml, Bun's top-level
/// `package.json#patchedDependencies`,
/// `package.json#pnpm.patchedDependencies`,
/// `package.json#aube.patchedDependencies`, or any combination).
/// Returns the files that were rewritten — empty when no location held
/// the entry. Each side peeks before rewriting so the no-op case
/// leaves the file (and any user yaml comments) intact.
pub fn remove_patched_dependency(cwd: &Path, key: &str) -> Result<Vec<PathBuf>> {
    let mut rewritten = Vec::new();
    if let Some(ws_path) = aube_manifest::workspace::workspace_yaml_existing(cwd)
        && aube_manifest::workspace::remove_workspace_patched_dependency(&ws_path, key)
            .map_err(miette::Report::new)
            .wrap_err_with(|| format!("failed to write {}", ws_path.display()))?
    {
        rewritten.push(ws_path);
    }
    let removed_namespaced =
        aube_manifest::workspace::remove_setting_entry(cwd, "patchedDependencies", key)
            .map_err(miette::Report::new)
            .wrap_err("failed to write package.json")?;
    let removed_bun =
        remove_bun_patched_dependency(cwd, key).wrap_err("failed to write package.json")?;
    if removed_namespaced || removed_bun {
        rewritten.push(cwd.join("package.json"));
    }
    Ok(rewritten)
}

fn remove_bun_patched_dependency(cwd: &Path, key: &str) -> Result<bool> {
    let path = cwd.join("package.json");
    if !path.exists() {
        return Ok(false);
    }
    let raw = aube_util::package_json::read(&path)
        .into_diagnostic()
        .map_err(|e| miette!("failed to read {}: {e}", path.display()))?;
    let style = aube_manifest::detect_json_style(&raw);
    let mut value =
        aube_manifest::parse_json::<serde_json::Value>(&path, raw).map_err(miette::Report::new)?;
    let obj = value
        .as_object_mut()
        .ok_or_else(|| miette!("package.json is not an object"))?;
    let before = obj.clone();

    let mut remove_empty_map = false;
    let removed = if let Some(patched) = obj
        .get_mut("patchedDependencies")
        .and_then(serde_json::Value::as_object_mut)
    {
        let removed = patched.shift_remove(key).is_some();
        if removed {
            remove_empty_map = patched.is_empty();
        }
        removed
    } else {
        false
    };
    if remove_empty_map {
        obj.shift_remove("patchedDependencies");
    }
    if *obj == before {
        return Ok(removed);
    }

    let out = aube_manifest::serialize_json_with_style(&value, &style)
        .into_diagnostic()
        .map_err(|e| miette!("failed to serialize {}: {e}", path.display()))?;
    std::fs::write(&path, out)
        .into_diagnostic()
        .map_err(|e| miette!("failed to write {}: {e}", path.display()))?;
    Ok(removed)
}

/// Read every declared `patchedDependencies` entry across both the
/// workspace yaml and `package.json`, with workspace-yaml entries
/// winning on key conflict (same precedence used by `load_patches`).
pub fn read_patched_dependencies(cwd: &Path) -> Result<BTreeMap<String, String>> {
    let mut out = read_package_json_patched_dependencies(cwd)?;
    let ws_config = aube_manifest::workspace::WorkspaceConfig::load(cwd)
        .map_err(miette::Report::new)
        .wrap_err("failed to read workspace yaml")?;
    out.extend(ws_config.patched_dependencies);
    Ok(out)
}

fn read_package_json_patched_dependencies(cwd: &Path) -> Result<BTreeMap<String, String>> {
    let manifest_path = cwd.join("package.json");
    if !manifest_path.exists() {
        return Ok(BTreeMap::new());
    }
    let manifest = aube_manifest::PackageJson::from_path(&manifest_path)
        .map_err(miette::Report::new)
        .wrap_err("failed to read package.json")?;
    let mut out = manifest.bun_patched_dependencies();
    out.extend(manifest.pnpm_patched_dependencies());
    Ok(out)
}

/// Recursively copy `src` into `dst`, following file content but
/// preserving relative layout. Used by `aube patch` to snapshot a
/// package out of the virtual store into both a "source" reference
/// directory and a "user edit" directory.
pub fn copy_dir_all(src: &Path, dst: &Path) -> Result<()> {
    std::fs::create_dir_all(dst)
        .into_diagnostic()
        .map_err(|e| miette!("failed to create {}: {e}", dst.display()))?;
    for entry in std::fs::read_dir(src)
        .into_diagnostic()
        .map_err(|e| miette!("failed to read {}: {e}", src.display()))?
    {
        let entry = entry
            .into_diagnostic()
            .map_err(|e| miette!("failed to read entry under {}: {e}", src.display()))?;
        let ty = entry
            .file_type()
            .into_diagnostic()
            .map_err(|e| miette!("failed to stat {}: {e}", entry.path().display()))?;
        let from = entry.path();
        let to = dst.join(entry.file_name());
        if ty.is_dir() {
            copy_dir_all(&from, &to)?;
        } else if ty.is_symlink() {
            // Skip symlinks — packages we extract from the virtual
            // store can contain `node_modules` symlinks pointing into
            // sibling packages, which we don't want to drag into the
            // patch source dir.
            continue;
        } else {
            std::fs::copy(&from, &to).into_diagnostic().map_err(|e| {
                miette!("failed to copy {} -> {}: {e}", from.display(), to.display())
            })?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validate_accepts_every_supported_key_shape() {
        // The parse-time gate now rejects ONLY a non-`*` invalid range;
        // exact, range, `*`, and bare-name keys all pass. A bun-style
        // source identity passes too — the last two entries are the shape
        // that used to refuse opencode's whole install with
        // ERR_AUBE_PATCH_NON_SEMVER_RANGE.
        for key in [
            "is-positive@3.1.0",
            "@babel/core@7.0.0",
            "sonda",
            "sonda@*",
            "sonda@>=1",
            "ghostty-web@github:anomalyco/ghostty-web#83c0a07",
            "pkg@file:./vendor/pkg",
        ] {
            assert!(validate_patch_key(key).is_ok(), "should accept {key:?}");
        }
        assert!(validate_patch_key("sonda@not-a-range").is_err());
    }

    fn patch_with_content(content: &str) -> ResolvedPatch {
        ResolvedPatch {
            key: "ms@2.1.3".into(),
            path: PathBuf::from("patches/ms@2.1.3.patch"),
            rel: "patches/ms@2.1.3.patch".into(),
            content: content.into(),
            integrity: String::new(),
            is_lenient: false,
        }
    }

    /// `fingerprint` must equal pnpm's `createHexHashFromFile`: sha256
    /// hex of the UTF-8 text. sha256 of `"hello\n"` is the known vector
    /// from pnpm's own crypto.hash tests.
    #[test]
    fn fingerprint_matches_pnpm_sha256_hex() {
        assert_eq!(
            patch_with_content("hello\n").to_linker().fingerprint(),
            "5891b5b522d5df086d0ff0b110fbd9d21bb4fc7163af34d08286a2e846f6be03"
        );
    }

    /// CRLF normalizes to LF before hashing, so a patch authored on
    /// Windows hashes identically to the same patch on POSIX (matches
    /// pnpm's `readNormalizedFile`).
    #[test]
    fn fingerprint_normalizes_crlf_to_lf() {
        assert_eq!(
            patch_with_content("hello\r\n").to_linker().fingerprint(),
            patch_with_content("hello\n").to_linker().fingerprint(),
        );
    }

    /// Bun's source-identity key shape is bun's alone. A key read from
    /// `pnpm.patchedDependencies` goes through the same merged map and
    /// the same permissive classifier, so without a check at the READ
    /// site a pnpm project would silently gain a key shape pnpm itself
    /// refuses (`groupPatchedDependencies` runs `validRange` and throws
    /// `PATCH_NON_SEMVER_RANGE`).
    #[test]
    fn a_pnpm_declared_source_identity_is_refused_where_bun_s_is_taken() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("patches")).unwrap();
        std::fs::write(dir.path().join("patches/p.patch"), "").unwrap();

        std::fs::write(
            dir.path().join("package.json"),
            r#"{"pnpm":{"patchedDependencies":{"is-positive@file:./vendor":"patches/p.patch"}}}"#,
        )
        .unwrap();
        let err = load_declared_patch_paths(dir.path())
            .expect_err("a pnpm-declared source identity must be refused");
        assert_eq!(
            err.code().map(|c| c.to_string()).as_deref(),
            Some(aube_codes::errors::ERR_AUBE_PATCH_NON_SEMVER_RANGE),
        );

        // The identical key under bun's own field is accepted.
        std::fs::write(
            dir.path().join("package.json"),
            r#"{"patchedDependencies":{"is-positive@file:./vendor":"patches/p.patch"}}"#,
        )
        .unwrap();
        let entries =
            load_declared_patch_paths(dir.path()).expect("bun's field carries bun's grammar");
        assert!(entries.contains_key("is-positive@file:./vendor"));
    }

    /// pnpm's `verifyPatches` contract: a declared key that matches no
    /// installed package fails the install, and `allowUnusedPatches`
    /// downgrades exactly that failure to a warning. Bun warns and leaves the
    /// patch out of its lockfile.
    #[test]
    fn unused_patch_key_fails_the_install_unless_allowed() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("patches")).unwrap();
        std::fs::write(dir.path().join("patches/ghost.patch"), "").unwrap();
        // `extra` lands inside the `pnpm` object, after the closing
        // brace of `patchedDependencies`.
        let manifest = |extra: &str| {
            let json = String::from(
                r#"{"pnpm":{"patchedDependencies":{"ghost@1.0.0":"patches/ghost.patch"}"#,
            ) + extra
                + "}}";
            std::fs::write(dir.path().join("package.json"), json).unwrap();
        };
        let mut graph = aube_lockfile::LockfileGraph {
            importers: [(
                ".".to_string(),
                vec![aube_lockfile::DirectDep {
                    name: "is-number".into(),
                    dep_path: "is-number@6.0.0".into(),
                    dep_type: aube_lockfile::DepType::Production,
                    specifier: Some("6.0.0".into()),
                }],
            )]
            .into(),
            packages: [(
                "is-number@6.0.0".to_string(),
                aube_lockfile::LockedPackage {
                    name: "is-number".into(),
                    version: "6.0.0".into(),
                    dep_path: "is-number@6.0.0".into(),
                    ..Default::default()
                },
            )]
            .into(),
            ..Default::default()
        };

        let pnpm = aube_lockfile::LockfileKind::Pnpm;
        manifest("");
        let err = record_patches_on_graph(dir.path(), &mut graph, pnpm)
            .expect_err("an unused patch key must fail the install");
        assert_eq!(
            err.code().map(|c| c.to_string()).as_deref(),
            Some(aube_codes::errors::ERR_AUBE_UNUSED_PATCH),
            "wrong error for an unused patch key: {err:?}"
        );

        manifest(r#","allowUnusedPatches":true"#);
        record_patches_on_graph(dir.path(), &mut graph, pnpm)
            .expect("allowUnusedPatches must downgrade the failure to a warning");

        std::fs::write(
            dir.path().join("package.json"),
            r#"{"patchedDependencies":{
                "ghost@1.0.0":"patches/ghost.patch","is-number@6.0.0":"patches/ghost.patch"}}"#,
        )
        .unwrap();
        record_patches_on_graph(dir.path(), &mut graph, aube_lockfile::LockfileKind::Bun)
            .expect("an unused patch is a warning in a Bun project");
        assert_eq!(
            graph.patched_dependencies.keys().collect::<Vec<_>>(),
            ["is-number@6.0.0"]
        );
    }

    #[test]
    fn upsert_writes_to_yaml_when_one_exists() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("package.json"), "{}\n").unwrap();
        std::fs::write(
            dir.path().join("pnpm-workspace.yaml"),
            "packages:\n  - 'pkgs/*'\n",
        )
        .unwrap();
        let written =
            upsert_patched_dependency(dir.path(), "a@1.0.0", "patches/a@1.0.0.patch").unwrap();
        assert_eq!(written, dir.path().join("pnpm-workspace.yaml"));
    }

    #[test]
    fn upsert_writes_to_package_json_when_no_yaml() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("package.json"), "{}\n").unwrap();
        let written =
            upsert_patched_dependency(dir.path(), "a@1.0.0", "patches/a@1.0.0.patch").unwrap();
        assert_eq!(written, dir.path().join("package.json"));
    }

    #[test]
    fn upsert_writes_to_aube_namespace_when_no_pnpm_in_manifest() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("package.json"), "{}\n").unwrap();
        upsert_patched_dependency(dir.path(), "a@1.0.0", "patches/a@1.0.0.patch").unwrap();
        let manifest = std::fs::read_to_string(dir.path().join("package.json")).unwrap();
        assert!(
            manifest.contains("\"aube\""),
            "expected aube namespace, got:\n{manifest}"
        );
        assert!(
            !manifest.contains("\"pnpm\""),
            "should not introduce pnpm namespace, got:\n{manifest}"
        );
        assert!(manifest.contains("\"patchedDependencies\""));
    }

    #[test]
    fn load_reads_bun_top_level_patched_dependencies() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("patches")).unwrap();
        std::fs::write(
            dir.path().join("package.json"),
            r#"{
  "patchedDependencies": {
    "is-number@7.0.0": "patches/is-number.patch"
  }
}
"#,
        )
        .unwrap();
        std::fs::write(
            dir.path().join("patches/is-number.patch"),
            "diff --git a/index.js b/index.js\n",
        )
        .unwrap();

        let patches = load_patches(dir.path()).unwrap();
        assert_eq!(
            patches
                .get("is-number@7.0.0")
                .map(|p| p.path.strip_prefix(dir.path()).unwrap()),
            Some(Path::new("patches/is-number.patch"))
        );
    }

    #[test]
    fn bun_patch_writers_preserve_the_manifest_style() {
        // The `bun.lock` is what selects the two writers under test:
        // `extend_manifest_map` and
        // `remove_bun_patched_dependency`. Without a lockfile the upsert
        // takes the `config_write_target` → `edit_setting_map` path instead,
        // which `edits.rs` already covers.
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("bun.lock"), "{}").unwrap();
        let manifest = dir.path().join("package.json");
        std::fs::write(&manifest, "{\r\n\t\"name\": \"x\"\r\n}").unwrap();

        upsert_patched_dependency(dir.path(), "a@1.0.0", "patches/a@1.0.0.patch").unwrap();
        let raw = std::fs::read_to_string(&manifest).unwrap();
        // The bun arm writes the un-branded top-level field — proof the
        // routing reached the writer under test, not `edit_setting_map`.
        let parsed: serde_json::Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(
            parsed["patchedDependencies"]["a@1.0.0"],
            "patches/a@1.0.0.patch"
        );
        assert!(raw.starts_with("{\r\n\t\"name\""), "style lost:\n{raw:?}");
        assert!(
            !raw.contains("\n  \""),
            "reindented to two spaces:\n{raw:?}"
        );
        assert!(raw.ends_with('}'), "trailing newline added:\n{raw:?}");

        remove_patched_dependency(dir.path(), "a@1.0.0").unwrap();
        let raw = std::fs::read_to_string(&manifest).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&raw).unwrap();
        assert!(parsed["patchedDependencies"].is_null());
        assert!(raw.starts_with("{\r\n\t\"name\""), "style lost:\n{raw:?}");
        assert!(
            !raw.contains("\n  \""),
            "reindented to two spaces:\n{raw:?}"
        );
        assert!(raw.ends_with('}'), "trailing newline added:\n{raw:?}");
    }

    #[test]
    fn upsert_collapses_shadow_when_other_namespace_holds_stale_entry() {
        // A pnpm-aware tool can add a `pnpm` namespace after aube has
        // already populated `aube.patchedDependencies`. Without the
        // merge-and-collapse below, the next `aube patch-commit` would
        // write to `pnpm.patchedDependencies` while the stale
        // `aube.patchedDependencies.<key>` entry shadowed it on read
        // (aube.* wins on conflict). Pin the post-write invariant:
        // exactly one namespace holds the entry.
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("package.json"),
            "{\"aube\":{\"patchedDependencies\":{\"a@1.0.0\":\"patches/old.patch\"}},\"pnpm\":{\"someKey\":1}}\n",
        )
        .unwrap();
        upsert_patched_dependency(dir.path(), "a@1.0.0", "patches/new.patch").unwrap();
        let raw = std::fs::read_to_string(dir.path().join("package.json")).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&raw).unwrap();
        // Entry migrated to pnpm.patchedDependencies, with the new value.
        assert_eq!(
            parsed["pnpm"]["patchedDependencies"]["a@1.0.0"],
            "patches/new.patch"
        );
        // Stale aube.patchedDependencies entry is gone — no shadow.
        assert!(parsed["aube"]["patchedDependencies"].is_null());
        // The user's other pnpm config is preserved.
        assert_eq!(parsed["pnpm"]["someKey"], 1);
    }

    #[test]
    fn upsert_writes_to_pnpm_namespace_when_pnpm_already_present() {
        let dir = tempfile::tempdir().unwrap();
        // User already has a pnpm-namespaced setting (allowBuilds);
        // a new patch should land in the same pnpm bucket so we don't
        // fragment their config across two namespaces.
        std::fs::write(
            dir.path().join("package.json"),
            "{\"pnpm\":{\"allowBuilds\":{\"esbuild\":true}}}\n",
        )
        .unwrap();
        upsert_patched_dependency(dir.path(), "a@1.0.0", "patches/a@1.0.0.patch").unwrap();
        let manifest = std::fs::read_to_string(dir.path().join("package.json")).unwrap();
        assert!(manifest.contains("\"pnpm\""));
        assert!(
            !manifest.contains("\"aube\""),
            "should not introduce aube namespace alongside pnpm: {manifest}"
        );
        // The patch entry must be inside pnpm.
        let parsed: serde_json::Value = serde_json::from_str(&manifest).unwrap();
        assert!(parsed["pnpm"]["patchedDependencies"]["a@1.0.0"].is_string());
    }

    #[test]
    fn remove_deletes_bun_top_level_patched_dependency() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("package.json"),
            r#"{
  "patchedDependencies": {
    "a@1.0.0": "patches/a.patch",
    "b@2.0.0": "patches/b.patch"
  }
}
"#,
        )
        .unwrap();

        let rewritten = remove_patched_dependency(dir.path(), "a@1.0.0").unwrap();
        assert_eq!(rewritten, vec![dir.path().join("package.json")]);
        let parsed: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(dir.path().join("package.json")).unwrap(),
        )
        .unwrap();
        assert!(parsed["patchedDependencies"]["a@1.0.0"].is_null());
        assert_eq!(parsed["patchedDependencies"]["b@2.0.0"], "patches/b.patch");
    }

    #[test]
    fn remove_drops_empty_bun_top_level_patched_dependencies() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("package.json"),
            r#"{
  "patchedDependencies": {
    "a@1.0.0": "patches/a.patch"
  }
}
"#,
        )
        .unwrap();

        remove_patched_dependency(dir.path(), "a@1.0.0").unwrap();
        let parsed: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(dir.path().join("package.json")).unwrap(),
        )
        .unwrap();
        assert!(parsed["patchedDependencies"].is_null());
    }

    #[test]
    fn remove_leaves_empty_bun_top_level_map_when_key_missing() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("package.json"),
            "{\n  \"patchedDependencies\": {}\n}\n",
        )
        .unwrap();

        let rewritten = remove_patched_dependency(dir.path(), "missing@9.9.9").unwrap();
        assert!(rewritten.is_empty());
        assert_eq!(
            std::fs::read_to_string(dir.path().join("package.json")).unwrap(),
            "{\n  \"patchedDependencies\": {}\n}\n"
        );
    }

    #[test]
    fn remove_reads_bom_prefixed_package_json() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("package.json"),
            "\u{feff}{\n  \"patchedDependencies\": {\n    \"a@1.0.0\": \"patches/a.patch\"\n  }\n}\n",
        )
        .unwrap();

        let rewritten = remove_patched_dependency(dir.path(), "a@1.0.0").unwrap();
        assert_eq!(rewritten, vec![dir.path().join("package.json")]);
        let parsed: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(dir.path().join("package.json")).unwrap(),
        )
        .unwrap();
        assert!(parsed["patchedDependencies"].is_null());
    }

    #[test]
    fn load_reads_lockfile_patched_dependencies() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".yarn/patches")).unwrap();
        std::fs::write(
            dir.path().join(".yarn/patches/is-number.patch"),
            "diff --git a/index.js b/index.js\n",
        )
        .unwrap();

        // A lockfile-carried patch entry is merged into the declared set
        // (keyed by the verbatim source key). Resolving it against a graph
        // is covered by `aube_lockfile::patch_groups` unit tests.
        let resolved = load_patches_with_lockfile_entries(
            dir.path(),
            &BTreeMap::from([(
                "is-number@7.0.0".to_string(),
                ".yarn/patches/is-number.patch".to_string(),
            )]),
        )
        .unwrap();

        let entry = resolved.get("is-number@7.0.0").expect("entry present");
        assert_eq!(entry.content, "diff --git a/index.js b/index.js\n");
        assert_eq!(entry.rel, ".yarn/patches/is-number.patch");
    }

    #[test]
    fn remove_returns_each_rewritten_file() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("package.json"),
            "{\"pnpm\":{\"patchedDependencies\":{\"a@1.0.0\":\"patches/a@1.0.0.patch\"}}}\n",
        )
        .unwrap();
        std::fs::write(
            dir.path().join("pnpm-workspace.yaml"),
            "patchedDependencies:\n  \"a@1.0.0\": patches/a@1.0.0.patch\n",
        )
        .unwrap();
        let rewritten = remove_patched_dependency(dir.path(), "a@1.0.0").unwrap();
        let names: Vec<String> = rewritten
            .iter()
            .filter_map(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()))
            .collect();
        assert_eq!(names, vec!["pnpm-workspace.yaml", "package.json"]);
    }

    #[test]
    fn remove_returns_empty_when_neither_file_holds_key() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("package.json"), "{}\n").unwrap();
        std::fs::write(
            dir.path().join("pnpm-workspace.yaml"),
            "packages:\n  - 'pkgs/*'\n",
        )
        .unwrap();
        let rewritten = remove_patched_dependency(dir.path(), "missing@9.9.9").unwrap();
        assert!(rewritten.is_empty());
    }
}
