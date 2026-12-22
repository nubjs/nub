//! Resolve `.nvmrc` / `.node-version` aliases (`latest`, `lts`, `lts/<codename>`,
//! bare `<major>` / `<major.minor>`) to a concrete version against nodejs.org's
//! `index.json`. Structure ported MIT-clean from pacquet's `resolve_node_version`
//! (`.repos/pnpm/pacquet/crates/engine-runtime-node-resolver/`).
//!
//! The index is cached on disk with a short TTL so alias resolution doesn't hit
//! the network on every invocation. `resolve_spec` is pure (index in, version
//! out) so it's fully unit-tested; only `fetch_index` / `load_index` touch the
//! network + disk.

use std::path::Path;
use std::time::{Duration, SystemTime};

use anyhow::{Context, Result};
use serde::Deserialize;
use sha2::{Digest, Sha256};

use super::download;
use crate::node::version::NodeVersion;

/// Cached index is refetched after this long (a few hours — new releases are
/// infrequent and a stale index only delays seeing a brand-new patch).
const INDEX_TTL: Duration = Duration::from_secs(6 * 60 * 60);
#[cfg(test)]
const OFFICIAL_MIRROR: &str = "https://nodejs.org/dist";

/// Normalize the mirror identity exactly as the fetch URL does. This makes
/// harmless trailing-slash spelling differences share a cache without letting
/// different mirrors share release availability data.
fn normalized_mirror(mirror_base: &str) -> &str {
    mirror_base.trim().trim_end_matches('/')
}

/// The cache path for one mirror. Every identity, including the official one,
/// uses a stable SHA-256 name rather than a URL-derived path. The legacy shared
/// `node-index.json` cannot be migrated safely: before mirror scoping it may
/// contain data fetched from any mirror, so it is deliberately ignored and
/// naturally ages out after this change.
pub(crate) fn cache_path(cache_root: &Path, mirror_base: &str) -> std::path::PathBuf {
    let mirror = normalized_mirror(mirror_base);
    let digest = Sha256::digest(mirror.as_bytes());
    let id = digest
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    cache_root.join(format!("node-index-{id}.json"))
}

/// One row of nodejs.org's `index.json`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IndexEntry {
    version: NodeVersion,
    /// The LTS codename (e.g. `Jod`, `Iron`) when this is an LTS release; `None`
    /// for a non-LTS / current-line release.
    lts: Option<String>,
    /// Artifact classes advertised by this release (`linux-x64`,
    /// `osx-arm64-tar`, `win-x64-zip`, …). The index is authoritative for
    /// target availability; a version can exist while omitting one target.
    files: Vec<String>,
}

#[derive(Debug, Deserialize)]
struct RawEntry {
    version: String,
    #[serde(default)]
    lts: serde_json::Value,
    #[serde(default)]
    files: Vec<String>,
}

/// Parse the `index.json` body into entries (pure — the unit-test seam). Bad rows
/// (unparseable version) are skipped rather than failing the whole index.
fn parse_index(body: &str) -> Result<Vec<IndexEntry>> {
    let raw: Vec<RawEntry> = serde_json::from_str(body).context("decoding Node index.json")?;
    Ok(raw
        .into_iter()
        .filter_map(|entry| {
            let v = entry.version.strip_prefix('v').unwrap_or(&entry.version);
            let version: NodeVersion = v.parse().ok()?;
            let lts = match entry.lts {
                serde_json::Value::String(name) => Some(name),
                _ => None, // `false`
            };
            Some(IndexEntry {
                version,
                lts,
                files: entry.files,
            })
        })
        .collect())
}

/// Fetch + parse the index from `mirror_base` (e.g. `https://nodejs.org/dist`).
/// Production goes through [`load_index`] (which caches the raw body); this is
/// the ignored real-network test's direct entry.
#[cfg(test)]
fn fetch_index(mirror_base: &str) -> Result<Vec<IndexEntry>> {
    let url = format!("{}/index.json", mirror_base.trim_end_matches('/'));
    let body = download::fetch_text(&url).with_context(|| format!("fetching {url}"))?;
    parse_index(&body)
}

