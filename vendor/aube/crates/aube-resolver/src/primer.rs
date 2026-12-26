use aube_manifest::BundledDependencies;
use aube_registry::{Attestations, Dist, NpmUser, Packument, PeerDepMeta, VersionMetadata};
use std::collections::BTreeMap;
use std::io::{Cursor, Write};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::Duration;
use zstd::bulk::Decompressor;
use zstd::dict::DecoderDictionary;

// `build.rs` calls the other half.
#[allow(dead_code)]
#[path = "primer_pack.rs"]
mod primer_pack;
#[path = "primer_schema.rs"]
mod primer_schema;

pub(crate) use primer_schema::Seed;
use primer_schema::{
    PrimerBundledDependencies, PrimerDist, PrimerPackument, PrimerPeerDepMeta,
    PrimerVersionMetadata,
};

/// Of the files that earlier versions unpacked the whole primer to. Nothing
/// writes them now, they are only pruned.
const PRIMER_FORMAT: &str = "rkyv-v1";
const PRUNE_AGE: Duration = Duration::from_secs(30 * 24 * 60 * 60);
const AUTO_PRUNE_COOLDOWN: Duration = Duration::from_secs(24 * 60 * 60);
const AUTO_PRUNE_DENOMINATOR: u8 = 100;

static PRIMER_BLOB: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/primer-packages.bin"));
static PRIMER_NAMES: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/primer-names.bin"));
static PRIMER_DICTIONARY: &[u8] =
    include_bytes!(concat!(env!("OUT_DIR"), "/primer-dictionary.bin"));
static POPULAR_NAMES_BLOB: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/popular-names.bin"));
include!(concat!(env!("OUT_DIR"), "/primer_index.rs"));

#[derive(Default)]
pub struct PruneStats {
    pub files: u64,
    pub bytes: u64,
}

impl Seed {
    pub(crate) fn packument(&self) -> Packument {
        self.packument.to_packument()
    }

    pub(crate) fn published_at(&self, version: &str) -> Option<String> {
        let mut versions = self.packument.versions.iter();
        versions
            .find(|one| one.version == version)?
            .published_at
            .clone()
    }
}

impl PrimerPackument {
    fn to_packument(&self) -> Packument {
        let mut time = BTreeMap::new();
        let versions = self
            .versions
            .iter()
            .map(|v| {
                if let Some(published_at) = v.published_at.as_ref() {
                    time.insert(v.version.clone(), published_at.clone());
                }
                (
                    v.version.clone(),
                    v.metadata.to_version_metadata(&self.name, &v.version),
                )
            })
            .collect();
        Packument {
            name: self.name.clone(),
            modified: self.modified.clone(),
            versions,
            dist_tags: self.dist_tags.clone(),
            time,
        }
    }
}

impl PrimerVersionMetadata {
    fn to_version_metadata(&self, name: &str, version: &str) -> VersionMetadata {
        let mut dependencies = self.dependencies.clone();
        aube_registry::drop_optional_overlap(&mut dependencies, &self.optional_dependencies);
        VersionMetadata {
            name: name.to_owned(),
            version: version.to_owned(),
            dependencies,
            dev_dependencies: BTreeMap::new(),
            peer_dependencies: self.peer_dependencies.clone(),
            peer_dependencies_meta: self
                .peer_dependencies_meta
                .iter()
                .map(|(name, meta)| (name.clone(), meta.to_peer_dep_meta()))
                .collect(),
            optional_dependencies: self.optional_dependencies.clone(),
            bundled_dependencies: self
                .bundled_dependencies
                .as_ref()
                .map(PrimerBundledDependencies::to_bundled_dependencies),
            dist: self.dist.as_ref().map(|d| d.to_dist(name, version)),
            os: declared(self.os.as_deref()),
            cpu: declared(self.cpu.as_deref()),
            libc: declared(self.libc.as_deref()),
            engines: declared(self.engines.as_deref()),
            license: declared(self.license.as_deref()),
            funding: declared(self.funding.as_deref()),
            npm_only: declared(self.npm_only.as_deref()),
            bin: declared(self.bin.as_deref()),
            bin_dir: self.bin_dir.clone(),
            has_install_script: self.has_install_script,
            has_prepare_script: false,
            version_missing: false,
            deprecated: self.deprecated.clone(),
            approver: None,
            npm_user: self.trusted_publisher.then(|| NpmUser {
                trusted_publisher: Some(serde_json::json!({"id": "npm-primer"})),
                approver: None,
            }),
        }
    }
}

