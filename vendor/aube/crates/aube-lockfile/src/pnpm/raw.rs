use crate::{
    BundledDeclaration, GitSource, LocalSource, LockedPackage, PeerDepMeta, RemoteTarballSource,
    ResolutionSettings,
};
use aube_manifest::BundledDependencies;
use aube_util::overrides::OverrideMap;
use aube_util::pkg::PlainRanges;
use serde::Deserialize;
use serde_json::Value;
use std::collections::BTreeMap;

/// Parse `pnpm-lock.yaml` content, tolerating pnpm v11's multi-document
/// layout.
///
/// pnpm v11 splits the lockfile into two YAML documents: a bootstrap
/// document that tracks pnpm's own `packageManagerDependencies` /
/// `configDependencies`, and the "real" project lockfile (with the
/// workspace's `dependencies` / `devDependencies`, `settings`,
/// `catalogs`, `overrides`, `patchedDependencies`, etc.). We want the
/// second one. Heuristic: score every parseable document by
/// project-lockfile signal (real importer deps + settings/catalogs/
/// overrides + packages/snapshots count) and take the highest. If only
/// one document is present (pnpm v9/v10 and older) this reduces to the
/// previous single-document parse.
pub(super) fn parse_raw_lockfile(content: &str) -> Result<RawPnpmLockfile, yaml_serde::Error> {
    // Fast path: the purpose-built subset parser handles the common
    // single-document pnpm shape directly off the bytes. It returns
    // `None` for anything outside the recognized subset (multi-doc
    // streams, flow constructs it doesn't model, unexpected indent),
    // and we fall through to the general serde parser below — so
    // behavior is preserved by construction.
    if let Some(raw) = super::subset::try_parse(content) {
        return Ok(raw);
    }
    parse_raw_lockfile_serde(content)
}

/// Benchmark helper: cheap fingerprint of a parsed lockfile so the
/// bench's black-box has something to consume. Gated with the bench
/// shims it feeds.
#[cfg(feature = "bench")]
pub(super) fn __bench_counts(raw: &RawPnpmLockfile) -> (usize, usize, usize) {
    (raw.packages.len(), raw.snapshots.len(), raw.importers.len())
}

/// Outcome of comparing the subset fast path against the serde path for
/// one lockfile. Used only by the differential test harness.
#[cfg(test)]
pub(super) enum SubsetDiff {
    /// Subset parser produced a structurally-identical result.
    Match,
    /// Subset parser declined (returned `None`) — an acceptable
    /// fallback to serde, never a bug.
    Declined,
    /// Subset parser accepted but produced a DIFFERENT result than
    /// serde — a silent wrong parse. This is the only real bug. Carries
    /// the two `{:#?}` renderings for a self-debugging assert message.
    Divergence { subset: String, serde: String },
}

/// Differential check for ONE lockfile: parse it both ways and classify
/// the outcome. Equality is compared via the `Debug` rendering — the raw
/// types are `Deserialize`-only (no `PartialEq`), and two structurally
/// equal values produce byte-identical `{:#?}` output, so this is an
/// exact structural comparison without an intrusive derive. The serde
/// path here is the SINGLE-document `yaml_serde::from_str` (not the
/// scoring multi-doc wrapper): the subset parser declines multi-document
/// streams up front, so for any input it accepts the two must agree on
/// the single-document parse.
#[cfg(test)]
pub(super) fn diff_subset_vs_serde(content: &str) -> SubsetDiff {
    let Some(subset) = super::subset::try_parse(content) else {
        return SubsetDiff::Declined;
    };
    let serde: RawPnpmLockfile = match yaml_serde::from_str(content) {
        Ok(v) => v,
        // Subset accepted but serde itself errors: the subset path must
        // never accept input the serde path rejects (it would change the
        // error surface). Treat as a divergence so the harness flags it.
        Err(e) => {
            return SubsetDiff::Divergence {
                subset: format!("{subset:#?}"),
                serde: format!("<serde error: {e}>"),
            };
        }
    };
    let s = format!("{subset:#?}");
    let d = format!("{serde:#?}");
    if s == d {
        SubsetDiff::Match
    } else {
        SubsetDiff::Divergence {
            subset: s,
            serde: d,
        }
    }
}