/// The on-disk cache alone, whatever its age, and `None` when nothing was ever
/// fetched. For the offline discovery path: an alias pin (`lts/*`) resolves against
/// whatever index the last provisioning run left here, the way `nvm use lts/*`
/// picks among what is installed, and never costs a network round trip on a plain
/// `nub run`.
pub(crate) fn load_cached_index(cache_root: &Path, mirror_base: &str) -> Option<Vec<IndexEntry>> {
    // Up to 0.9.3 the `nub node install` command group threaded the `node/` store
    // dir as the root, so its index sits one level down on an upgraded machine;
    // read it there until a fetch writes the root copy.
    let body = std::fs::read_to_string(cache_path(cache_root, mirror_base))
        .or_else(|_| std::fs::read_to_string(cache_path(&cache_root.join("node"), mirror_base)))
        .ok()?;
    parse_index(&body).ok()
}

/// Load the index, preferring a fresh on-disk cache
/// (`<cache_root>/node-index-<mirror-hash>.json`, refetched after `INDEX_TTL`). On a fetch
/// failure but a stale-cache hit, fall back to the stale cache (offline-tolerant).
pub(crate) fn load_index(cache_root: &Path, mirror_base: &str) -> Result<Vec<IndexEntry>> {
    let mirror_base = normalized_mirror(mirror_base);
    let cache = cache_path(cache_root, mirror_base);
    if let Ok(meta) = std::fs::metadata(&cache)
        && let Ok(modified) = meta.modified()
        && SystemTime::now()
            .duration_since(modified)
            .is_ok_and(|age| age < INDEX_TTL)
        && let Ok(body) = std::fs::read_to_string(&cache)
        && let Ok(index) = parse_index(&body)
    {
        return Ok(index);
    }

    // Cache stale/absent — refetch and rewrite.
    let url = format!("{}/index.json", mirror_base.trim_end_matches('/'));
    match download::fetch_text(&url) {
        Ok(body) => {
            let index = parse_index(&body)?;
            std::fs::create_dir_all(cache_root).ok();
            std::fs::write(&cache, &body).ok();
            Ok(index)
        }
        Err(fetch_err) => {
            // Offline but we have *a* cache (even if stale)? Use it rather than fail.
            if let Ok(body) = std::fs::read_to_string(&cache)
                && let Ok(index) = parse_index(&body)
            {
                return Ok(index);
            }
            Err(fetch_err).with_context(|| format!("fetching {url} (and no usable cache)"))
        }
    }
}

/// Resolve a `.nvmrc` / `.node-version` selector to a concrete version against
/// `index`. Handles `latest`/`node`, `lts`/`lts/*`, `lts/<codename>`, bare
/// `<major>` and `<major.minor>`, and an exact `[v]X.Y.Z[-pre]`. Returns `None`
/// when nothing matches. Only an exact pin selects a prerelease: nodejs.org's
/// index can list one first (`v27.0.0-alpha.0.0.0`, 2026-10-29), and nvm leaves
/// alphas out of every alias and partial match by default.
pub(crate) fn resolve_spec(spec: &str, index: &[IndexEntry]) -> Option<NodeVersion> {
    let spec = spec.trim();
    let lower = spec.to_ascii_lowercase();

    if lower == "latest" || lower == "node" {
        return releases(index).map(|e| e.version.clone()).max();
    }
    if lower == "lts" || lower == "lts/*" {
        return releases(index)
            .filter(|e| e.lts.is_some())
            .map(|e| e.version.clone())
            .max();
    }
    if let Some(codename) = lower.strip_prefix("lts/") {
        return releases(index)
            .filter(|e| {
                e.lts
                    .as_deref()
                    .is_some_and(|n| n.eq_ignore_ascii_case(codename))
            })
            .map(|e| e.version.clone())
            .max();
    }

    // Numeric: exact / major / major.minor (tolerate a leading `v`).
    let numeric = lower.strip_prefix('v').unwrap_or(&lower);
    if let Ok(want) = numeric.parse::<NodeVersion>() {
        // Exact pin — match it in the index (so a typo'd nonexistent version
        // resolves to None rather than a doomed download).
        return index
            .iter()
            .find(|e| e.version == want)
            .map(|e| e.version.clone());
    }
    let parts: Vec<&str> = numeric.split('.').collect();
    match parts.as_slice() {
        [maj, min] if all_digits(maj) && all_digits(min) => {
            let (maj, min): (u64, u64) = (maj.parse().ok()?, min.parse().ok()?);
            releases(index)
                .filter(|e| e.version.0.major == maj && e.version.0.minor == min)
                .map(|e| e.version.clone())
                .max()
        }
        [maj] if all_digits(maj) => {
            let maj: u64 = maj.parse().ok()?;
            releases(index)
                .filter(|e| e.version.0.major == maj)
                .map(|e| e.version.clone())
                .max()
        }
        _ => None,
    }
}