/// A field the generator stored as the registry's JSON text, parsed the
/// way the registry client parses a packument.
fn declared<T: serde::de::DeserializeOwned + Default>(json: Option<&str>) -> T {
    json.and_then(|json| serde_json::from_str(json).ok())
        .unwrap_or_default()
}

impl PrimerPeerDepMeta {
    fn to_peer_dep_meta(&self) -> PeerDepMeta {
        PeerDepMeta {
            optional: self.optional,
        }
    }
}

impl PrimerBundledDependencies {
    fn to_bundled_dependencies(&self) -> BundledDependencies {
        match self {
            Self::List(v) => BundledDependencies::List(v.clone()),
            Self::All(v) => BundledDependencies::All(*v),
        }
    }
}

impl PrimerDist {
    fn to_dist(&self, name: &str, version: &str) -> Dist {
        Dist {
            tarball: self
                .tarball
                .clone()
                .unwrap_or_else(|| deterministic_tarball_url(name, version)),
            integrity: self.integrity.as_ref().map(|i| i.to_sri()),
            shasum: None,
            unpacked_size: None,
            attestations: self.provenance.then(|| Attestations {
                provenance: Some(serde_json::json!({
                    "predicateType": "https://slsa.dev/provenance/v1"
                })),
            }),
        }
    }
}

/// Reconstruct the npmjs tarball URL when the primer omitted it
/// (the common case — see PrimerDist::tarball docs). Mirrors
/// `RegistryClient::tarball_url`'s format for `registry.npmjs.org`.
/// In force-metadata-primer mode the URL is rewritten to the active
/// registry by the resolver, so this default is only consulted on
/// the default-registry path.
fn deterministic_tarball_url(name: &str, version: &str) -> String {
    let unscoped = name
        .strip_prefix('@')
        .and_then(|rest| rest.split('/').nth(1))
        .unwrap_or(name);
    format!("https://registry.npmjs.org/{name}/-/{unscoped}-{version}.tgz")
}

static GENERATED_AT: OnceLock<Option<String>> = OnceLock::new();
static GENERATED_AT_SECS: OnceLock<Option<u64>> = OnceLock::new();
static AUTO_PRUNED: OnceLock<()> = OnceLock::new();
static POPULAR_NAMES: OnceLock<Option<String>> = OnceLock::new();

pub(crate) fn get(name: &str) -> Option<Seed> {
    let entry = PRIMER_BLOB.get(primer_pack::find(PRIMER_NAMES, PRIMER_BLOCKS, name)?)?;
    auto_prune_once();
    let mut decompressor = Decompressor::with_prepared_dictionary(dictionary()?).ok()?;
    primer_pack::unpack_entry(name, entry, &mut decompressor)
}

/// The dictionary every package is compressed with, unpacked and prepared by
/// the first lookup that finds one.
fn dictionary() -> Option<&'static DecoderDictionary<'static>> {
    static DICTIONARY: OnceLock<Option<DecoderDictionary<'static>>> = OnceLock::new();
    DICTIONARY
        .get_or_init(|| {
            let dictionary = zstd::stream::decode_all(PRIMER_DICTIONARY).ok()?;
            Some(DecoderDictionary::copy(&dictionary))
        })
        .as_ref()
}

pub(crate) fn covers_cutoff(cutoff: &str) -> bool {
    generated_at().is_some_and(|generated_at| generated_at.as_str() >= cutoff)
}

/// Top-level primer-TTL gate: is the bundled primer young enough (relative to
/// its build date) to be consulted at all?
///
/// The per-pick *regime* logic — a FROZEN pick is served from the offline
/// primer, a live-frontier pick keeps the freshness refetch (see
/// `primer_pick_needs_refetch` + the `PickResult::Found` arm in `driver.rs`) —
/// is the always-on correctness layer beneath this gate. This function only
/// decides whether the primer is alive *at all*: while `now − generated_at <
/// TTL` (or the TTL is unlimited) the primer is consulted and the regime logic
/// runs; once the binary ages past a finite TTL the primer is fully disabled
/// and resolution goes all-network.
///
/// The effective TTL is the active embedder's [`primer_ttl`] default, overridden
/// by the `{config_env_prefix}_PRIMER_TTL` env var (`AUBE_PRIMER_TTL` /
/// `NUB_PRIMER_TTL`) when set to a recognized value (`0`/`unlimited`/… →
/// unlimited; `30d`/`720h`/… → finite). The default for both standalone aube and
/// nub is *unlimited* (frozen resolution data is immutable, so an aged binary's
/// frozen picks are still correct — "evergreen" is just an ∞ TTL). Read once and
/// memoized.
///
/// [`primer_ttl`]: aube_util::identity::Embedder::primer_ttl
pub(crate) fn primer_within_ttl() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| {
        let ttl = aube_util::env::parse_primer_ttl(
            aube_util::env::config_env("PRIMER_TTL")
                .as_deref()
                .and_then(|s| s.to_str()),
        )
        .unwrap_or(aube_util::embedder().primer_ttl);
        within_ttl(ttl, generated_at_secs(), now_secs())
    })
}

