use crate::Packument;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// Bump when the parse of a [`Packument`] field changes what an
/// abbreviated-tier entry keeps; the full tier stores the registry's JSON
/// and re-parses it on every read. An entry from an older parse is never
/// trusted while the registry can be asked, and is refetched without
/// validators: a 304 carries no body, so revalidating would keep the old
/// parse for as long as the registry's copy is unchanged. `--offline` still
/// serves it, after anything current. 2: `funding`, `engines`, `license`
/// and `os`/`cpu`/`libc` as declared, and npm's `workspaces` and
/// `acceptDependencies`. 3: `bin` and `directories.bin` as declared.
pub const PACKUMENT_CACHE_FORMAT: u32 = 3;

/// Disk-cached packument with revalidation metadata.
#[derive(Debug, Serialize, Deserialize)]
pub(super) struct CachedPackument {
    /// The [`PACKUMENT_CACHE_FORMAT`] that wrote the entry; 1 for entries
    /// written before the field existed.
    #[serde(default = "first_cache_format")]
    pub(super) format: u32,
    pub(super) etag: Option<String>,
    pub(super) last_modified: Option<String>,
    /// Unix epoch seconds when this entry was written
    pub(super) fetched_at: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) max_age_secs: Option<u64>,
    pub(super) packument: Packument,
}

/// Disk-cached *full* (non-corgi) packument. Stored as raw JSON so we
/// preserve fields the resolver doesn't parse (`description`, `repository`,
/// `license`, `keywords`, `maintainers`, ...), for use by human-facing
/// commands like `aube view`.
#[derive(Debug, Serialize, Deserialize)]
pub(super) struct CachedFullPackument {
    pub(super) etag: Option<String>,
    pub(super) last_modified: Option<String>,
    pub(super) fetched_at: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) max_age_secs: Option<u64>,
    pub(super) packument: serde_json::Value,
}

#[derive(Debug, Default)]
pub struct CachedPackumentLookup {
    pub packument: Option<Packument>,
    /// `packument` is from an entry an older parse wrote
    /// ([`PACKUMENT_CACHE_FORMAT`]), served only because the registry
    /// cannot be asked: anything current should answer first.
    pub outdated: bool,
    pub(super) cached: Option<CachedPackumentLookupEntry>,
}

#[derive(Debug)]
pub(super) enum CachedPackumentLookupEntry {
    Abbreviated(CachedPackument),
    Full(CachedFullPackumentTyped),
}

#[derive(Debug)]
pub(super) struct CachedFullPackumentTyped {
    pub(super) etag: Option<String>,
    pub(super) last_modified: Option<String>,
    pub(super) fetched_at: u64,
    pub(super) max_age_secs: Option<u64>,
    pub(super) packument: Packument,
}

/// How long to trust a cached packument before revalidating with the registry.
/// Trust cached packuments for 30 minutes before revalidating. This keeps
/// repeated installs in a long-lived dev session from devolving into hundreds
/// of conditional metadata requests once the cache is just over pnpm's 5-minute
/// default staleness window.
const PACKUMENT_TTL_SECS: u64 = 1800;

pub(super) fn cached_is_fresh(fetched_at: u64, max_age_secs: Option<u64>) -> bool {
    let age = now_secs().saturating_sub(fetched_at);
    let budget = max_age_secs.unwrap_or(PACKUMENT_TTL_SECS);
    age < budget
}

/// Which cached documents of a package pass without a request.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum CacheTrust {
    AnyAge,
    Fresh,
    /// One fetched up to then had no answer, so its age says nothing.
    FreshSince(u64),
}

impl CacheTrust {
    pub(super) fn admits(self, fetched_at: u64, max_age_secs: Option<u64>) -> bool {
        match self {
            Self::AnyAge => true,
            Self::Fresh => cached_is_fresh(fetched_at, max_age_secs),
            Self::FreshSince(then) => {
                fetched_at > then && cached_is_fresh(fetched_at, max_age_secs)
            }
        }
    }
}

/// Why the cached documents of a package don't pass for their age alone.
pub(super) struct Distrust {
    /// Only one fetched after this passes.
    pub(super) since: u64,
    /// Whether an older one does once the registry gives no answer.
    pub(super) settles: bool,
}

impl Distrust {
    /// Whether the registry gave no answer, so that the older ones pass again.
    pub(super) fn settled(&self) -> bool {
        self.settles && self.since == 0
    }
}