/// Resolve a numeric Node selector to its oldest published matching release.
/// This is the `--smol` floor counterpart to [`resolve_spec`]: a major or
/// major.minor pin must bake a version that really exists in the target
/// platform's index, rather than a synthetic `.0` release.
pub(crate) fn resolve_lowest_spec(spec: &str, index: &[IndexEntry]) -> Option<NodeVersion> {
    let numeric = spec.trim().strip_prefix('v').unwrap_or(spec.trim());
    if numeric.parse::<NodeVersion>().is_ok() {
        // An exact selector has only one acceptable release, but it must
        // still be present in this target's index.
        return resolve_spec(numeric, index);
    }
    let parts: Vec<&str> = numeric.split('.').collect();
    match parts.as_slice() {
        [maj, min] if all_digits(maj) && all_digits(min) => {
            let (maj, min): (u64, u64) = (maj.parse().ok()?, min.parse().ok()?);
            releases(index)
                .filter(|e| e.version.0.major == maj && e.version.0.minor == min)
                .map(|e| e.version.clone())
                .min()
        }
        [maj] if all_digits(maj) => {
            let maj: u64 = maj.parse().ok()?;
            releases(index)
                .filter(|e| e.version.0.major == maj)
                .map(|e| e.version.clone())
                .min()
        }
        _ => None,
    }
}

/// [`resolve_spec`] restricted to releases that advertise `artifact_key`.
/// Kept separate so host/general version management retains its existing
/// version-only semantics; only cross-target compilation needs this guarantee.
pub(crate) fn resolve_spec_for_artifact(
    spec: &str,
    index: &[IndexEntry],
    artifact_key: &str,
) -> Option<NodeVersion> {
    let available: Vec<_> = index
        .iter()
        .filter(|entry| entry.files.iter().any(|file| file == artifact_key))
        .cloned()
        .collect();
    resolve_spec(spec, &available)
}

/// [`resolve_lowest_spec`] restricted to releases that advertise
/// `artifact_key`.
pub(crate) fn resolve_lowest_spec_for_artifact(
    spec: &str,
    index: &[IndexEntry],
    artifact_key: &str,
) -> Option<NodeVersion> {
    let available: Vec<_> = index
        .iter()
        .filter(|entry| entry.files.iter().any(|file| file == artifact_key))
        .cloned()
        .collect();
    resolve_lowest_spec(spec, &available)
}

/// The rows an alias or a partial pin may select.
fn releases(index: &[IndexEntry]) -> impl Iterator<Item = &IndexEntry> {
    index.iter().filter(|e| e.version.0.pre.is_empty())
}

fn all_digits(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())
}