/// Pure TTL decision, split out so it's unit-testable without the process-global
/// `OnceLock` / env var / build clock. Unlimited TTL (`None`) → always consult.
/// A finite TTL consults only while `now − generated_at < ttl`; an unknown build
/// date (`generated_at = None`, e.g. an empty primer or a build without the
/// `AUBE_PRIMER_GENERATED_AT` stamp) is treated as *not expired* so a finite TTL
/// never silently disables a primer whose age can't be computed.
fn within_ttl(ttl: Option<Duration>, generated_at: Option<u64>, now: u64) -> bool {
    let Some(ttl) = ttl else { return true };
    let Some(built) = generated_at else {
        return true;
    };
    now.saturating_sub(built) < ttl.as_secs()
}

fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or_default()
}

/// The names carried by the bundled primer, sorted. Used by the
/// resolver's tests to drive the primer code paths against real seeds.
#[cfg(test)]
pub(crate) fn names() -> impl Iterator<Item = &'static str> {
    primer_pack::all_names(PRIMER_NAMES, PRIMER_BLOCKS)
        .into_iter()
        .map(|name| &*name.leak())
}

/// Whether [`popular_package_names`] is ordered by download popularity.
///
/// True only when the build embedded the real `popular-top100000-v1.json`, whose
/// order IS the popularity ranking. False for the metadata-primer fallback,
/// which is alphabetical and holds only the primer's top-N names — a corpus that
/// can support neither a "rank #N" claim nor a comparison of two names' relative
/// popularity. Callers that reason about rank must check this first.
pub fn popular_package_names_are_ranked() -> bool {
    option_env!("AUBE_POPULAR_NAMES_RANKED").is_some()
}

/// Ranked public npm package names used as typo/squatting reference data.
///
/// Release builds embed the top 100,000 names, most-downloaded first. Development
/// and downstream builds without the generated artifact fall back to the
/// metadata-primer names, so callers always get a valid newline-delimited corpus
/// — but that fallback is NOT ranked; see [`popular_package_names_are_ranked`].
pub fn popular_package_names() -> &'static str {
    POPULAR_NAMES
        .get_or_init(|| {
            let decoded = zstd::stream::decode_all(Cursor::new(POPULAR_NAMES_BLOB)).ok()?;
            String::from_utf8(decoded).ok()
        })
        .as_deref()
        .unwrap_or_default()
}

fn generated_at() -> Option<&'static String> {
    GENERATED_AT
        .get_or_init(|| {
            let secs = generated_at_secs()?;
            Some(crate::types::format_iso8601_utc(secs))
        })
        .as_ref()
}

/// The primer's build date as epoch seconds (the mtime of the source primer at
/// compile time, stamped into `AUBE_PRIMER_GENERATED_AT` by `build.rs`). `None`
/// when the stamp is absent — an empty primer, or a build that didn't set it.
/// Used by the TTL gate; `generated_at()` formats the same value as ISO-8601.
fn generated_at_secs() -> Option<u64> {
    *GENERATED_AT_SECS.get_or_init(|| option_env!("AUBE_PRIMER_GENERATED_AT")?.parse().ok())
}

fn auto_prune_once() {
    AUTO_PRUNED.get_or_init(|| {
        if let Some(dir) = primer_cache_dir() {
            auto_prune(&dir);
        }
    });
}

fn auto_prune(dir: &Path) {
    if !random_byte().is_multiple_of(AUTO_PRUNE_DENOMINATOR) {
        return;
    }
    if let Err(e) = prune_old(dir, PRUNE_AGE, false, Some(AUTO_PRUNE_COOLDOWN)) {
        tracing::debug!("failed to prune old primer cache files: {e}");
    }
}