/// Whether the registry served an entry. Older versions also saved metadata that
/// came with the binary here, with a fetch time of 0. That lacks versions the
/// registry has, so such an entry counts as no entry.
fn was_fetched(fetched_at: u64) -> bool {
    fetched_at != 0
}

pub(super) fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Pull ETag + Last-Modified off a response as owned strings.
pub(super) fn extract_cache_headers(resp: &reqwest::Response) -> (Option<String>, Option<String>) {
    let headers = resp.headers();
    let grab = |name: reqwest::header::HeaderName| {
        headers
            .get(name)
            .and_then(|v| v.to_str().ok())
            .map(|s| s.to_string())
    };
    (
        grab(reqwest::header::ETAG),
        grab(reqwest::header::LAST_MODIFIED),
    )
}

pub(super) fn parse_cache_control_max_age(resp: &reqwest::Response) -> Option<u64> {
    let raw = resp
        .headers()
        .get(reqwest::header::CACHE_CONTROL)
        .and_then(|v| v.to_str().ok())?;
    let mut max_age = None;
    let mut s_maxage = None;
    let mut force_revalidate = false;
    for directive in raw.split(',').map(str::trim) {
        let directive_lc = directive.to_ascii_lowercase();
        match directive_lc.as_str() {
            "no-store" | "no-cache" | "private" => force_revalidate = true,
            _ => {}
        }
        if let Some(val) = directive_lc.strip_prefix("s-maxage=") {
            s_maxage = val.parse::<u64>().ok();
        } else if let Some(val) = directive_lc.strip_prefix("max-age=") {
            max_age = val.parse::<u64>().ok();
        }
    }
    if force_revalidate {
        return Some(0);
    }
    s_maxage.or(max_age)
}

pub(super) fn packument_cache_path(
    cache_dir: &Path,
    name: &str,
    registry_url: &str,
) -> Option<PathBuf> {
    // `name` is derived from registry responses and user-written
    // manifests. `replace('/', "__")` alone would let `../../evil`
    // escape the cache directory and turn a first resolve into an
    // arbitrary-file-write primitive. Delegate to the store's
    // shared validator so the grammar never drifts across crates.
    let safe_name = aube_store::validate_and_encode_name(name)?;
    // Partition by registry origin: a packument fetched against
    // registry A must never be returned to a request that resolves
    // to registry B (CVE-2018-7167 class). Hash the URL so port,
    // trailing-slash, and scheme variants share the same bucket only
    // when literally identical bytes were configured.
    let origin = registry_origin_segment(registry_url);
    Some(cache_dir.join(origin).join(format!("{safe_name}.json")))
}

pub(super) fn registry_origin_segment(registry_url: &str) -> String {
    let digest = blake3::hash(registry_url.as_bytes()).to_hex();
    format!("origin-{}", &digest.as_str()[..16])
}

fn first_cache_format() -> u32 {
    1
}

impl CachedPackument {
    pub(super) fn is_outdated(&self) -> bool {
        self.format < PACKUMENT_CACHE_FORMAT
    }
}

pub(super) fn read_cached_packument(path: &Path) -> Option<CachedPackument> {
    // sonic-rs is faster than serde_json on packument-shape JSON and,
    // unlike simd-json, takes an immutable `&[u8]` so the file content
    // doesn't need to be kept mutable for the parse to be zero-copy.
    let content = std::fs::read(path).ok()?;
    let mut cached: CachedPackument = sonic_rs::from_slice(&content).ok()?;
    if !was_fetched(cached.fetched_at) {
        return None;
    }
    if cached.is_outdated() {
        cached.etag = None;
        cached.last_modified = None;
    }
    Some(cached)
}

/// Serialize a cache entry that reaches a `serde_json::Value`.
///
/// **serde_json, never sonic-rs.** A `serde_json::Value` may only be handed to
/// serde_json's own serializer. With `serde_json/arbitrary_precision` in the
/// feature graph, `Number`'s `Serialize` emits
/// `serialize_struct("$serde_json::private::Number", 1)` and relies on the
/// serializer to intercept that token — serde_json does, everything else writes
/// it out literally. sonic-rs therefore turns every number in the document into
/// `{"$serde_json::private::Number":"27353961"}` on disk, and the next read
/// fails the typed parse with `invalid type: map, expected u64`.
///
/// Every build has the feature: the workspace dependency turns it on, as the
/// release build's bundler (`rolldown_common`) requires. The damage is
/// self-perpetuating, because a poisoned entry reads back as a plain map and
/// ETag revalidation rewrites it verbatim, so it never heals.
///
/// Only the WRITE side is affected: deserializing into a `Value` has no
/// equivalent hazard, so the read path stays on sonic-rs, which is where the
/// throughput actually matters.
fn to_cache_bytes<T: Serialize>(entry: &T) -> std::io::Result<Vec<u8>> {
    serde_json::to_vec(entry).map_err(std::io::Error::other)
}