/// Resolve an already-parsed semver range (`devEngines.runtime` /
/// `engines.node` style) to the newest version in `index` satisfying it —
/// the resolution rule for range pins per
/// `internal/runtime/node-version-management.md` §"Resolution order".
/// `alternatives` carries node-semver `||` branches (OR semantics — the shape
/// `VersionPin::Range` holds); a plain range is a one-element slice.
pub(crate) fn resolve_range(
    alternatives: &[semver::VersionReq],
    index: &[IndexEntry],
) -> Option<NodeVersion> {
    index
        .iter()
        .filter(|e| alternatives.iter().any(|req| req.matches(&e.version.0)))
        .map(|e| e.version.clone())
        .max()
}

/// The release Nub takes where the version is its to choose.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Choice {
    pub(crate) version: NodeVersion,
    /// A newer release that this machine can't start, and the library it needs.
    passed_over: Option<(NodeVersion, &'static str)>,
}

impl Choice {
    /// Continues the source on the `Using` line, empty when nothing was passed over.
    pub(crate) fn note(&self) -> String {
        self.passed_over
            .as_ref()
            .map(|(newer, library)| {
                let name = library.split(".so").next().unwrap_or(library);
                format!("; {newer} needs {name}, which is not installed")
            })
            .unwrap_or_default()
    }
}

/// What `resolve` picks from the releases that start here. `lacked` names the library a
/// release needs and this machine doesn't have. When that is all of them the newest one
/// is as good a choice as any, and starting it explains itself.
pub(crate) fn newest_that_starts(
    index: &[IndexEntry],
    lacked: impl Fn(&NodeVersion) -> Option<&'static str>,
    resolve: impl Fn(&[IndexEntry]) -> Option<NodeVersion>,
) -> Option<Choice> {
    let newest = resolve(index)?;
    let library = lacked(&newest);
    let older = library.and_then(|_| {
        let starts = |entry: &&IndexEntry| lacked(&entry.version).is_none();
        resolve(&index.iter().filter(starts).cloned().collect::<Vec<_>>())
    });
    Some(match (older, library) {
        (Some(version), Some(library)) => Choice {
            version,
            passed_over: Some((newest, library)),
        },
        _ => Choice {
            version: newest,
            passed_over: None,
        },
    })
}

/// The oldest indexed release satisfying a parsed range. This is intentionally
/// separate from [`resolve_range`]: normal pin resolution selects newest, while
/// a smol launcher needs a real, conservative floor.
pub(crate) fn resolve_lowest_range(
    alternatives: &[semver::VersionReq],
    index: &[IndexEntry],
) -> Option<NodeVersion> {
    index
        .iter()
        .filter(|e| alternatives.iter().any(|req| req.matches(&e.version.0)))
        .map(|e| e.version.clone())
        .min()
}

/// [`resolve_range`] restricted to releases that advertise `artifact_key`.
pub(crate) fn resolve_range_for_artifact(
    alternatives: &[semver::VersionReq],
    index: &[IndexEntry],
    artifact_key: &str,
) -> Option<NodeVersion> {
    let available: Vec<_> = index
        .iter()
        .filter(|entry| entry.files.iter().any(|file| file == artifact_key))
        .cloned()
        .collect();
    resolve_range(alternatives, &available)
}

/// [`resolve_lowest_range`] restricted to releases that advertise
/// `artifact_key`.
pub(crate) fn resolve_lowest_range_for_artifact(
    alternatives: &[semver::VersionReq],
    index: &[IndexEntry],
    artifact_key: &str,
) -> Option<NodeVersion> {
    let available: Vec<_> = index
        .iter()
        .filter(|entry| entry.files.iter().any(|file| file == artifact_key))
        .cloned()
        .collect();
    resolve_lowest_range(alternatives, &available)
}

#[cfg(test)]
mod tests {
    use super::*;