pub fn prune_cache(dry_run: bool, age: Duration) -> std::io::Result<PruneStats> {
    let Some(dir) = primer_cache_dir() else {
        return Ok(PruneStats::default());
    };
    prune_old(&dir, age, dry_run, None)
}

fn prune_old(
    dir: &Path,
    age: Duration,
    dry_run: bool,
    sentinel_cooldown: Option<Duration>,
) -> std::io::Result<PruneStats> {
    let mut stats = PruneStats::default();
    std::fs::create_dir_all(dir)?;
    let sentinel = dir.join(".auto_prune");
    if let Some(cooldown) = sentinel_cooldown
        && let Ok(modified) = sentinel.metadata().and_then(|m| m.modified())
        && modified.elapsed().unwrap_or_default() < cooldown
    {
        return Ok(stats);
    }
    if sentinel_cooldown.is_some() {
        touch(&sentinel)?;
    }
    let entries = std::fs::read_dir(dir)?;
    for entry in entries {
        let entry = entry?;
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        if !is_primer_cache_file(name) {
            continue;
        }
        let metadata = entry.metadata()?;
        if metadata.modified()?.elapsed().unwrap_or_default() > age {
            stats.files += 1;
            stats.bytes += metadata.len();
            if !dry_run {
                std::fs::remove_file(&path)?;
            }
        }
    }
    Ok(stats)
}

fn touch(path: &Path) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(path)?
        .write_all(b"\n")
}

fn is_primer_cache_file(name: &str) -> bool {
    name.starts_with(&format!("{PRIMER_FORMAT}-")) && name.ends_with(".rkyv")
}

fn random_byte() -> u8 {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or_default();
    (nanos as u8) ^ (std::process::id() as u8)
}