pub(super) fn write_cached_packument(path: &Path, cached: &CachedPackument) -> std::io::Result<()> {
    // [`Packument`] reaches `serde_json::Value` through the fields it keeps as
    // declared (`engines`, `funding`, `license`, `os`, ...) and through
    // `dist.attestations.provenance`, `_npmUser.trustedPublisher` and
    // `_npmUser.approver`. Those three are trust-policy evidence, so a corrupted one
    // degrades a security decision silently rather than failing a parse.
    let json = to_cache_bytes(cached)?;
    aube_util::fs_atomic::atomic_write(path, &json)
}

pub(super) fn packument_full_cache_path(
    cache_dir: &Path,
    name: &str,
    registry_url: &str,
) -> Option<PathBuf> {
    let safe_name = aube_store::validate_and_encode_name(name)?;
    let origin = registry_origin_segment(registry_url);
    Some(cache_dir.join(origin).join(format!("{safe_name}.json")))
}

/// Disk-cached compact trust history ([`crate::PackumentTrustHistory`])
/// for the lockfile trust-policy validator. Same revalidation envelope
/// as the packument caches, but the payload keeps only the `time` map
/// and per-version trust evidence — orders of magnitude smaller than
/// the raw full packument the validator previously cached.
#[derive(Debug, Serialize, Deserialize)]
pub(super) struct CachedTrustHistory {
    pub(super) etag: Option<String>,
    pub(super) last_modified: Option<String>,
    /// Unix epoch seconds when this entry was written
    pub(super) fetched_at: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) max_age_secs: Option<u64>,
    pub(super) history: crate::PackumentTrustHistory,
}

pub(super) fn read_cached_trust_history(path: &Path) -> Option<CachedTrustHistory> {
    let content = std::fs::read(path).ok()?;
    sonic_rs::from_slice(&content).ok()
}

pub(super) fn write_cached_trust_history(
    path: &Path,
    cached: &CachedTrustHistory,
) -> std::io::Result<()> {
    // The same trust evidence as the packument cache's, so the same writer.
    let json = to_cache_bytes(cached)?;
    aube_util::fs_atomic::atomic_write(path, &json)
}

pub(super) fn read_cached_full_packument(path: &Path) -> Option<CachedFullPackument> {
    let content = std::fs::read(path).ok()?;
    sonic_rs::from_slice(&content)
        .ok()
        .filter(|cached: &CachedFullPackument| was_fetched(cached.fetched_at))
}

/// Typed fast-path read used by `fetch_packument_with_time_cached`
/// in the warm-cache branch. Reads the file once and uses `sonic-rs`
/// to deserialize the cached wrapper directly into a tiny typed struct
/// holding `fetched_at` plus a fully-typed [`Packument`].
///
/// Returns a missing lookup on file/parse errors, and one without a packument
/// but with the cached entry when revalidation is needed, so the fetch does not
/// read the cache a second time.
pub(super) fn read_cached_full_packument_typed_lookup(
    path: &Path,
    trust: CacheTrust,
) -> CachedPackumentLookup {
    #[derive(Deserialize)]
    struct Typed {
        etag: Option<String>,
        last_modified: Option<String>,
        fetched_at: u64,
        #[serde(default)]
        max_age_secs: Option<u64>,
        packument: Packument,
    }

    let Ok(content) = std::fs::read(path) else {
        return CachedPackumentLookup::default();
    };
    let Ok(typed) = sonic_rs::from_slice::<Typed>(&content) else {
        return CachedPackumentLookup::default();
    };
    if !was_fetched(typed.fetched_at) {
        return CachedPackumentLookup::default();
    }
    let typed = CachedFullPackumentTyped {
        etag: typed.etag,
        last_modified: typed.last_modified,
        fetched_at: typed.fetched_at,
        max_age_secs: typed.max_age_secs,
        packument: typed.packument,
    };
    if !trust.admits(typed.fetched_at, typed.max_age_secs) {
        return CachedPackumentLookup {
            packument: None,
            outdated: false,
            cached: Some(CachedPackumentLookupEntry::Full(typed)),
        };
    }
    CachedPackumentLookup {
        packument: Some(typed.packument),
        outdated: false,
        cached: None,
    }
}