/// The original serde/`yaml_serde` parse path. Retained verbatim as the
/// fallback for inputs the subset parser declines, and exercised
/// directly by the parse benchmark for an old-vs-new comparison.
pub(super) fn parse_raw_lockfile_serde(
    content: &str,
) -> Result<RawPnpmLockfile, yaml_serde::Error> {
    // Hard cap on documents inspected. pnpm v11 emits exactly two;
    // anything beyond a handful is pathological. This also guards
    // against malformed YAML that puts
    // `yaml_serde::Deserializer::from_str`'s iterator into an
    // infinite-yield state — `test_parse_invalid_yaml` tripped that
    // mode on Windows CI with an unbounded loop.
    const MAX_DOCUMENTS: usize = 16;

    let mut best: Option<(u64, RawPnpmLockfile)> = None;
    let mut first_err: Option<yaml_serde::Error> = None;
    for (idx, doc) in yaml_serde::Deserializer::from_str(content)
        .enumerate()
        .take(MAX_DOCUMENTS)
    {
        match Option::<RawPnpmLockfile>::deserialize(doc) {
            // An empty document, as behind a last `---`.
            Ok(None) => {}
            Ok(Some(raw)) => {
                let score = project_lockfile_score(&raw);
                best = match best {
                    Some((prev, _)) if prev >= score => best,
                    _ => Some((score, raw)),
                };
            }
            Err(e) => {
                // Log the first per-document failure and stop. A malformed document
                // typically puts yaml_serde's iterator into a state
                // where further iteration is either more garbage or an
                // infinite loop (see `test_parse_invalid_yaml`). The
                // returned error is the first failure, which is both
                // most explanatory and the only one we actually
                // observed.
                tracing::debug!("pnpm-lock.yaml document {idx} failed to parse: {e}");
                first_err = Some(e);
                break;
            }
        }
    }
    match (best, first_err) {
        // Also when an earlier document parsed: pnpm 11+ leads with an env
        // document, and taking that one for the project's would drop every
        // dependency of a project document Git left conflicted.
        (_, Some(e)) => Err(e),
        (Some((_, raw)), None) => Ok(raw),
        // No documents at all — defer to the single-doc parser so the
        // error surface matches what callers saw before.
        (None, None) => yaml_serde::from_str(content),
    }
}

/// Score for picking the "main" document out of a multi-document
/// `pnpm-lock.yaml`. Weighted so a document with real importer
/// dependencies beats one with only `packageManagerDependencies`
/// (pnpm v11's bootstrap doc has the latter but no regular deps).
pub(super) fn project_lockfile_score(raw: &RawPnpmLockfile) -> u64 {
    let importer_dep_count: usize = raw
        .importers
        .values()
        .map(|i| {
            i.dependencies.as_ref().map(|m| m.len()).unwrap_or(0)
                + i.dev_dependencies.as_ref().map(|m| m.len()).unwrap_or(0)
                + i.optional_dependencies
                    .as_ref()
                    .map(|m| m.len())
                    .unwrap_or(0)
        })
        .sum();
    let mut score = importer_dep_count as u64 * 1000;
    if raw.settings.is_some() {
        score += 100;
    }
    if raw.catalogs.as_ref().is_some_and(|c| !c.is_empty()) {
        score += 100;
    }
    if raw.overrides.as_ref().is_some_and(|o| !o.is_empty()) {
        score += 100;
    }
    score += raw.packages.len() as u64;
    score += raw.snapshots.len() as u64;
    score
}