fn primer_cache_dir() -> Option<PathBuf> {
    // First-class config knob, read under the active embedder's brand
    // (`AUBE_CACHE_DIR` for standalone aube, `<BRAND>_CACHE_DIR` for an embedder
    // with its own `config_env_prefix`) via `config_env` — never the branded
    // `AUBE_*` form under such a host.
    if let Some(base) = aube_util::env::config_env("CACHE_DIR") {
        return Some(PathBuf::from(base).join("primer"));
    }
    // Beside the packument cache, wherever the store puts that.
    aube_store::dirs::cache_dir().map(|dir| dir.join("primer"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_seed_is_kept_where_xdg_cache_home_says() {
        let home = std::env::temp_dir().join("seed-cache-home");
        if std::env::var_os("XDG_CACHE_HOME").as_deref() == Some(home.as_os_str()) {
            let kept = home.join("aube").join("primer");
            return assert_eq!(primer_cache_dir(), Some(kept));
        }
        // In a process of its own, because a variable belongs to the whole process.
        let run = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "primer::tests::the_seed_is_kept_where_xdg_cache_home_says",
            ])
            .env("XDG_CACHE_HOME", &home)
            .env_remove("AUBE_CACHE_DIR")
            .output()
            .unwrap();
        let output = String::from_utf8_lossy(&run.stdout);
        assert!(output.contains("1 passed"), "{output}");
    }

    /// The pure TTL gate: unlimited always consults; a finite TTL consults only
    /// while the binary is younger than the TTL; an unknown build date is never
    /// treated as expired (so a finite TTL can't silently kill a primer whose
    /// age can't be computed).
    #[test]
    fn within_ttl_gates_on_age_relative_to_build_date() {
        let day = 86_400;
        let built = 1_000_000_000; // arbitrary fixed build epoch
        // Unlimited (None) → always consult, regardless of age.
        assert!(within_ttl(None, Some(built), built + 10 * 365 * day));
        // Finite 30d TTL: young binary consults, aged binary does not.
        let ttl = Some(Duration::from_secs(30 * day));
        assert!(within_ttl(ttl, Some(built), built + 29 * day)); // within
        assert!(within_ttl(ttl, Some(built), built)); // same instant
        assert!(!within_ttl(ttl, Some(built), built + 31 * day)); // expired
        assert!(!within_ttl(ttl, Some(built), built + 30 * day)); // boundary: not < ttl
        // Unknown build date → never expired even under a finite TTL.
        assert!(within_ttl(ttl, None, built + 10 * 365 * day));
        // Clock skew (now < built) saturates to 0 elapsed → still within.
        assert!(within_ttl(ttl, Some(built), built - day));
    }

    /// The generator stores `engines`, `funding`, `os`, `cpu`, `libc`,
    /// `license` and the `NpmOnly` keys as the registry serves them, and they
    /// reach the resolver as the registry client would parse them: a legacy
    /// array `engines`, a list of sponsors, a bare-string `os`, a list of
    /// licenses and `workspaces` intact.
    #[test]
    fn primer_keeps_engines_funding_and_platform_as_declared() {
        let stored: PrimerVersionMetadata = serde_json::from_value(serde_json::json!({
            "e": r#"["node >= 0.8.0"]"#,
            "f": r#"[{"type":"github","url":"https://example.com/a"},"https://example.com/b"]"#,
            "os": r#""darwin""#,
            "cpu": r#"["x64","arm64"]"#,
            "libc": "[null]",
            "l": r#"[{"type":"BSD","url":"https://example.com/BSD"}]"#,
            "n": r#"{"workspaces":["packages/*"]}"#,
        }))
        .unwrap();
        let meta = stored.to_version_metadata("pkg", "1.0.0");
        assert_eq!(
            meta.license.declared(),
            Some(&serde_json::json!([{"type": "BSD", "url": "https://example.com/BSD"}]))
        );
        assert_eq!(meta.license.summary(), Some("BSD"));
        assert_eq!(
            meta.npm_only.get("workspaces"),
            Some(&serde_json::json!(["packages/*"]))
        );
        assert_eq!(meta.os.as_slice(), ["darwin"]);
        assert_eq!(
            meta.os.declared().as_deref(),
            Some(&serde_json::json!("darwin"))
        );
        assert_eq!(meta.cpu.as_slice(), ["x64", "arm64"]);
        assert!(meta.libc.is_empty());
        assert_eq!(
            meta.libc.declared().as_deref(),
            Some(&serde_json::json!([null]))
        );
        assert_eq!(
            meta.engines.declared(),
            Some(&serde_json::json!(["node >= 0.8.0"]))
        );
        assert_eq!(
            meta.funding.declared(),
            Some(&serde_json::json!([
                {"type": "github", "url": "https://example.com/a"},
                "https://example.com/b"
            ]))
        );
        let url_only: PrimerVersionMetadata =
            serde_json::from_value(serde_json::json!({ "f": r#""https://example.com/c""# }))
                .unwrap();
        assert_eq!(
            url_only
                .to_version_metadata("pkg", "1.0.0")
                .funding
                .declared(),
            Some(&serde_json::json!({"url": "https://example.com/c"}))
        );
    }

    /// The generator writes the `NpmOnly` keys it lists, so that list is
    /// `NpmOnly::KEYS`.
    #[test]
    fn generator_stores_every_npm_only_key() {
        let script = include_str!("../../../scripts/generate-primer.mjs");
        let listed = script
            .split_once("function npmOnlyJson(")
            .and_then(|(_, body)| body.split_once("const keys = ["))
            .and_then(|(_, list)| list.split_once(']'))
            .map(|(list, _)| {
                list.split(',')
                    .map(|key| key.trim().trim_matches('\''))
                    .filter(|key| !key.is_empty())
                    .collect::<Vec<_>>()
            })
            .expect("generate-primer.mjs lists its NpmOnly keys in npmOnlyJson");
        assert_eq!(listed, aube_registry::NpmOnly::KEYS);
    }

    /// The bundled primer carries what the generator fetched: popular
    /// packages list several sponsors, and every one of them survives.
    #[test]
    fn bundled_primer_keeps_every_sponsor() {
        if PRIMER_BLOB.is_empty() {
            return;
        }
        let several_sponsors = names().any(|name| {
            super::get(name).is_some_and(|seed| {
                seed.packument().versions.values().any(|meta| {
                    meta.funding
                        .declared()
                        .and_then(serde_json::Value::as_array)
                        .is_some_and(|sponsors| sponsors.len() > 1)
                })
            })
        });
        assert!(several_sponsors, "no primer package lists two sponsors");
    }

    /// The generator reads full packuments, which carry `scripts` and not
    /// the registry's computed `hasInstallScript` (`esbuild`, a top-100
    /// package, runs a postinstall).
    #[test]
    fn bundled_primer_knows_install_scripts() {
        if PRIMER_BLOB.is_empty() {
            return;
        }
        let any_install_script = names().any(|name| {
            super::get(name).is_some_and(|seed| {
                seed.packument()
                    .versions
                    .values()
                    .any(|meta| meta.has_install_script)
            })
        });
        assert!(
            any_install_script,
            "no primer package has an install script"
        );
    }

    #[test]
    fn every_bundled_package_is_found_and_no_other() {
        let mut found = 0;
        for name in names() {
            let seed = super::get(name).unwrap_or_else(|| panic!("no seed for {name}"));
            assert_eq!(seed.packument.name, name);
            assert!(super::get(&format!("{name}!")).is_none());
            assert!(super::get(&name[..name.len() - 1]).is_none_or(|s| s.packument.name != name));
            found += 1;
        }
        assert_eq!(found == 0, PRIMER_BLOB.is_empty());
        assert!(super::get("").is_none());
    }

    #[test]
    fn bundled_popular_names_load() {
        let names = popular_package_names();
        if !PRIMER_BLOB.is_empty() {
            assert!(!names.is_empty());
        }
        assert!(names.lines().all(|name| !name.is_empty()));
    }

    // The ranked flag is what consumers gate rank-based judgements on, so it must
    // never claim a ranking the embedded corpus cannot back. The real file is
    // exactly POPULAR_NAMES_TOP entries (build.rs rejects any other length under
    // the require guard); the alphabetical primer fallback is far smaller.
    #[test]
    fn ranked_flag_matches_the_embedded_corpus() {
        if popular_package_names_are_ranked() {
            assert_eq!(
                popular_package_names().lines().count(),
                100_000,
                "a ranked corpus must be the full popular-top100000 list"
            );
        }
    }

    #[test]
    fn bundled_primer_synthesizes_tarball_urls() {
        // The generator omits the tarball URL when it matches the
        // deterministic `{registry}/{name}/-/{unscoped}-{version}.tgz`
        // pattern. Verify the runtime fills it in correctly: every
        // dist must surface a tarball URL whose path segments match
        // the package name + version we asked for, so a synthesis bug
        // that drops or swaps either field can't pass silently.
        let Some(name) = names().next() else {
            return;
        };
        let packument = super::get(name).expect("primer hit").packument();
        let (version, meta) = packument
            .versions
            .iter()
            .find(|(_, v)| v.dist.is_some())
            .expect("packument has at least one version with dist metadata");
        let dist = meta.dist.as_ref().unwrap();
        assert!(
            dist.tarball.starts_with("https://"),
            "tarball: {}",
            dist.tarball
        );
        assert!(dist.tarball.ends_with(".tgz"), "tarball: {}", dist.tarball);
        assert!(
            dist.tarball.contains(name),
            "tarball {} missing package name {name}",
            dist.tarball,
        );
        assert!(
            dist.tarball.contains(version),
            "tarball {} missing version {version}",
            dist.tarball,
        );
    }

    #[test]
    fn deterministic_tarball_url_handles_scoped_names() {
        assert_eq!(
            deterministic_tarball_url("react", "18.2.0"),
            "https://registry.npmjs.org/react/-/react-18.2.0.tgz"
        );
        assert_eq!(
            deterministic_tarball_url("@types/node", "20.10.0"),
            "https://registry.npmjs.org/@types/node/-/node-20.10.0.tgz"
        );
    }

    #[test]
    fn primer_cache_file_match_is_narrow() {
        assert!(is_primer_cache_file("rkyv-v1-abc.rkyv"));
        assert!(!is_primer_cache_file(".auto_prune"));
        assert!(!is_primer_cache_file("rkyv-v1-abc.tmp"));
        assert!(!is_primer_cache_file("other-v1-abc.rkyv"));
    }

    #[test]
    fn prune_removes_old_extracted_primer_files() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();
        std::fs::write(dir.join("rkyv-v1-old-0-old.rkyv"), "{}").unwrap();
        std::fs::write(dir.join("packument.json"), "{}").unwrap();
        let stats = prune_old(dir, Duration::from_secs(0), false, None).unwrap();
        assert_eq!(stats.files, 1);
        assert!(!dir.join("rkyv-v1-old-0-old.rkyv").exists());
        assert!(dir.join("packument.json").exists());
    }

    #[test]
    fn prune_sentinel_uses_own_cooldown() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();
        let primer_file = dir.join("rkyv-v1-old-0-old.rkyv");
        std::fs::write(&primer_file, "{}").unwrap();
        touch(&dir.join(".auto_prune")).unwrap();

        let stats = prune_old(
            dir,
            Duration::from_secs(0),
            false,
            Some(Duration::from_secs(60)),
        )
        .unwrap();

        assert_eq!(stats.files, 0);
        assert!(primer_file.exists());
    }
}