    // A small fixture index in real index.json shape (newest first, mixed LTS).
    const FIXTURE: &str = r#"[
        {"version":"v23.5.0","lts":false},
        {"version":"v22.13.0","lts":"Jod"},
        {"version":"v22.12.0","lts":"Jod"},
        {"version":"v20.18.1","lts":"Iron"},
        {"version":"v20.18.0","lts":"Iron"},
        {"version":"v18.20.5","lts":"Hydrogen"},
        {"version":"not-a-version","lts":false}
    ]"#;

    // Deliberately sparse target availability: the numerically first and last
    // 20.18 releases omit linux-x64, while the middle one advertises it.
    const TARGET_FIXTURE: &str = r#"[
        {"version":"v20.18.3","lts":"Iron","files":["linux-arm64"]},
        {"version":"v20.18.2","lts":"Iron","files":["linux-x64"]},
        {"version":"v20.18.1","lts":"Iron","files":["linux-x64"]},
        {"version":"v20.18.0","lts":"Iron","files":["linux-arm64"]}
    ]"#;

    fn idx() -> Vec<IndexEntry> {
        parse_index(FIXTURE).unwrap()
    }

    fn target_idx() -> Vec<IndexEntry> {
        parse_index(TARGET_FIXTURE).unwrap()
    }

    #[test]
    fn parse_skips_bad_rows_and_strips_v_and_decodes_lts() {
        let index = idx();
        assert_eq!(index.len(), 6, "the unparseable row is dropped");
        assert_eq!(index[0].version, NodeVersion::new(23, 5, 0));
        assert_eq!(index[0].lts, None); // false → None
        assert_eq!(index[1].lts.as_deref(), Some("Jod"));
    }

    #[test]
    fn resolves_latest_and_lts_aliases() {
        let index = idx();
        assert_eq!(
            resolve_spec("latest", &index),
            Some(NodeVersion::new(23, 5, 0))
        );
        assert_eq!(
            resolve_spec("node", &index),
            Some(NodeVersion::new(23, 5, 0))
        );
        // Newest LTS overall — 22.13.0 (Jod) beats 20.x (Iron).
        assert_eq!(
            resolve_spec("lts", &index),
            Some(NodeVersion::new(22, 13, 0))
        );
        assert_eq!(
            resolve_spec("lts/*", &index),
            Some(NodeVersion::new(22, 13, 0))
        );
    }

    #[test]
    fn resolves_lts_codename_case_insensitively() {
        let index = idx();
        assert_eq!(
            resolve_spec("lts/iron", &index),
            Some(NodeVersion::new(20, 18, 1))
        );
        assert_eq!(
            resolve_spec("lts/Iron", &index),
            Some(NodeVersion::new(20, 18, 1))
        );
        assert_eq!(
            resolve_spec("lts/jod", &index),
            Some(NodeVersion::new(22, 13, 0))
        );
        assert_eq!(resolve_spec("lts/nonexistent", &index), None);
    }

    #[test]
    fn resolves_numeric_major_minor_exact() {
        let index = idx();
        // Major → highest matching.
        assert_eq!(
            resolve_spec("22", &index),
            Some(NodeVersion::new(22, 13, 0))
        );
        assert_eq!(
            resolve_spec("20", &index),
            Some(NodeVersion::new(20, 18, 1))
        );
        // Major.minor → highest patch.
        assert_eq!(
            resolve_spec("22.12", &index),
            Some(NodeVersion::new(22, 12, 0))
        );
        // Exact (must be present in the index; leading v tolerated).
        assert_eq!(
            resolve_spec("v22.13.0", &index),
            Some(NodeVersion::new(22, 13, 0))
        );
        assert_eq!(
            resolve_spec("22.13.0", &index),
            Some(NodeVersion::new(22, 13, 0))
        );
        // Exact-but-not-published → None (don't attempt a doomed download).
        assert_eq!(resolve_spec("22.13.99", &index), None);
        // Nonexistent major → None.
        assert_eq!(resolve_spec("99", &index), None);
    }

    #[test]
    fn a_free_choice_passes_over_releases_that_cannot_start_here() {
        let index = parse_index(
            r#"[
                {"version":"v26.15.1","lts":"Lithium"},
                {"version":"v25.0.0","lts":false},
                {"version":"v24.24.0","lts":"Krypton"},
                {"version":"v22.15.0","lts":"Jod"}
            ]"#,
        )
        .unwrap();
        let without = |v: &NodeVersion| (v.0.major >= 25).then_some("libatomic.so.1");
        let latest = |index: &[IndexEntry]| resolve_spec("latest", index);
        let choose = |range: &str, lacked: &dyn Fn(&NodeVersion) -> Option<&'static str>| {
            let range = [range.parse().unwrap()];
            let choice = newest_that_starts(&index, lacked, |index| resolve_range(&range, index));
            choice.map(|choice| (choice.version.to_string(), choice.note()))
        };

        let choice = newest_that_starts(&index, without, latest).unwrap();
        assert_eq!(choice.version, NodeVersion::new(24, 24, 0));
        assert_eq!(
            choice.note(),
            "; 26.15.1 needs libatomic, which is not installed"
        );
        let choice = newest_that_starts(&index, |_| None, latest).unwrap();
        assert_eq!(choice.version, NodeVersion::new(26, 15, 1));
        assert_eq!(choice.note(), "");

        assert_eq!(
            choose(">=22", &without).unwrap().0,
            "24.24.0",
            "a range leaves the version to Nub too"
        );
        assert_eq!(
            choose(">=25", &without),
            Some(("26.15.1".into(), String::new())),
            "none of them starts, so the newest one says why"
        );
        assert_eq!(choose(">=27", &without), None);
    }

    #[test]
    fn only_an_exact_pin_selects_a_prerelease() {
        // nodejs.org/dist/index.json as of 2026-10-29: an alpha listed first.
        let index = parse_index(
            r#"[
                {"version":"v27.0.0-alpha.0.0.0","lts":false},
                {"version":"v26.13.0","lts":"Lithium"},
                {"version":"v26.12.1","lts":false}
            ]"#,
        )
        .unwrap();
        let release = Some(NodeVersion::new(26, 13, 0));
        for spec in ["latest", "node", "lts/*", "lts/lithium", "26", "26.13"] {
            assert_eq!(resolve_spec(spec, &index), release, "{spec}");
        }
        assert_eq!(resolve_spec("27", &index), None);
        assert_eq!(resolve_lowest_spec("27", &index), None);
        assert_eq!(
            resolve_spec("27.0.0", &index),
            None,
            "the alpha is not 27.0.0"
        );

        let alpha: NodeVersion = "27.0.0-alpha.0.0.0".parse().unwrap();
        assert_eq!(
            resolve_spec("v27.0.0-alpha.0.0.0", &index),
            Some(alpha.clone())
        );
        assert_eq!(
            resolve_lowest_spec("27.0.0-alpha.0.0.0", &index),
            Some(alpha)
        );
    }

    #[test]
    fn resolve_range_picks_newest_satisfying() {
        let index = idx();
        let req = semver::VersionReq::parse(">=20, <23").unwrap();
        assert_eq!(
            resolve_range(std::slice::from_ref(&req), &index),
            Some(NodeVersion::new(22, 13, 0)),
            "newest in-range release wins, not merely any match"
        );
        // `||` alternatives: newest across ALL branches — 22.13.0 (from >=22)
        // beats 18.20.5 (from ^18) even though both branches match something.
        let or = vec![
            semver::VersionReq::parse("^18").unwrap(),
            semver::VersionReq::parse(">=22, <23").unwrap(),
        ];
        assert_eq!(
            resolve_range(&or, &index),
            Some(NodeVersion::new(22, 13, 0)),
            "the newest match across || branches wins"
        );
        // Unsatisfiable range → None (surfaces as ProvisionFailed upstream).
        let none = semver::VersionReq::parse(">=99").unwrap();
        assert_eq!(resolve_range(std::slice::from_ref(&none), &index), None);
    }

    #[test]
    fn resolve_lowest_matching_returns_published_smol_floors() {
        let index = idx();
        assert_eq!(
            resolve_lowest_spec("20", &index),
            Some(NodeVersion::new(20, 18, 0))
        );
        assert_eq!(
            resolve_lowest_spec("20.18", &index),
            Some(NodeVersion::new(20, 18, 0))
        );
        assert_eq!(resolve_lowest_spec("20.18.99", &index), None);

        let strict = semver::VersionReq::parse(">20.18.0, <21").unwrap();
        assert_eq!(
            resolve_lowest_range(std::slice::from_ref(&strict), &index),
            Some(NodeVersion::new(20, 18, 1)),
            "the floor is the first published version after the strict bound"
        );
    }

    #[test]
    fn target_artifact_resolution_skips_unavailable_releases() {
        let index = target_idx();
        let range = semver::VersionReq::parse(">=20.18.0, <21").unwrap();

        assert_eq!(
            resolve_range_for_artifact(std::slice::from_ref(&range), &index, "linux-x64"),
            Some(NodeVersion::new(20, 18, 2)),
            "newest target-available release wins"
        );
        assert_eq!(
            resolve_lowest_range_for_artifact(std::slice::from_ref(&range), &index, "linux-x64"),
            Some(NodeVersion::new(20, 18, 1)),
            "lowest target-available release wins"
        );
        assert_eq!(
            resolve_spec_for_artifact("20.18.0", &index, "linux-x64"),
            None,
            "an exact release without the target artifact is unavailable"
        );
    }

    #[test]
    fn mirror_caches_are_isolated_in_either_read_order() {
        let official = r#"[{"version":"v22.13.0","lts":false,"files":["linux-x64"]}]"#;
        let unofficial = r#"[{"version":"v20.18.1","lts":false,"files":["linux-x64-musl"]}]"#;
        let root =
            std::env::temp_dir().join(format!("nub-node-index-mirrors-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();

        assert_eq!(
            cache_path(&root, "https://nodejs.org/dist/"),
            cache_path(&root, OFFICIAL_MIRROR),
            "trailing slash normalization preserves cache identity"
        );
        assert_ne!(
            cache_path(&root, OFFICIAL_MIRROR),
            root.join("node-index.json"),
            "the legacy unscoped cache is unsafe to migrate"
        );
        std::fs::write(cache_path(&root, OFFICIAL_MIRROR), official).unwrap();
        std::fs::write(
            cache_path(
                &root,
                "https://unofficial-builds.nodejs.org/download/release",
            ),
            unofficial,
        )
        .unwrap();

        for (first, expected_first, second, expected_second) in [
            (
                OFFICIAL_MIRROR,
                NodeVersion::new(22, 13, 0),
                "https://unofficial-builds.nodejs.org/download/release",
                NodeVersion::new(20, 18, 1),
            ),
            (
                "https://unofficial-builds.nodejs.org/download/release/",
                NodeVersion::new(20, 18, 1),
                OFFICIAL_MIRROR,
                NodeVersion::new(22, 13, 0),
            ),
        ] {
            assert_eq!(
                resolve_spec("latest", &load_index(&root, first).unwrap()),
                Some(expected_first),
                "fresh {first} cache is used without crossing mirrors"
            );
            assert_eq!(
                resolve_spec("latest", &load_index(&root, second).unwrap()),
                Some(expected_second),
                "fresh {second} cache remains distinct"
            );
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Real-network: resolve common aliases against the live index.
    /// `#[ignore]` — run manually / in the matrix.
    #[test]
    #[ignore = "network: fetches the real nodejs.org index.json"]
    fn resolve_against_real_index() {
        let index = fetch_index("https://nodejs.org/dist").unwrap();
        assert!(!index.is_empty());
        let latest = resolve_spec("latest", &index).expect("latest");
        let lts = resolve_spec("lts", &index).expect("lts");
        let major22 = resolve_spec("22", &index).expect("a 22.x");
        // latest >= lts, both releases, and 22 resolves into the 22 line.
        assert!(latest >= lts);
        assert!(
            latest.0.pre.is_empty() && lts.0.pre.is_empty(),
            "{latest} / {lts}"
        );
        assert_eq!(major22.0.major, 22);
    }
}