// -- Raw serde types for pnpm-lock.yaml v9 (deserialization) --

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct RawPnpmLockfile {
    pub(super) lockfile_version: yaml_serde::Value,
    #[serde(default)]
    pub(super) settings: Option<RawSettings>,
    #[serde(default)]
    pub(super) overrides: Option<OverrideMap>,
    /// `sha256-` prefixed `object-hash` of the effective
    /// `packageExtensions`. Round-tripped verbatim so a parse/write
    /// cycle preserves the value pnpm wrote and drift detection can
    /// compare it against a freshly computed hash.
    #[serde(default)]
    pub(super) package_extensions_checksum: Option<String>,
    /// `sha256-` prefixed hash of the local pnpmfile contents.
    /// Round-tripped verbatim alongside `package_extensions_checksum`.
    #[serde(default)]
    pub(super) pnpmfile_checksum: Option<String>,
    #[serde(default)]
    pub(super) catalogs: Option<BTreeMap<String, BTreeMap<String, RawCatalogEntry>>>,
    /// pnpm v9+ top-level `patchedDependencies:` block. Map of
    /// `pkg@version` selector → patch entry (pnpm uses a nested
    /// `{ path, hash }` object, but we only model the path string
    /// on the shared graph). Round-tripped verbatim so a parse/
    /// write cycle doesn't drop user patches.
    #[serde(default)]
    pub(super) patched_dependencies: Option<BTreeMap<String, RawPatchedDependency>>,
    #[serde(default)]
    pub(super) ignored_optional_dependencies: Option<Vec<String>>,
    /// Pre-v9 root-level dependency blocks. pnpm v5/v6 listed the root
    /// importer's deps at the document root; v9 moved them under
    /// `importers:`. No v9+ document carries them (pnpm v11's bootstrap
    /// doc keeps `packageManagerDependencies` *under* an importer), so
    /// their presence identifies a pre-v9 body whatever the declared
    /// `lockfileVersion` says. Only presence matters, so the values
    /// stay opaque — nothing reads them back.
    #[serde(default)]
    pub(super) dependencies: Option<yaml_serde::Value>,
    #[serde(default)]
    pub(super) dev_dependencies: Option<yaml_serde::Value>,
    #[serde(default)]
    pub(super) optional_dependencies: Option<yaml_serde::Value>,
    /// pnpm v5's root-level `specifiers:` block, the v5 counterpart to
    /// the blocks above.
    #[serde(default)]
    pub(super) specifiers: Option<yaml_serde::Value>,
    #[serde(default)]
    pub(super) importers: BTreeMap<String, RawImporter>,
    #[serde(default)]
    pub(super) packages: BTreeMap<String, RawPackageInfo>,
    #[serde(default)]
    pub(super) snapshots: BTreeMap<String, RawSnapshot>,
    #[serde(default)]
    pub(super) time: Option<BTreeMap<String, String>>,
}

/// pnpm's `patchedDependencies` lockfile value. Two on-disk shapes
/// both exist across the v9 range and the reader accepts either:
///
/// - **Bare hash string** — what the current pnpm CLI writes
///   (`graceful-fs@4.2.11: 68ebc232…`). The value is the per-file
///   sha256 hex of the patch, *not* a path.
/// - **`{ hash, path }` object** — written by earlier pnpm 9.x. pnpm
///   migrates it to the bare `.hash` string on read
///   (`migratePatchedDependencies`), so the hash is the authoritative
///   field; the path is informational and not carried into drift.
///
/// Both forms decode to a hash (and, for the object form, a path).
/// The hash lands in the graph's `patched_dependency_hashes` map; the
/// path map stays empty for pnpm lockfiles, because pnpm records no
/// path in the current form and drift/linking derive the path from the
/// manifest/workspace declaration instead. Preserving the hash is what
/// lets the writer retain `(patch_hash=…)` package identities on a pure
/// lockfile conversion, where no patch file is on disk to re-hash.
#[derive(Debug, Deserialize)]
#[serde(untagged)]
pub(super) enum RawPatchedDependency {
    Hash(String),
    Object {
        #[serde(default)]
        path: Option<String>,
        #[serde(default)]
        hash: Option<String>,
    },
}