pub(super) fn read_cached_full_packument_typed(
    path: &Path,
    trust: CacheTrust,
) -> Option<Packument> {
    read_cached_full_packument_typed_lookup(path, trust).packument
}

pub(super) fn write_cached_full_packument(
    path: &Path,
    etag: Option<&str>,
    last_modified: Option<&str>,
    fetched_at: u64,
    max_age_secs: Option<u64>,
    packument: &serde_json::Value,
) -> std::io::Result<()> {
    // Serialize through a borrow struct so popular packuments don't pay
    // a multi-MB `serde_json::Value::clone` per write. The owned
    // `CachedFullPackument` is still used by the read path; the writer
    // just doesn't need ownership.
    #[derive(Serialize)]
    struct CachedFullPackumentRef<'a> {
        etag: Option<&'a str>,
        last_modified: Option<&'a str>,
        fetched_at: u64,
        #[serde(skip_serializing_if = "Option::is_none")]
        max_age_secs: Option<u64>,
        packument: &'a serde_json::Value,
    }
    let json = to_cache_bytes(&CachedFullPackumentRef {
        etag,
        last_modified,
        fetched_at,
        max_age_secs,
        packument,
    })?;
    aube_util::fs_atomic::atomic_write(path, &json)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::value::RawValue;

    #[derive(Serialize)]
    struct Entry<'a> {
        packument: &'a RawValue,
    }

    /// A JSON number in a cache entry is written as a number, under the
    /// `arbitrary_precision` every build has, where a serializer other than
    /// serde_json's writes it as a map.
    #[test]
    fn every_cache_writer_writes_a_json_number_as_a_number() {
        let version = serde_json::json!({
            "name": "pkg", "version": "1.0.0", "engines": {"node": 18},
            "_npmUser": {"trustedPublisher": {"id": "github", "n": 7}}
        });
        let packument = serde_json::json!({"name": "pkg", "versions": {"1.0.0": version.clone()}});
        let dir = tempfile::tempdir().unwrap();
        let at = |name: &str| dir.path().join(name);
        write_cached_packument(
            &at("abbreviated"),
            &CachedPackument {
                format: PACKUMENT_CACHE_FORMAT,
                etag: None,
                last_modified: None,
                fetched_at: 0,
                max_age_secs: None,
                packument: serde_json::from_value(packument.clone()).unwrap(),
            },
        )
        .unwrap();
        write_cached_full_packument(&at("full"), None, None, 0, None, &packument).unwrap();
        write_cached_trust_history(
            &at("trust"),
            &CachedTrustHistory {
                etag: None,
                last_modified: None,
                fetched_at: 0,
                max_age_secs: None,
                history: serde_json::from_value(serde_json::json!({
                    "versions": {"1.0.0": version}
                }))
                .unwrap(),
            },
        )
        .unwrap();
        for (name, number) in [
            ("abbreviated", r#""node":18"#),
            ("abbreviated", r#""n":7"#),
            ("full", r#""node":18"#),
            ("trust", r#""n":7"#),
        ] {
            let written = std::fs::read_to_string(at(name)).unwrap();
            assert!(
                written.contains(number),
                "the {name} cache must hold {number} as JSON: {written}"
            );
        }
    }

    /// The cache writer must be a serializer that honors serde_json's private
    /// tokens, because the entries it writes reach `serde_json::Value`.
    ///
    /// Exercised through `RawValue`, whose token every build has;
    /// `every_cache_writer_writes_a_json_number_as_a_number` covers the number
    /// token.
    #[test]
    fn cache_writer_honors_serde_json_private_tokens() {
        let raw = RawValue::from_string(r#"{"unpackedSize":27353961}"#.to_string())
            .expect("fixture must be valid JSON");

        let written = String::from_utf8(
            to_cache_bytes(&Entry { packument: &raw }).expect("serializing must not fail"),
        )
        .expect("cache bytes must be UTF-8");
        assert_eq!(
            written, r#"{"packument":{"unpackedSize":27353961}}"#,
            "writer must inline the raw JSON, not leak a private token into the cache file"
        );

        // Failing control. Without it the assertion above would also pass on a
        // serializer that never had to intercept anything, and this test would
        // silently stop guarding the choice of serializer. sonic-rs is the one
        // the writer used to call.
        let via_sonic =
            String::from_utf8(sonic_rs::to_vec(&Entry { packument: &raw }).expect("control ran"))
                .expect("control bytes must be UTF-8");
        assert!(
            via_sonic.contains("$serde_json::private::"),
            "control is broken: sonic-rs was expected to leak a token, got {via_sonic}"
        );
    }
}