impl RawPatchedDependency {
    /// `(optional path, optional hash)`. The bare-string form carries
    /// only a hash; the legacy object form may also carry a path, and
    /// tolerates a missing `hash` (a hand-written or third-party entry)
    /// rather than failing the whole lockfile parse.
    pub(super) fn into_path_and_hash(self) -> (Option<String>, Option<String>) {
        match self {
            RawPatchedDependency::Hash(h) => (None, Some(h)),
            RawPatchedDependency::Object { path, hash } => (path, hash),
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct RawSettings {
    #[serde(default)]
    pub(super) auto_install_peers: Option<bool>,
    #[serde(default)]
    pub(super) exclude_links_from_lockfile: Option<bool>,
    #[serde(default)]
    pub(super) dedupe_peers: Option<bool>,
    #[serde(default)]
    pub(super) add_missing_peer_types: Option<bool>,
    #[serde(default)]
    pub(super) peers_suffix_max_length: Option<u64>,
    #[serde(default)]
    pub(super) inject_workspace_packages: Option<bool>,
    #[serde(default)]
    pub(super) auto_dedupe: Option<bool>,
    #[serde(default)]
    pub(super) dedupe_injected_deps: Option<bool>,
    #[serde(default)]
    pub(super) dedupe_peer_dependents: Option<bool>,
    #[serde(default)]
    pub(super) link_workspace_packages: Option<Value>,
    #[serde(default)]
    pub(super) lockfile_include_tarball_url: Option<bool>,
}

impl RawSettings {
    /// `None` unless every one is there, in a value known here.
    pub(super) fn resolution(&self) -> Option<ResolutionSettings> {
        let recorded = self.link_workspace_packages.as_ref()?;
        Some(ResolutionSettings {
            auto_dedupe: self.auto_dedupe?,
            dedupe_injected_deps: self.dedupe_injected_deps?,
            dedupe_peer_dependents: self.dedupe_peer_dependents?,
            plain_ranges: [
                PlainRanges::Registry,
                PlainRanges::Projects,
                PlainRanges::ProjectsDeep,
            ]
            .into_iter()
            .find(|plain_ranges| link_workspace_packages(*plain_ranges) == *recorded)?,
        })
    }
}

/// `linkWorkspacePackages` as the header records it.
pub(super) fn link_workspace_packages(plain_ranges: PlainRanges) -> Value {
    match plain_ranges {
        PlainRanges::Registry => Value::Bool(false),
        PlainRanges::Members | PlainRanges::Projects => Value::Bool(true),
        PlainRanges::ProjectsDeep => Value::String("deep".to_string()),
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct RawImporter {
    pub(super) dependencies: Option<BTreeMap<String, RawDepSpec>>,
    pub(super) dependencies_meta: Option<Value>,
    pub(super) dev_dependencies: Option<BTreeMap<String, RawDepSpec>>,
    pub(super) link_directory: Option<Value>,
    pub(super) optional_dependencies: Option<BTreeMap<String, RawDepSpec>>,
    pub(super) publish_directory: Option<Value>,
    pub(super) skipped_optional_dependencies: Option<BTreeMap<String, RawDepSpec>>,
}

#[derive(Debug, Deserialize)]
pub(super) struct RawDepSpec {
    pub(super) specifier: String,
    pub(super) version: String,
}

#[derive(Debug, Deserialize)]
pub(super) struct RawCatalogEntry {
    pub(super) specifier: String,
    pub(super) version: String,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct RawPackageInfo {
    pub(super) resolution: Option<Resolution>,
    // Legacy packages (e.g. cordova plugins) carry a nested `cordovaDependencies`
    // map under `engines`, which pnpm preserves verbatim; the writer writes the
    // string-valued entries ([`aube_manifest::Engines::iter`]).
    #[serde(default)]
    pub(super) engines: aube_manifest::Engines,
    pub(super) peer_dependencies: Option<BTreeMap<String, String>>,
    pub(super) peer_dependencies_meta: Option<BTreeMap<String, RawPeerDepMeta>>,
    /// As pnpm copies them from the package: `os: darwin` stays a string.
    #[serde(default)]
    pub(super) os: aube_manifest::Platform,
    #[serde(default)]
    pub(super) cpu: aube_manifest::Platform,
    #[serde(default)]
    pub(super) libc: aube_manifest::Platform,
    #[serde(default)]
    pub(super) has_bin: bool,
    /// Registry deprecation message pnpm records on a `packages:` entry
    /// (`deprecated: <reason>`). Round-tripped so a parse/write cycle
    /// keeps the field pnpm wrote; carried on the shared graph via
    /// `LockedPackage::extra_meta["deprecated"]`.
    #[serde(default)]
    pub(super) deprecated: Option<String>,
    /// pnpm records the declared `bundledDependencies` here: the names, or
    /// `true`. Nub recorded the names on the snapshot before.
    #[serde(default)]
    pub(super) bundled_dependencies: Option<BundledDependencies>,
    /// Paired writer field. See `WritablePackageInfo::alias_of`. `None`
    /// for ordinary (non-aliased) packages.
    #[serde(default)]
    pub(super) alias_of: Option<String>,
    /// pnpm emits `version: <semver>` on `packages:` entries whose dep-path
    /// key is a URL (remote tarball, git) rather than a bare semver —
    /// that way the key stays unique (one URL, one entry) while the real
    /// semver is still recorded for tooling. None for ordinary registry
    /// entries, where the version lives in the dep-path key itself.
    #[serde(default)]
    pub(super) version: Option<String>,
}

impl RawPackageInfo {
    /// Everything a package's `packages:` and `snapshots:` entries record
    /// about it besides its key, source and dependencies. Importer-declared
    /// git / tarball / `file:` packages and snapshot-keyed ones are built in
    /// two places, and both start from this.
    pub(super) fn recorded(info: Option<&Self>, snapshot: Option<&RawSnapshot>) -> LockedPackage {
        let declared = info.and_then(|info| info.bundled_dependencies.as_ref());
        // Lockfiles written before Nub put the list where pnpm does have it
        // on the snapshot.
        let bundled_dependencies = match declared {
            Some(BundledDependencies::List(names)) => names.clone(),
            _ => snapshot
                .and_then(|snapshot| snapshot.bundled_dependencies.clone())
                .unwrap_or_default(),
        };
        let mut recorded = LockedPackage {
            bundled_dependencies,
            bundled_dependencies_declared: BundledDeclaration::of(declared),
            optional: snapshot.and_then(|s| s.optional).unwrap_or(false),
            transitive_peer_dependencies: snapshot
                .and_then(|s| s.transitive_peer_dependencies.clone())
                .unwrap_or_default(),
            ..Default::default()
        };
        let Some(info) = info else {
            return recorded;
        };
        recorded.peer_dependencies = info.peer_dependencies.clone().unwrap_or_default();
        recorded.peer_dependencies_meta = info
            .peer_dependencies_meta
            .iter()
            .flatten()
            .map(|(name, meta)| {
                let optional = meta.optional;
                (name.clone(), PeerDepMeta { optional })
            })
            .collect();
        recorded.os = info.os.clone();
        recorded.cpu = info.cpu.clone();
        recorded.libc = info.libc.clone();
        recorded.engines = info.engines.clone();
        // pnpm's lockfile only stores `hasBin: true/false` (no paths);
        // reconstruct an opaque single-entry map on parse so
        // `!bin.is_empty()` stays equivalent to `hasBin`, then let
        // downstream writers fill in real paths when they have them.
        // The map key + value are placeholders — writers that care
        // about bin names (bun) read from richer sources.
        if info.has_bin {
            recorded.bin.insert(String::new(), String::new());
        }
        // Aube-specific extension (see `WritablePackageInfo::alias_of`)
        // — ordinary pnpm lockfiles never carry it, so this stays
        // `None` on pnpm-authored input and round-trips the resolver-
        // emitted value for aliased packages.
        recorded.alias_of = info.alias_of.clone();
        // pnpm records a registry `deprecated:` reason on package
        // entries; stash it on the generic meta map so the writer can
        // re-emit it (matching how bun round-trips the same field).
        if let Some(reason) = &info.deprecated {
            recorded
                .extra_meta
                .insert("deprecated".to_string(), reason.clone().into());
        }
        recorded
    }
}

#[derive(Debug, Clone, Deserialize)]
pub(super) struct RawPeerDepMeta {
    #[serde(default)]
    pub(super) optional: bool,
}

#[derive(Debug, Deserialize)]
pub(super) struct Resolution {
    pub(super) integrity: Option<String>,
    #[serde(default, rename = "gitHosted")]
    pub(super) git_hosted: bool,
    #[serde(default)]
    pub(super) directory: Option<String>,
    #[serde(default)]
    pub(super) tarball: Option<String>,
    #[serde(default)]
    pub(super) commit: Option<String>,
    #[serde(default)]
    pub(super) repo: Option<String>,
    #[serde(default, rename = "type")]
    #[allow(dead_code)]
    pub(super) type_: Option<String>,
    /// pnpm `&path:/<sub>` selector for git deps. Newer pnpm
    /// (>= v9.x) emits this on the resolution block in addition to
    /// encoding it in the snapshot key.
    #[serde(default, deserialize_with = "deserialize_subpath")]
    pub(super) path: Option<String>,
    /// pnpm 10.14+ `type: variations` resolution (runtime pins like
    /// `node@runtime:24.4.1`): one downloadable artifact per platform.
    /// `None` for every ordinary package resolution.
    #[serde(default)]
    pub(super) variants: Option<Vec<RawRuntimeVariant>>,
}

/// One entry of a `variations` resolution's `variants:` list —
/// pnpm's `PlatformAssetResolution` (a binary artifact plus the
/// platform targets it serves).
#[derive(Debug, Deserialize)]
pub(super) struct RawRuntimeVariant {
    pub(super) targets: Vec<RawRuntimeTarget>,
    pub(super) resolution: RawBinaryResolution,
}

#[derive(Debug, Deserialize)]
pub(super) struct RawRuntimeTarget {
    pub(super) os: String,
    pub(super) cpu: String,
    #[serde(default)]
    pub(super) libc: Option<String>,
}

/// pnpm's `BinaryResolution` (`type: binary`).
#[derive(Debug, Deserialize)]
pub(super) struct RawBinaryResolution {
    #[serde(default, rename = "type")]
    #[allow(dead_code)]
    pub(super) type_: Option<String>,
    #[serde(default)]
    pub(super) archive: Option<String>,
    pub(super) url: String,
    #[serde(default)]
    pub(super) integrity: Option<String>,
    #[serde(default)]
    pub(super) bin: Option<RawBinSpec>,
    /// Top-level directory pnpm strips when extracting zip archives.
    #[serde(default)]
    pub(super) prefix: Option<String>,
}

/// pnpm's `bin` field on a binary resolution: bare string (the path
/// of a bin named after the package) or a `name → path` map.
#[derive(Debug, Deserialize)]
#[serde(untagged)]
pub(super) enum RawBinSpec {
    Single(String),
    Map(BTreeMap<String, String>),
}

/// Strip the leading `/` from pnpm's `path:` field so the value lines
/// up with how `parse_git_fragment` stores it. Mirror the same
/// `..`/`.`/empty-component guard as the in-URL parser so a crafted
/// lockfile cannot direct the resolver to read a `package.json`
/// outside the clone dir.
pub(super) fn deserialize_subpath<'de, D>(de: D) -> Result<Option<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let raw: Option<String> = serde::Deserialize::deserialize(de)?;
    Ok(raw.and_then(|s| {
        let trimmed = s.trim_start_matches('/');
        if trimmed.is_empty()
            || trimmed
                .split('/')
                .any(|c| c.is_empty() || c == "." || c == "..")
        {
            None
        } else {
            Some(trimmed.to_string())
        }
    }))
}

/// Convert a pnpm `resolution:` block into a `LocalSource` classification.
/// Returns `None` for registry-sourced packages (plain integrity with no
/// tarball/directory/repo fields). Shared by the direct-dep and
/// transitive-dep reader paths so both stay in lockstep when new
/// resolution shapes are added.
pub(super) fn local_source_from_resolution(res: &Resolution) -> Option<LocalSource> {
    if let Some(ref tb) = res.tarball {
        if let Some(rel) = tb.strip_prefix("file:") {
            return Some(LocalSource::Tarball(std::path::PathBuf::from(rel)));
        }
        if tb.starts_with("http://") || tb.starts_with("https://") {
            return Some(LocalSource::RemoteTarball(RemoteTarballSource {
                url: tb.clone(),
                integrity: res.integrity.clone().unwrap_or_default(),
                git_hosted: res.git_hosted,
            }));
        }
        return None;
    }
    if let Some(ref dir) = res.directory {
        return Some(LocalSource::Directory(std::path::PathBuf::from(dir)));
    }
    if let (Some(repo), Some(commit)) = (res.repo.as_ref(), res.commit.as_ref()) {
        return Some(LocalSource::Git(GitSource {
            url: repo.clone(),
            committish: None,
            resolved: commit.clone(),
            integrity: res.integrity.clone(),
            subpath: res.path.clone(),
        }));
    }
    None
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct RawSnapshot {
    #[serde(default)]
    pub(super) dependencies: Option<BTreeMap<String, String>>,
    #[serde(default)]
    pub(super) optional_dependencies: Option<BTreeMap<String, String>>,
    #[serde(default)]
    pub(super) bundled_dependencies: Option<Vec<String>>,
    #[serde(default)]
    pub(super) optional: Option<bool>,
    #[serde(default)]
    pub(super) transitive_peer_dependencies: Option<Vec<String>>,
}
