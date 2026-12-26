use serde::de::{DeserializeSeed, IgnoredAny, MapAccess, SeqAccess, Visitor};
use serde::{Deserialize, Deserializer, Serialize};
use std::collections::BTreeMap;
use std::fmt;

pub use aube_util::NetworkMode;

// The registry client is https-only; without a TLS backend every request
// would fail at runtime with an opaque scheme error. Fail at compile time
// instead so embedders disabling default features re-enable `rustls`
// (the only supported backend — see the TLS policy in CLAUDE.md).
#[cfg(not(feature = "rustls"))]
compile_error!("aube-registry requires the `rustls` feature");

// Visitor helper macros — each tolerant deserializer below picks the
// subset that matches its custom handlers. Splitting these granularly
// is what lets a visitor keep its own `visit_seq` or `visit_map`
// without colliding on duplicate method definitions.

/// Visit-primitives-as-default + `visit_some` re-entry. Covers the
/// shapes that have no structural content: `null`, bool, integer,
/// float. Every tolerant visitor in this file wants this.
macro_rules! visit_primitives_to {
    ($de:lifetime, $default:expr) => {
        fn visit_unit<E: serde::de::Error>(self) -> Result<Self::Value, E> {
            Ok($default)
        }
        fn visit_none<E: serde::de::Error>(self) -> Result<Self::Value, E> {
            Ok($default)
        }
        fn visit_some<D2: Deserializer<$de>>(self, d: D2) -> Result<Self::Value, D2::Error> {
            d.deserialize_any(self)
        }
        fn visit_bool<E: serde::de::Error>(self, _: bool) -> Result<Self::Value, E> {
            Ok($default)
        }
        fn visit_i64<E: serde::de::Error>(self, _: i64) -> Result<Self::Value, E> {
            Ok($default)
        }
        fn visit_u64<E: serde::de::Error>(self, _: u64) -> Result<Self::Value, E> {
            Ok($default)
        }
        fn visit_f64<E: serde::de::Error>(self, _: f64) -> Result<Self::Value, E> {
            Ok($default)
        }
    };
}

/// Drain a JSON array and return `$default`. Pulled into a macro because
/// the `Visitor::visit_seq` signature varies by `'de` lifetime and
/// `A: SeqAccess<'de>` bounds — same body, different traits.
macro_rules! visit_seq_to {
    ($de:lifetime, $default:expr) => {
        fn visit_seq<A: SeqAccess<$de>>(self, mut access: A) -> Result<Self::Value, A::Error> {
            while access.next_element::<IgnoredAny>()?.is_some() {}
            Ok($default)
        }
    };
}

/// Drain a JSON object and return `$default`.
macro_rules! visit_map_to {
    ($de:lifetime, $default:expr) => {
        fn visit_map<A: MapAccess<$de>>(self, mut access: A) -> Result<Self::Value, A::Error> {
            while access.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
            Ok($default)
        }
    };
}

/// Drop strings: `visit_str` / `visit_string` → `$default`. Used by the
/// `*_to_none_via_any` visitors that consider strings non-applicable
/// (e.g. `npm_user_tolerant`, which only accepts objects).
macro_rules! visit_strings_to {
    ($de:lifetime, $default:expr) => {
        fn visit_str<E: serde::de::Error>(self, _: &str) -> Result<Self::Value, E> {
            Ok($default)
        }
        fn visit_string<E: serde::de::Error>(self, _: String) -> Result<Self::Value, E> {
            Ok($default)
        }
    };
}

/// Deserialize a `BTreeMap<String, String>` tolerant to any non-string
/// value — both at the whole-map level (`"dist-tags": null` → empty
/// map) and at the value level (`{"latest": null}` or
/// `{"vows": {"version": "0.6.4", ...}}` → entry dropped).
///
/// Two real-world sources of non-string values:
///
/// 1. Registry proxies (notably JFrog Artifactory's npm remote) emit
///    `null` in places where npmjs.org always emits a string: stripped
///    / tombstoned `dist-tags` values, per-version `time` entries for
///    deleted versions, or dep-map entries that were redacted by a
///    mirroring filter.
/// 2. Ancient publishes — some packages from the 2012–2013 era
///    (`deep-diff@0.1.0`, for example) have `devDependencies` entries
///    shaped like `{"version": "0.6.4", "dependencies": {...}}`
///    instead of a plain version string, because an old npm client
///    serialized a resolved tree into the manifest.
///
/// A strict `BTreeMap<String, String>` shape would fail these with
/// `invalid type: ..., expected a string`, blocking an install of any
/// package whose packument merely *lists* an affected version — even
/// when the user's range doesn't select it. Drop the unparseable
/// entries so the resolver sees the same shape npmjs would have served
/// for a modern publish. pnpm and bun behave the same way.
///
/// Implemented as a direct serde `Visitor` rather than buffering
/// through `serde_json::Value` — the dep-object case (Value 2 above)
/// would otherwise allocate a nested `Map<String, Value>` per dropped
/// entry. The proptest suite in `tests/tolerant_deserializers.rs`
/// pins down parity with the old `Value`-based behavior.
fn non_string_tolerant_map<'de, D>(de: D) -> Result<BTreeMap<String, String>, D::Error>
where
    D: Deserializer<'de>,
{
    struct V;

    impl<'de> Visitor<'de> for V {
        type Value = BTreeMap<String, String>;

        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("null or an object mapping strings to strings")
        }

        fn visit_unit<E: serde::de::Error>(self) -> Result<Self::Value, E> {
            Ok(BTreeMap::new())
        }

        fn visit_none<E: serde::de::Error>(self) -> Result<Self::Value, E> {
            Ok(BTreeMap::new())
        }

        fn visit_some<D2: Deserializer<'de>>(self, d: D2) -> Result<Self::Value, D2::Error> {
            d.deserialize_any(self)
        }

        fn visit_map<A: MapAccess<'de>>(self, mut access: A) -> Result<Self::Value, A::Error> {
            let mut out = BTreeMap::new();
            while let Some(key) = access.next_key::<String>()? {
                let MaybeString(maybe) = access.next_value()?;
                if let Some(s) = maybe {
                    out.insert(key, s);
                }
            }
            Ok(out)
        }
    }

    de.deserialize_any(V)
}

/// A packument's `time`. An empty string dates nothing, as in pnpm.
fn publish_times<'de, D>(de: D) -> Result<BTreeMap<String, String>, D::Error>
where
    D: Deserializer<'de>,
{
    let mut times = non_string_tolerant_map(de)?;
    times.retain(|_, time| !time.is_empty());
    Ok(times)
}

pub mod client;
pub mod config;
pub mod jsr;
pub mod osv_bloom_client;
pub mod osv_mirror;
mod package;
pub mod slow_metadata;
pub mod supply_chain;

// Packuments and `package.json` files share the `bundledDependencies`
// shape, so the registry crate borrows the type from `aube-manifest`
// rather than defining its own copy. Re-exported for resolver callers
// that already import this crate.
pub use aube_manifest::{Bin, BundledDependencies, Engines, Funding, License, NpmOnly, Platform};
pub use aube_util::NamedRegistry;
pub use aube_util::url::{registry_host_key, registry_share};
pub use package::RegistryPackage;

/// Drop from `dependencies` every name `optional_dependencies` also declares.
///
/// A name in both maps is ONE edge, and it is optional: npm's Arborist loads
/// `optionalDependencies` after `dependencies` so the optional edge replaces
/// the required one, and pnpm marks any name `optionalDependencies` lists as
/// optional. Publishers that list their platform bindings in both maps
/// (`typescript@7.1.1-rc` lists all 21 in both) would otherwise turn a binding
/// the registry lacks into a fatal required edge. Every reader of a published
/// manifest runs this. `aube_resolver`'s manifest rewrites do the same for what an
/// extension or a `readPackage` hook adds.
pub fn drop_optional_overlap(
    dependencies: &mut BTreeMap<String, String>,
    optional_dependencies: &BTreeMap<String, String>,
) {
    if !optional_dependencies.is_empty() {
        dependencies.retain(|name, _| !optional_dependencies.contains_key(name));
    }
}

/// A packument (package document) from the npm registry.
/// This is the metadata for all versions of a package.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Packument {
    pub name: String,
    #[serde(default, deserialize_with = "non_empty_string")]
    pub modified: Option<String>,
    #[serde(default)]
    pub versions: BTreeMap<String, VersionMetadata>,
    #[serde(
        rename = "dist-tags",
        default,
        deserialize_with = "non_string_tolerant_map"
    )]
    pub dist_tags: BTreeMap<String, String>,
    /// Per-version publish timestamps (ISO-8601). Populated
    /// opportunistically: npmjs.org's corgi (abbreviated) packument
    /// omits `time`, but Verdaccio v5.15.1+ includes it in corgi, and
    /// the full-packument path used for `--resolution-mode=time-based`
    /// and `minimumReleaseAge` always carries it. When present, the
    /// resolver round-trips it into the lockfile's top-level `time:`
    /// block — matching pnpm's `publishedAt` wiring — and, in
    /// time-based mode, uses it to derive the publish-date cutoff.
    #[serde(default, deserialize_with = "publish_times")]
    pub time: BTreeMap<String, String>,
}

/// Whether a packument's `time` map dates any version. A full packument always
/// has the `created` and `modified` keys, also from a registry that keeps no
/// publish times.
pub fn dates_versions(time: &BTreeMap<String, String>) -> bool {
    time.keys().any(|key| key != "created" && key != "modified")
}

/// Whether it dates each of `versions`, which are all the packument has. Some
/// registries date only what they published themselves, and pnpm 11 takes one of
/// those for a registry that keeps no publish times.
pub fn dates_all_versions<'a>(
    time: &BTreeMap<String, String>,
    versions: impl IntoIterator<Item = &'a String>,
) -> bool {
    dates_versions(time) && versions.into_iter().all(|it| time.contains_key(it))
}

/// The subset of a full packument needed to enforce publish-time and
/// trust-downgrade policies for an exact version. Deserializing this shape
/// skips dependency maps and distribution metadata for every historical
/// release, avoiding the large retained heap of a full [`Packument`].
/// Serializable so the lockfile trust-policy validator can persist it in
/// its compact on-disk cache (`trust-history-v2/`).
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct PackumentTrustHistory {
    #[serde(default, deserialize_with = "publish_times")]
    pub time: BTreeMap<String, String>,
    #[serde(default)]
    pub versions: BTreeMap<String, VersionTrustMetadata>,
}

/// One exact release plus the compact history needed for time and trust
/// policy checks. The full registry document is decoded in a single pass:
/// the selected release uses [`VersionMetadata`], while every other release
/// uses [`VersionTrustMetadata`].
#[derive(Debug)]
pub struct ExactVersionPackument {
    pub metadata: VersionMetadata,
    pub history: PackumentTrustHistory,
}

pub(crate) struct ExactVersionPackumentSeed<'a> {
    pub version: &'a str,
}

impl<'de> DeserializeSeed<'de> for ExactVersionPackumentSeed<'_> {
    type Value = ExactVersionPackument;

    fn deserialize<D>(self, deserializer: D) -> Result<Self::Value, D::Error>
    where
        D: Deserializer<'de>,
    {
        deserializer.deserialize_map(ExactVersionPackumentVisitor {
            version: self.version,
        })
    }
}

struct ExactVersionPackumentVisitor<'a> {
    version: &'a str,
}

impl<'de> Visitor<'de> for ExactVersionPackumentVisitor<'_> {
    type Value = ExactVersionPackument;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("an npm packument containing the requested exact version")
    }

    fn visit_map<A>(self, mut access: A) -> Result<Self::Value, A::Error>
    where
        A: MapAccess<'de>,
    {
        let mut metadata = None;
        let mut history = BTreeMap::new();
        let mut time = BTreeMap::new();

        while let Some(field) = access.next_key::<String>()? {
            match field.as_str() {
                "versions" => {
                    let decoded = access.next_value_seed(ExactVersionMapSeed {
                        version: self.version,
                    })?;
                    metadata = decoded.0;
                    history = decoded.1;
                }
                "time" => {
                    time = access.next_value::<TolerantPublishTimes>()?.0;
                }
                _ => {
                    access.next_value::<IgnoredAny>()?;
                }
            }
        }

        let metadata = metadata.ok_or_else(|| {
            serde::de::Error::custom(format!(
                "packument does not contain requested version {}",
                self.version
            ))
        })?;
        Ok(ExactVersionPackument {
            metadata,
            history: PackumentTrustHistory {
                time,
                versions: history,
            },
        })
    }
}

struct ExactVersionMapSeed<'a> {
    version: &'a str,
}

impl<'de> DeserializeSeed<'de> for ExactVersionMapSeed<'_> {
    type Value = (
        Option<VersionMetadata>,
        BTreeMap<String, VersionTrustMetadata>,
    );

    fn deserialize<D>(self, deserializer: D) -> Result<Self::Value, D::Error>
    where
        D: Deserializer<'de>,
    {
        deserializer.deserialize_map(ExactVersionMapVisitor {
            version: self.version,
        })
    }
}

struct ExactVersionMapVisitor<'a> {
    version: &'a str,
}

impl<'de> Visitor<'de> for ExactVersionMapVisitor<'_> {
    type Value = (
        Option<VersionMetadata>,
        BTreeMap<String, VersionTrustMetadata>,
    );

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("an npm packument versions map")
    }

    fn visit_map<A>(self, mut access: A) -> Result<Self::Value, A::Error>
    where
        A: MapAccess<'de>,
    {
        let mut metadata = None;
        let mut history = BTreeMap::new();
        while let Some(version) = access.next_key::<String>()? {
            if version == self.version {
                metadata = Some(access.next_value::<VersionMetadata>()?);
            } else {
                history.insert(version, access.next_value::<VersionTrustMetadata>()?);
            }
        }
        Ok((metadata, history))
    }
}

#[derive(Deserialize)]
#[serde(transparent)]
struct TolerantPublishTimes(#[serde(deserialize_with = "publish_times")] BTreeMap<String, String>);

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct VersionTrustMetadata {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approver: Option<serde_json::Value>,
    #[serde(
        default,
        rename = "_npmUser",
        deserialize_with = "npm_user_tolerant",
        skip_serializing_if = "Option::is_none"
    )]
    pub npm_user: Option<NpmUser>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dist: Option<VersionTrustDist>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct VersionTrustDist {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attestations: Option<Attestations>,
}

/// Metadata for a specific version of a package.
///
/// Deserializes via `VersionMetadataRaw` (`#[serde(from = ...)]`) so
/// that publishes carrying *both* `bundledDependencies` (canonical) and
/// `bundleDependencies` (deprecated alias) parse cleanly. serde's plain
/// `#[serde(alias = ...)]` rejects that as a duplicate field, which
/// blocks installs of every version of every package that ships both
/// keys (e.g. `@lingui/message-utils@>=5.2.0`).
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", from = "VersionMetadataRaw")]
pub struct VersionMetadata {
    pub name: String,
    pub version: String,
    #[serde(default, deserialize_with = "non_string_tolerant_map")]
    pub dependencies: BTreeMap<String, String>,
    #[serde(default, deserialize_with = "non_string_tolerant_map")]
    pub dev_dependencies: BTreeMap<String, String>,
    #[serde(default, deserialize_with = "non_string_tolerant_map")]
    pub peer_dependencies: BTreeMap<String, String>,
    #[serde(default)]
    pub peer_dependencies_meta: BTreeMap<String, PeerDepMeta>,
    #[serde(default, deserialize_with = "non_string_tolerant_map")]
    pub optional_dependencies: BTreeMap<String, String>,
    /// `bundledDependencies` from the packument. Either a list of dep
    /// names or `true` (meaning "bundle every `dependencies` entry").
    /// Packages listed here are shipped inside the parent tarball, so
    /// the resolver must not recurse into them. npm serializes this
    /// under both `bundledDependencies` and `bundleDependencies`; on
    /// deserialize we accept either, and prefer the canonical when both
    /// are present (handled in `VersionMetadataRaw`).
    pub bundled_dependencies: Option<BundledDependencies>,
    pub dist: Option<Dist>,
    /// `os`, `cpu` and `libc` as declared: platform checks read the string
    /// entries, and npm's lockfile copies `"os": "darwin"` as a string.
    #[serde(default, skip_serializing_if = "Platform::is_unset")]
    pub os: Platform,
    #[serde(default, skip_serializing_if = "Platform::is_unset")]
    pub cpu: Platform,
    #[serde(default, skip_serializing_if = "Platform::is_unset")]
    pub libc: Platform,
    /// `engines:` from the package manifest, as declared: npm's lockfile
    /// copies it verbatim, the legacy pre-npm-2.x array
    /// (`"engines": ["node >= 0.8.0"]`, `madge@0.0.1`) included, and
    /// pnpm's writes its `{node: '>=8'}` ranges. Any shape parses, so one
    /// ancient version cannot fail the whole packument.
    #[serde(default, skip_serializing_if = "Engines::is_unset")]
    pub engines: Engines,
    /// `license:` as npm's lockfile records it: an old `{type, url}`
    /// object becomes its `type`, and a list of licenses is kept whole.
    /// Any shape parses, so one odd version cannot fail the packument.
    #[serde(default, skip_serializing_if = "License::is_unset")]
    pub license: License,
    /// `funding:` as npm's lockfile records it: a URL string becomes
    /// `{url: …}`, and an object or an array of sponsors is kept whole.
    #[serde(default, skip_serializing_if = "Funding::is_unset")]
    pub funding: Funding,
    /// `workspaces` and `acceptDependencies`, which only npm's lockfile
    /// records. Written beside the other fields, as the registry serves
    /// them.
    #[serde(flatten)]
    pub npm_only: NpmOnly,
    /// `bin` as declared, which bun's lockfile copies; [`Bin::commands`]
    /// names each command for everything else.
    #[serde(
        default,
        skip_serializing_if = "Bin::is_unset",
        deserialize_with = "cached_bin"
    )]
    pub bin: Bin,
    /// `directories.bin` as declared: a directory whose every file is a
    /// command. bun's lockfile records it as `binDir` for a package with no
    /// `bin`; the linker reads it off the installed manifest.
    #[serde(
        default,
        rename = "directories",
        skip_serializing_if = "Option::is_none",
        serialize_with = "directories_bin_out",
        deserialize_with = "directories_bin"
    )]
    pub bin_dir: Option<String>,
    #[serde(default, deserialize_with = "tolerant_bool")]
    pub has_install_script: bool,
    /// A non-registry package's manifest declares `preprepare`, `prepare` or
    /// `postprepare`, which bun's lockfile counts as install scripts for such
    /// a package. A registry's metadata never sets it: bun takes the
    /// registry's `hasInstallScript` there.
    #[serde(skip)]
    pub has_prepare_script: bool,
    /// `version` stands in for one that a non-registry package's manifest doesn't have.
    #[serde(skip)]
    pub version_missing: bool,
    /// Deprecation message from the registry, if this version is deprecated.
    #[serde(default, deserialize_with = "non_empty_string")]
    pub deprecated: Option<String>,
    /// npm staged-publish approval metadata. When present, the
    /// resolver treats it as the strongest trust evidence because the
    /// publish went through a registry-side approval flow.
    #[serde(default)]
    pub approver: Option<serde_json::Value>,
    /// `_npmUser` block from the packument, when present. The
    /// trust-policy check reads `_npmUser.trustedPublisher` as the
    /// strongest trust-evidence signal (npm's "trusted publishers"
    /// feature, OIDC-backed). Some old packuments emit `_npmUser` as
    /// a `"name <email>"` string rather than an object — that shape
    /// degrades to `None` instead of failing the whole packument.
    #[serde(default, rename = "_npmUser", deserialize_with = "npm_user_tolerant")]
    pub npm_user: Option<NpmUser>,
}

/// Deserialize-only mirror of [`VersionMetadata`] that splits the
/// `bundled_dependencies` field into two name-distinct slots so a
/// payload carrying *both* `bundledDependencies` and `bundleDependencies`
/// (e.g. `@lingui/message-utils@5.2.0`+) doesn't trip serde's duplicate
/// field check the way `#[serde(alias = ...)]` does. The canonical
/// spelling wins on merge — keeps parity with what npm renders for the
/// installed-tree view of the same package.
///
/// **Maintenance invariant:** every non-`bundled_dependencies` field
/// here must mirror its counterpart on [`VersionMetadata`] *byte-for-byte*
/// in serde attributes (`rename`, `deserialize_with`, `default`, etc.).
/// The `From` impl below catches missing fields at compile time, but
/// **attribute drift is silent** — e.g. dropping a `deserialize_with`
/// here makes the deserialize path strict on shapes the public type
/// silently tolerates. When adding or modifying a field on
/// `VersionMetadata`, update this struct in lockstep.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct VersionMetadataRaw {
    name: String,
    version: String,
    #[serde(default, deserialize_with = "non_string_tolerant_map")]
    dependencies: BTreeMap<String, String>,
    #[serde(default, deserialize_with = "non_string_tolerant_map")]
    dev_dependencies: BTreeMap<String, String>,
    #[serde(default, deserialize_with = "non_string_tolerant_map")]
    peer_dependencies: BTreeMap<String, String>,
    #[serde(default)]
    peer_dependencies_meta: BTreeMap<String, PeerDepMeta>,
    #[serde(default, deserialize_with = "non_string_tolerant_map")]
    optional_dependencies: BTreeMap<String, String>,
    #[serde(default, rename = "bundledDependencies")]
    bundled_dependencies: Option<BundledDependencies>,
    #[serde(default, rename = "bundleDependencies")]
    bundle_dependencies_alias: Option<BundledDependencies>,
    dist: Option<Dist>,
    #[serde(default)]
    os: Platform,
    #[serde(default)]
    cpu: Platform,
    #[serde(default)]
    libc: Platform,
    #[serde(default, skip_serializing_if = "Engines::is_unset")]
    engines: Engines,
    #[serde(default, skip_serializing_if = "License::is_unset")]
    license: License,
    #[serde(default, skip_serializing_if = "Funding::is_unset")]
    funding: Funding,
    /// The [`NpmOnly`] keys, read one field each: a flattened map would
    /// buffer every version object of a large packument.
    #[serde(default)]
    accept_dependencies: Option<serde_json::Value>,
    #[serde(default)]
    workspaces: Option<serde_json::Value>,
    #[serde(
        default,
        skip_serializing_if = "Bin::is_unset",
        deserialize_with = "cached_bin"
    )]
    bin: Bin,
    #[serde(
        default,
        rename = "directories",
        skip_serializing_if = "Option::is_none",
        serialize_with = "directories_bin_out",
        deserialize_with = "directories_bin"
    )]
    bin_dir: Option<String>,
    #[serde(default, deserialize_with = "tolerant_bool")]
    has_install_script: bool,
    /// The full packument carries `scripts` but not the registry's
    /// computed `hasInstallScript`, which only the abbreviated one has.
    /// npm counts either (Arborist's `Node.hasInstallScript`).
    #[serde(
        default,
        rename = "scripts",
        deserialize_with = "declares_install_script"
    )]
    declares_install_script: bool,
    #[serde(default, deserialize_with = "non_empty_string")]
    deprecated: Option<String>,
    #[serde(default)]
    approver: Option<serde_json::Value>,
    #[serde(default, rename = "_npmUser", deserialize_with = "npm_user_tolerant")]
    npm_user: Option<NpmUser>,
}

/// A manifest as a `readPackage` hook returns it. A name that the hook left in both
/// dependency sections is still in both, where [`VersionMetadata`] drops one of them.
#[derive(Debug, Deserialize)]
#[serde(from = "VersionMetadataRaw")]
pub struct HookedManifest(pub VersionMetadata);

impl From<VersionMetadataRaw> for HookedManifest {
    fn from(raw: VersionMetadataRaw) -> Self {
        let dependencies = raw.dependencies.clone();
        Self(VersionMetadata {
            dependencies,
            ..raw.into()
        })
    }
}

impl From<VersionMetadataRaw> for VersionMetadata {
    fn from(raw: VersionMetadataRaw) -> Self {
        let mut dependencies = raw.dependencies;
        drop_optional_overlap(&mut dependencies, &raw.optional_dependencies);
        Self {
            name: raw.name,
            version: raw.version,
            dependencies,
            dev_dependencies: raw.dev_dependencies,
            peer_dependencies: raw.peer_dependencies,
            peer_dependencies_meta: raw.peer_dependencies_meta,
            optional_dependencies: raw.optional_dependencies,
            bundled_dependencies: raw.bundled_dependencies.or(raw.bundle_dependencies_alias),
            dist: raw.dist,
            os: raw.os,
            cpu: raw.cpu,
            libc: raw.libc,
            engines: raw.engines,
            license: raw.license,
            funding: raw.funding,
            npm_only: NpmOnly::from_manifest(|key| match key {
                "acceptDependencies" => raw.accept_dependencies.as_ref(),
                "workspaces" => raw.workspaces.as_ref(),
                _ => None,
            }),
            bin: raw.bin,
            bin_dir: raw.bin_dir,
            has_install_script: raw.has_install_script || raw.declares_install_script,
            has_prepare_script: false,
            version_missing: false,
            deprecated: raw.deprecated,
            approver: raw.approver,
            npm_user: raw.npm_user,
        }
    }
}

impl VersionMetadata {
    /// Take what a lockfile records and npm's abbreviated packument leaves out from `own`,
    /// the document that the registry has of this version alone.
    pub(crate) fn complete(&mut self, own: Self) {
        self.libc = own.libc;
        self.license = own.license;
        self.npm_only = own.npm_only;
    }

    /// The `bundledDependencies` names, in the order the manifest declares
    /// them, which npm's and pnpm's lockfiles copy.
    pub fn bundled_names(&self) -> Vec<String> {
        self.bundled_dependencies
            .as_ref()
            .map(|b| {
                b.names(&self.dependencies)
                    .into_iter()
                    .map(String::from)
                    .collect()
            })
            .unwrap_or_default()
    }

    /// A `package.json` from anywhere but a registry (a tarball, a git
    /// checkout, a directory), as the version a registry would serve for it,
    /// so a package carries the same fields whatever its source. Every field
    /// is named here, which is what keeps a field the registry path reads
    /// from missing on the others. A missing `version` is `0.0.0`.
    pub fn from_package_json(manifest: aube_manifest::PackageJson) -> Self {
        use serde_json::Value;
        let extra = |key: &str| manifest.extra.get(key);
        let platform = |key: &str| {
            extra(key)
                .and_then(|value| serde_json::from_value(value.clone()).ok())
                .unwrap_or_default()
        };
        let peer_dependencies_meta = extra("peerDependenciesMeta")
            .and_then(Value::as_object)
            .map(|meta| {
                meta.iter()
                    .map(|(name, entry)| {
                        let optional = entry.get("optional").and_then(Value::as_bool);
                        let optional = optional.unwrap_or(false);
                        (name.clone(), PeerDepMeta { optional })
                    })
                    .collect()
            })
            .unwrap_or_default();
        // `workspaces` is the one npm-only key the manifest parses.
        let workspaces = manifest
            .workspaces
            .as_ref()
            .and_then(|workspaces| serde_json::to_value(workspaces).ok());
        let npm_only = NpmOnly::from_manifest(|key| match key {
            "workspaces" => workspaces.as_ref(),
            key => extra(key),
        });
        // Arborist's `Node.hasInstallScript`.
        let declares = |scripts: [&str; 3]| {
            scripts
                .iter()
                .any(|script| manifest.scripts.get(*script).is_some_and(|s| !s.is_empty()))
        };
        let has_install_script = extra("hasInstallScript") == Some(&Value::Bool(true))
            || declares(["preinstall", "install", "postinstall"]);
        let has_prepare_script = declares(["preprepare", "prepare", "postprepare"]);
        let mut dependencies = manifest.dependencies;
        drop_optional_overlap(&mut dependencies, &manifest.optional_dependencies);
        VersionMetadata {
            name: manifest.name.clone().unwrap_or_default(),
            version: manifest
                .version
                .clone()
                .unwrap_or_else(|| "0.0.0".to_string()),
            os: platform("os"),
            cpu: platform("cpu"),
            libc: platform("libc"),
            license: License::from_declared(extra("license")),
            funding: Funding::from_declared(extra("funding")),
            npm_only,
            bin: extra("bin")
                .cloned()
                .map(Bin::from_declared)
                .unwrap_or_default(),
            bin_dir: extra("directories")
                .and_then(|directories| directories.get("bin"))
                .and_then(Value::as_str)
                .filter(|dir| !dir.is_empty())
                .map(str::to_string),
            has_install_script,
            has_prepare_script,
            version_missing: manifest.version.is_none(),
            deprecated: extra("deprecated")
                .and_then(Value::as_str)
                .filter(|message| !message.is_empty())
                .map(str::to_string),
            peer_dependencies_meta,
            dependencies,
            dev_dependencies: manifest.dev_dependencies,
            peer_dependencies: manifest.peer_dependencies,
            optional_dependencies: manifest.optional_dependencies,
            bundled_dependencies: manifest.bundled_dependencies,
            engines: manifest.engines,
            // What only a registry serves.
            dist: None,
            approver: None,
            npm_user: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq, Default)]
pub struct PeerDepMeta {
    pub optional: bool,
}

/// Hand-rolled so a malformed `peerDependenciesMeta` entry degrades
/// instead of failing the packument. Covers both shapes a mirror can
/// produce: the whole entry being a non-object (`{"react": 1}`) and
/// `optional` itself being off-spec (`{"react": {"optional": {}}}`).
/// Either way the entry reads as `optional: false`, which is what a
/// missing entry already means — so an unparseable value degrades to
/// the stricter reading (peer required) rather than silently relaxing
/// a peer requirement.
impl<'de> Deserialize<'de> for PeerDepMeta {
    fn deserialize<D: Deserializer<'de>>(de: D) -> Result<Self, D::Error> {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = PeerDepMeta;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a peerDependenciesMeta entry or any other JSON value")
            }

            fn visit_map<A: MapAccess<'de>>(self, mut access: A) -> Result<Self::Value, A::Error> {
                let mut optional = false;
                while let Some(key) = access.next_key::<String>()? {
                    if key == "optional" {
                        let MaybeBool(b) = access.next_value()?;
                        optional = b;
                    } else {
                        let _: IgnoredAny = access.next_value()?;
                    }
                }
                Ok(PeerDepMeta { optional })
            }

            visit_primitives_to!('de, PeerDepMeta::default());
            visit_seq_to!('de, PeerDepMeta::default());
            visit_strings_to!('de, PeerDepMeta::default());
        }
        de.deserialize_any(V)
    }
}

#[derive(Debug, Clone, Deserialize, Serialize, Default)]
pub struct NpmUser {
    /// Structured npm trusted-publisher evidence for publishes that came
    /// through OIDC-backed automation (e.g. GitHub Actions). aube's
    /// trust-policy check requires an object with a non-empty `id`.
    #[serde(default, rename = "trustedPublisher")]
    pub trusted_publisher: Option<serde_json::Value>,
    /// Who approved a staged publish.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approver: Option<serde_json::Value>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Dist {
    pub tarball: String,
    /// Strict on purpose, unlike `unpacked_size` below. A malformed
    /// `integrity`/`shasum` aborts the packument parse rather than
    /// degrading to `None`, because `None` here means "install this
    /// tarball with no verification" — a mirror that can rewrite the
    /// field is exactly the one whose bytes must not be trusted
    /// unchecked. Failing loud on an off-spec value is the intended
    /// outcome; do not make these tolerant without deciding that.
    pub integrity: Option<String>,
    pub shasum: Option<String>,
    /// Unpacked tarball size in bytes (`dist.unpackedSize`). Present
    /// on most modern packuments, absent on older ones — used as the
    /// best-effort install-size estimate that the progress bar shows
    /// as `4.2 MB / ~13.8 MB`. Decimal MB to match every other PM.
    #[serde(
        default,
        rename = "unpackedSize",
        deserialize_with = "unpacked_size_tolerant"
    )]
    pub unpacked_size: Option<u64>,
    /// Sigstore attestations block. The trust-policy check reads
    /// `dist.attestations.provenance` as rank-1 trust evidence when
    /// it is an object with an SLSA provenance `predicateType`. aube
    /// validates this metadata shape during install; it does not
    /// cryptographically verify the attached attestation bundle.
    #[serde(default)]
    pub attestations: Option<Attestations>,
}

#[derive(Debug, Clone, Deserialize, Serialize, Default)]
pub struct Attestations {
    #[serde(default)]
    pub provenance: Option<serde_json::Value>,
}

/// Deserialize `dist.unpackedSize` tolerant to any non-integer shape,
/// dropping to `None` rather than failing the packument parse.
///
/// The field is a cosmetic hint — it only feeds the progress bar's
/// `4.2 MB / ~13.8 MB` estimate — so a strict `Option<u64>` traded a
/// wrong pixel for a dead install: one odd value anywhere in the
/// packument aborted the whole resolve with `ERR_AUBE_REGISTRY_ERROR:
/// invalid type: map, expected u64`, and because packument fetches run
/// concurrently the message named whichever fetch lost the race rather
/// than the package actually at fault.
///
/// The tolerance exists for the reasons [`non_string_tolerant_map`]
/// documents (proxy mirrors that rewrite `dist` sub-fields, ancient
/// publishes that serialized a structured value where a scalar
/// belongs). Measured against pnpm on a registry serving
/// `"unpackedSize": {...}`: pnpm resolves the packument and installs;
/// aube was alone in failing.
///
/// Deliberately NOT extended to the rest of [`Dist`] — see the
/// strictness note on `integrity`. This field is safe to drop because
/// nothing but a progress-bar estimate reads it.
fn unpacked_size_tolerant<'de, D>(de: D) -> Result<Option<u64>, D::Error>
where
    D: Deserializer<'de>,
{
    struct V;

    impl<'de> Visitor<'de> for V {
        type Value = Option<u64>;

        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("a byte count or any other JSON value")
        }

        fn visit_u64<E: serde::de::Error>(self, v: u64) -> Result<Self::Value, E> {
            Ok(Some(v))
        }

        // serde_json hands non-negative integers to `visit_u64`, so this
        // only fires for a negative size (meaningless — drop it) or for a
        // deserializer that signs its integers differently.
        fn visit_i64<E: serde::de::Error>(self, v: i64) -> Result<Self::Value, E> {
            Ok(u64::try_from(v).ok())
        }

        fn visit_unit<E: serde::de::Error>(self) -> Result<Self::Value, E> {
            Ok(None)
        }

        fn visit_none<E: serde::de::Error>(self) -> Result<Self::Value, E> {
            Ok(None)
        }

        fn visit_some<D2: Deserializer<'de>>(self, d: D2) -> Result<Self::Value, D2::Error> {
            d.deserialize_any(self)
        }

        fn visit_bool<E: serde::de::Error>(self, _: bool) -> Result<Self::Value, E> {
            Ok(None)
        }

        fn visit_f64<E: serde::de::Error>(self, _: f64) -> Result<Self::Value, E> {
            Ok(None)
        }

        visit_seq_to!('de, None);
        visit_map_to!('de, None);
        visit_strings_to!('de, None);
    }

    de.deserialize_any(V)
}

/// `true`/`false` when the registry sends a bool, `false` for every
/// other shape. Backs `hasInstallScript` and `peerDependenciesMeta`'s
/// `optional`, neither of which is worth failing an install over:
/// `hasInstallScript` only feeds npm-lockfile round-trip fidelity and
/// `nub query` (whether a script actually runs is decided from the
/// installed package's own manifest), and `optional: false` is the
/// same reading a missing entry already gets.
struct MaybeBool(bool);

impl<'de> Deserialize<'de> for MaybeBool {
    fn deserialize<D: Deserializer<'de>>(de: D) -> Result<Self, D::Error> {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = MaybeBool;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a boolean or any other JSON value")
            }

            fn visit_bool<E: serde::de::Error>(self, b: bool) -> Result<MaybeBool, E> {
                Ok(MaybeBool(b))
            }

            fn visit_unit<E: serde::de::Error>(self) -> Result<MaybeBool, E> {
                Ok(MaybeBool(false))
            }

            fn visit_none<E: serde::de::Error>(self) -> Result<MaybeBool, E> {
                Ok(MaybeBool(false))
            }

            fn visit_some<D2: Deserializer<'de>>(self, d: D2) -> Result<MaybeBool, D2::Error> {
                d.deserialize_any(self)
            }

            fn visit_i64<E: serde::de::Error>(self, _: i64) -> Result<MaybeBool, E> {
                Ok(MaybeBool(false))
            }

            fn visit_u64<E: serde::de::Error>(self, _: u64) -> Result<MaybeBool, E> {
                Ok(MaybeBool(false))
            }

            fn visit_f64<E: serde::de::Error>(self, _: f64) -> Result<MaybeBool, E> {
                Ok(MaybeBool(false))
            }

            visit_seq_to!('de, MaybeBool(false));
            visit_map_to!('de, MaybeBool(false));
            visit_strings_to!('de, MaybeBool(false));
        }
        de.deserialize_any(V)
    }
}

fn tolerant_bool<'de, D>(de: D) -> Result<bool, D::Error>
where
    D: Deserializer<'de>,
{
    let MaybeBool(b) = MaybeBool::deserialize(de)?;
    Ok(b)
}

/// A string when the registry sends one, `None` for an empty one and every other
/// shape. A `modified` of `None` proves no version's age.
fn non_empty_string<'de, D>(de: D) -> Result<Option<String>, D::Error>
where
    D: Deserializer<'de>,
{
    let MaybeString(maybe) = MaybeString::deserialize(de)?;
    Ok(maybe.filter(|s| !s.is_empty()))
}

/// Whether a `scripts` map holds a non-empty `preinstall`, `install` or
/// `postinstall`; `false` for any other shape.
fn declares_install_script<'de, D>(de: D) -> Result<bool, D::Error>
where
    D: Deserializer<'de>,
{
    struct V;
    impl<'de> Visitor<'de> for V {
        type Value = bool;

        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("a scripts map or any other JSON value")
        }

        fn visit_map<A: MapAccess<'de>>(self, mut access: A) -> Result<bool, A::Error> {
            let mut found = false;
            while let Some(key) = access.next_key::<String>()? {
                if matches!(key.as_str(), "preinstall" | "install" | "postinstall") {
                    let MaybeString(script) = access.next_value()?;
                    found |= script.is_some_and(|s| !s.is_empty());
                } else {
                    let _: IgnoredAny = access.next_value()?;
                }
            }
            Ok(found)
        }

        visit_primitives_to!('de, false);
        visit_strings_to!('de, false);
        visit_seq_to!('de, false);
    }
    de.deserialize_any(V)
}

/// Accept the packument's `_npmUser:` field in its documented shapes
/// and degrade to `None` for anything else. Modern packuments emit an
/// object (`{name, email, trustedPublisher?, approver?}`); pre-2010
/// publishes emit `"name <email>"` strings. We only care about the two
/// optional fields, so unparseable shapes don't fail the packument
/// — they just lose the trust signal for that version.
fn npm_user_tolerant<'de, D>(de: D) -> Result<Option<NpmUser>, D::Error>
where
    D: Deserializer<'de>,
{
    struct V;
    impl<'de> Visitor<'de> for V {
        type Value = Option<NpmUser>;

        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("an _npmUser object or any other JSON value")
        }

        // Object case: walk the map manually and pluck `trustedPublisher`
        // and `approver` — the only `NpmUser` fields anyone reads (see
        // `aube-resolver`'s trust-policy check). Deferring to `NpmUser::deserialize` on the
        // live `MapAccess` would propagate any deserialize error up and
        // fail the whole packument parse, which silently breaks the
        // tolerant contract the moment `NpmUser` gains a non-defaulted
        // field. New fields that need reading from the packument get
        // their extraction added here.
        fn visit_map<A: MapAccess<'de>>(self, mut access: A) -> Result<Self::Value, A::Error> {
            let mut user = NpmUser::default();
            while let Some(key) = access.next_key::<String>()? {
                let field = match key.as_str() {
                    "trustedPublisher" => &mut user.trusted_publisher,
                    "approver" => &mut user.approver,
                    _ => {
                        let _: IgnoredAny = access.next_value()?;
                        continue;
                    }
                };
                if field.is_none() {
                    *field = access.next_value()?;
                } else {
                    let _: IgnoredAny = access.next_value()?;
                }
            }
            Ok(Some(user))
        }

        visit_primitives_to!('de, None);
        visit_seq_to!('de, None);
        visit_strings_to!('de, None);
    }
    de.deserialize_any(V)
}

/// `bin` as served. A packument cache written before format 3 held a bare
/// path under an empty command name, and `--offline` still reads one.
fn cached_bin<'de, D: Deserializer<'de>>(de: D) -> Result<Bin, D::Error> {
    Ok(match Bin::deserialize(de)? {
        Bin::Commands(mut commands) if commands.len() == 1 && commands[0].0.is_empty() => {
            Bin::Path(commands.remove(0).1)
        }
        bin => bin,
    })
}

/// The `bin` of a `directories` object, when it is a path.
fn directories_bin<'de, D: Deserializer<'de>>(de: D) -> Result<Option<String>, D::Error> {
    Ok(
        Option::<serde_json::Value>::deserialize(de)?.and_then(|directories| {
            match directories.get("bin")? {
                serde_json::Value::String(dir) if !dir.is_empty() => Some(dir.clone()),
                _ => None,
            }
        }),
    )
}

fn directories_bin_out<S: serde::Serializer>(
    dir: &Option<String>,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    dir.as_ref()
        .map(|dir| serde_json::json!({ "bin": dir }))
        .serialize(serializer)
}

/// Map value adapter: returns `Some(String)` for any JSON string, `None`
/// for everything else. Drains seqs/maps without allocation so non-string
/// values (including deeply nested dep-objects from ancient publishes)
/// never get materialized as a `serde_json::Value`.
struct MaybeString(Option<String>);

impl<'de> Deserialize<'de> for MaybeString {
    fn deserialize<D: Deserializer<'de>>(de: D) -> Result<Self, D::Error> {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = MaybeString;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("any JSON value")
            }

            fn visit_str<E: serde::de::Error>(self, s: &str) -> Result<MaybeString, E> {
                Ok(MaybeString(Some(s.to_owned())))
            }

            fn visit_string<E: serde::de::Error>(self, s: String) -> Result<MaybeString, E> {
                Ok(MaybeString(Some(s)))
            }

            visit_primitives_to!('de, MaybeString(None));
            visit_seq_to!('de, MaybeString(None));
            visit_map_to!('de, MaybeString(None));
        }
        de.deserialize_any(V)
    }
}

/// How a project gives a registry the name `alias`. Only pnpm projects can.
fn name_registry(alias: &str) -> String {
    match aube_util::engine_context().read_branded_pnpm_config {
        true => format!("add `{alias}` to `namedRegistries` in `pnpm-workspace.yaml`"),
        false => "only a pnpm project can name a registry, so depend on the URL of its archive"
            .to_string(),
    }
}

#[derive(Debug, thiserror::Error, miette::Diagnostic)]
pub enum Error {
    // reqwest's own Display appends ` for url (<url>)` rendered via
    // `url::Url`'s Display, which serializes embedded `user:pass@`
    // userinfo and `?token=`/`?_auth=` query auth UNREDACTED. Registry
    // URLs legitimately carry such auth (npmrc/config), so the raw
    // Display would leak credentials into surfaced errors and logs.
    // Render through `redact_http_error` to scrub the URL while keeping
    // the (redacted) host for debuggability.
    #[error("HTTP error: {}", redact_http_error(.0))]
    Http(#[source] reqwest::Error),
    /// The socket was refused by policy, not by the network: the OS or a
    /// sandbox denied it (`EPERM`, an empty network namespace, a proxy
    /// that refuses the tunnel). Split from the transient [`Error::Http`]
    /// because no retry fixes it and the remedy is environmental; the
    /// resolver keys its help on this variant's message.
    #[error("network access denied: {}", redact_http_error(.0))]
    NetworkDenied(#[source] reqwest::Error),
    #[error("package not found: {0}")]
    #[diagnostic(code(ERR_AUBE_PACKAGE_NOT_FOUND))]
    NotFound(String),
    #[error("access entity not found: {0}")]
    #[diagnostic(code(ERR_AUBE_ACCESS_ENTITY_NOT_FOUND))]
    AccessEntityNotFound(String),
    #[error("registry identity endpoint is unavailable")]
    #[diagnostic(code(ERR_AUBE_REGISTRY_ERROR))]
    AccessIdentityUnavailable,
    /// See [`RegistryClient::package`].
    #[error(
        "`{package}` is from the registry `{alias}`, and the project gives no address for it: {}",
        name_registry(.alias)
    )]
    #[diagnostic(code(ERR_AUBE_MISSING_NAMED_REGISTRY))]
    MissingNamedRegistry { package: String, alias: String },
    #[error("version not found: {0}@{1}")]
    #[diagnostic(code(ERR_AUBE_VERSION_NOT_FOUND))]
    VersionNotFound(String, String),
    /// The registry rejected the request with 401 — no auth token was
    /// configured, or the one we sent was invalid/expired. Callers
    /// should point the user at `aube login`. A 403 is a *different*
    /// case (authenticated but forbidden) and maps to [`Error::Forbidden`].
    #[error("authentication required")]
    #[diagnostic(code(ERR_AUBE_UNAUTHORIZED))]
    Unauthorized,
    /// The registry rejected the request with 403 — the request was
    /// authenticated but the credentials lack permission for this
    /// operation. The cause is almost always actionable and registry-
    /// specific (insufficient token scope, package blocked by an
    /// org/Artifactory policy, write to a read-only mirror), and
    /// registries put that detail in the response body — so we preserve
    /// it here verbatim. `aube login` does NOT fix a 403, so callers must
    /// surface the body and a permissions-oriented hint, not an auth one.
    /// The body may be empty if the registry sent none.
    #[error("forbidden by registry: {body}")]
    #[diagnostic(code(ERR_AUBE_FORBIDDEN))]
    Forbidden { body: String },
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    /// A registry response body that didn't decode. Split out of
    /// [`Error::Io`], which it used to be: the failure rendered as
    /// `I/O error: invalid type: map, expected u64`, which reads as a
    /// socket problem, names no package and no field. Packument fetches
    /// run concurrently, so the resolver then attributed it to whichever
    /// fetch surfaced first and the same bug appeared to move between
    /// packages run to run. `context` and `near` are what make it
    /// readable in one pass.
    #[error("failed to decode {context}: {message}{}", render_locator(.locator))]
    #[diagnostic(code(ERR_AUBE_METADATA_DECODE))]
    Decode {
        context: String,
        /// Rendered locator for the offending field — a payload excerpt
        /// (`near: …"unpackedSize":{…`) on the byte-oriented sonic-rs
        /// decode, a JSON path (`at versions.1.0.0.dist.unpackedSize`)
        /// on the `from_value` paths, which have no input text to quote.
        /// Empty when neither is available.
        locator: String,
        message: String,
    },
    #[error("registry rejected write: HTTP {status}: {body}")]
    #[diagnostic(code(ERR_AUBE_REGISTRY_WRITE_REJECTED))]
    RegistryWrite { status: u16, body: String },
    #[error("offline: {0} is not available in the local cache")]
    #[diagnostic(code(ERR_AUBE_OFFLINE))]
    Offline(String),
    /// Not asked for, since the registry kept asking for fewer requests. See
    /// [`RegistryClient::fetch_single_version_metadata`].
    #[error("the registry asks for fewer requests, so {0} was not asked for")]
    #[diagnostic(code(ERR_AUBE_REGISTRY_ERROR))]
    Busy(String),
    /// The caller passed a package name that does not match the npm
    /// name grammar. Returned eagerly (before any I/O) so a hostile
    /// packument or manifest cannot use the cache-path builder as an
    /// arbitrary-file-write primitive.
    #[error("invalid package name: {0:?}")]
    #[diagnostic(code(ERR_AUBE_INVALID_PACKAGE_NAME))]
    InvalidName(String),
}

impl Error {
    /// Whether the registry works and only lacks this package, or refuses it.
    pub fn is_about_one_package(&self) -> bool {
        match self {
            Self::NotFound(_) | Self::Forbidden { .. } => true,
            Self::Http(error) => error.status() == Some(reqwest::StatusCode::FORBIDDEN),
            _ => false,
        }
    }
}

/// Render a [`reqwest::Error`] for display with any embedded registry
/// URL credential-scrubbed.
///
/// reqwest's `Display` appends ` for url (<url>)` with the full URL —
/// including `user:pass@` userinfo and `token`/`auth`/`api_key` query
/// params — verbatim. When the error carries a URL we substitute its
/// [`redact_url`](aube_util::url::redact_url) form for the raw rendering
/// so credentials never reach an error message or log; the redacted host
/// is preserved for debuggability. Errors with no attached URL render
/// unchanged (reqwest's Display emits no URL in that case).
/// Render the locator clause of [`Error::Decode`], or nothing when the
/// decode gave us neither an excerpt nor a path. Kept out of the
/// `#[error]` format string so an absent locator doesn't leave a
/// dangling ` — `.
fn render_locator(locator: &str) -> String {
    if locator.is_empty() {
        String::new()
    } else {
        format!(" — {locator}")
    }
}

/// Whether a registry that answers so has too much to do right now.
fn is_backpressure(status: reqwest::StatusCode) -> bool {
    matches!(status.as_u16(), 429 | 502 | 503 | 504)
}

fn redact_http_error(e: &reqwest::Error) -> String {
    // reqwest's Display stops at "error sending request for url (…)"; the
    // cause — a refused socket, an unsuccessful proxy tunnel, a TLS failure —
    // is in the source chain. Render the chain so the failure can be acted
    // on without `RUST_LOG`. Layers that only restate their source
    // (`#[error(transparent)]`) are collapsed.
    let mut parts: Vec<String> = Vec::new();
    let mut cur: Option<&(dyn std::error::Error + 'static)> = Some(e);
    while let Some(err) = cur {
        let text = err.to_string();
        if parts.last().is_none_or(|prev| !prev.ends_with(&text)) {
            parts.push(text);
        }
        cur = err.source();
    }
    let rendered = parts.join(": ");
    match e.url() {
        Some(url) => {
            let raw = url.as_str();
            let safe = aube_util::url::redact_url(raw);
            // reqwest interpolates the URL via `url::Url`'s Display,
            // which equals `Url::as_str()`, so a plain substring swap on
            // the rendered message reliably replaces the leaked form.
            rendered.replace(raw, &safe)
        }
        None => rendered,
    }
}

/// Every transport error enters through here, so the deny classification is
/// applied once rather than at each retry loop's give-up arm.
impl From<reqwest::Error> for Error {
    fn from(e: reqwest::Error) -> Self {
        if aube_util::agent_sandbox::is_hard_network_deny(&e) {
            Error::NetworkDenied(e)
        } else {
            Error::Http(e)
        }
    }
}

impl Error {
    /// True when the registry never answered, so asking it something else won't
    /// help: the connection was refused, denied, timed out or cut off, or the
    /// host did not resolve. Any status it sent, a 404 or a 500 included, is an
    /// answer.
    pub fn is_unreachable(&self) -> bool {
        match self {
            Error::NetworkDenied(_) => true,
            Error::Http(e) => {
                e.status().is_none() && !e.is_builder() && !e.is_decode() && !e.is_redirect()
            }
            _ => false,
        }
    }

    /// True when the registry answered that it doesn't have what it was asked for.
    pub fn is_not_found(&self) -> bool {
        match self {
            Error::NotFound(_) | Error::VersionNotFound(..) => true,
            Error::Http(e) => e.status().is_some_and(|status| status == 404),
            _ => false,
        }
    }

    /// True when a registry that was asked for the document of one version may have none, so
    /// that its packument, which can be thousands of times larger, is worth asking for.
    /// Registries say so in many ways, a 400, a 404 and a 405 among them. One that didn't
    /// answer, or that has too much to do, didn't say so.
    pub fn may_lack_version_documents(&self) -> bool {
        !matches!(self, Error::Offline(_) | Error::Busy(_))
            && !self.is_unreachable()
            && !self.is_throttle()
    }

    /// True when the error represents an upstream backpressure
    /// signal worth feeding into [`aube_util::adaptive::AdaptiveLimit::record_throttle`].
    /// HTTP 429 / 502 / 503 / 504 and request timeouts qualify.
    /// Plain 4xx (NotFound, Unauthorized, ValidationError) and IO
    /// errors don't — shrinking the concurrency cap won't help
    /// those, and would over-react to transient hostile-input
    /// failures (a typo'd package name shouldn't halve the limit).
    pub fn is_throttle(&self) -> bool {
        match self {
            Error::Http(e) => {
                if e.is_timeout() {
                    return true;
                }
                e.status().is_some_and(is_backpressure)
            }
            Error::RegistryWrite { status, .. } => matches!(*status, 429 | 502 | 503 | 504),
            _ => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(json: &str) -> VersionMetadata {
        serde_json::from_str(json).unwrap()
    }

    /// The whole point of `Error::Decode` is that the rendered string
    /// carries the package and the offending field. Pin the rendering,
    /// not just the fields — the excerpt reaches the user through a
    /// `#[error(...)]` format call that a field-level test would miss.
    #[test]
    fn decode_error_renders_the_package_and_the_offending_field() {
        let rendered = Error::Decode {
            context: "packument @img/colour".to_string(),
            locator: r#"near: …"shasum":"0000","unpackedSize":{"bytes":1}},"depend…"#.to_string(),
            message: "invalid type: map, expected u64".to_string(),
        }
        .to_string();
        assert_eq!(
            rendered,
            r#"failed to decode packument @img/colour: invalid type: map, expected u64 — near: …"shasum":"0000","unpackedSize":{"bytes":1}},"depend…"#
        );
    }

    /// The `from_value` decode paths have no byte offset to quote, so
    /// they pass an empty excerpt; it must vanish rather than leave a
    /// dangling ` — near: ` clause.
    #[test]
    fn decode_error_omits_the_excerpt_clause_when_there_is_none() {
        let rendered = Error::Decode {
            context: "packument lodash".to_string(),
            locator: String::new(),
            message: "invalid type: map, expected a string".to_string(),
        }
        .to_string();
        assert_eq!(
            rendered,
            "failed to decode packument lodash: invalid type: map, expected a string"
        );
    }

    /// A registry URL carrying both `user:pass@` userinfo and a
    /// `?token=` query param must never appear UNREDACTED in a surfaced
    /// HTTP error — reqwest's raw Display leaks both, so `Error::Http`'s
    /// rendering routes through `redact_http_error`. We build a real
    /// `reqwest::Error` against an unreachable port (a connect failure
    /// that reqwest tags with the request URL) and assert the rendered
    /// message hides every credential while keeping the host.
    #[tokio::test]
    async fn http_error_display_redacts_url_credentials() {
        let url = "https://alice:s3cr3t@127.0.0.1:1/foo?token=abc123";
        let reqwest_err = reqwest::Client::new()
            .get(url)
            .send()
            .await
            .expect_err("connect to port 1 must fail");
        assert!(
            reqwest_err.url().is_some(),
            "precondition: reqwest must tag the error with the request URL"
        );

        let err = Error::Http(reqwest_err);
        let rendered = err.to_string();

        assert!(
            !rendered.contains("s3cr3t"),
            "password leaked in error display: {rendered}"
        );
        assert!(
            !rendered.contains("alice:"),
            "userinfo leaked in error display: {rendered}"
        );
        assert!(
            !rendered.contains("abc123"),
            "token query param leaked in error display: {rendered}"
        );
        assert!(
            rendered.contains("127.0.0.1"),
            "redacted host should remain for debuggability: {rendered}"
        );
    }

    #[test]
    fn exact_version_packument_seed_keeps_only_selected_full_metadata() {
        let json = br#"{
            "name":"platform-package",
            "versions":{
                "1.0.0":{
                    "name":"platform-package",
                    "version":"1.0.0",
                    "dependencies":{"discarded":"1"},
                    "approver":{"name":"release-manager"}
                },
                "2.0.0":{
                    "name":"platform-package",
                    "version":"2.0.0",
                    "dependencies":{"retained":"2"},
                    "dist":{"tarball":"https://registry.example/pkg.tgz"}
                }
            },
            "time":{"1.0.0":"2025-01-01T00:00:00.000Z","2.0.0":"2025-02-01T00:00:00.000Z"}
        }"#;
        let mut deserializer = sonic_rs::Deserializer::from_slice(json);
        let decoded = serde::de::DeserializeSeed::deserialize(
            ExactVersionPackumentSeed { version: "2.0.0" },
            &mut deserializer,
        )
        .unwrap();

        assert_eq!(decoded.metadata.version, "2.0.0");
        assert_eq!(
            decoded.metadata.dependencies.get("retained"),
            Some(&"2".to_string())
        );
        assert!(!decoded.history.versions.contains_key("2.0.0"));
        assert!(decoded.history.versions.contains_key("1.0.0"));
        assert_eq!(decoded.history.time.len(), 2);
    }

    #[test]
    fn exact_version_packument_seed_rejects_missing_selected_version() {
        let json = br#"{"versions":{"1.0.0":{"name":"x","version":"1.0.0"}}}"#;
        let mut deserializer = sonic_rs::Deserializer::from_slice(json);
        let error = serde::de::DeserializeSeed::deserialize(
            ExactVersionPackumentSeed { version: "2.0.0" },
            &mut deserializer,
        )
        .unwrap_err();

        assert!(error.to_string().contains("requested version 2.0.0"));
    }

    #[test]
    fn libc_accepts_string() {
        let v = parse(r#"{"name":"x","version":"1.0.0","libc":"glibc"}"#);
        assert_eq!(v.libc.as_slice(), ["glibc"]);
    }

    #[test]
    fn libc_accepts_array() {
        let v = parse(r#"{"name":"x","version":"1.0.0","libc":["glibc","musl"]}"#);
        assert_eq!(v.libc.as_slice(), ["glibc", "musl"]);
    }

    /// A bare string is a list of one to a platform check, and stays a
    /// string through the packument cache for npm's lockfile.
    #[test]
    fn os_and_cpu_accept_string_and_keep_it() {
        let v = parse(r#"{"name":"x","version":"1.0.0","os":"linux","cpu":"x64"}"#);
        assert_eq!(v.os.as_slice(), ["linux"]);
        assert_eq!(v.cpu.as_slice(), ["x64"]);
        let cached: VersionMetadata =
            serde_json::from_str(&serde_json::to_string(&v).unwrap()).unwrap();
        assert_eq!(
            cached.os.declared().as_deref(),
            Some(&serde_json::json!("linux")),
            "the declared string must survive parse and the cache"
        );
    }

    /// The cache stores the parse; the license list and the `NpmOnly` keys
    /// come back from it as the registry served them.
    #[test]
    fn license_and_npm_only_keys_survive_the_cache() {
        let v = parse(
            r#"{"name":"x","version":"1.0.0","license":[{"type":"BSD"},"MIT"],
                "workspaces":["packages/*"],"acceptDependencies":{"a":"^2"}}"#,
        );
        let cached: VersionMetadata =
            serde_json::from_str(&serde_json::to_string(&v).unwrap()).unwrap();
        for meta in [&v, &cached] {
            assert_eq!(
                meta.license.declared(),
                Some(&serde_json::json!([{"type": "BSD"}, "MIT"]))
            );
            assert_eq!(
                meta.npm_only.get("workspaces"),
                Some(&serde_json::json!(["packages/*"]))
            );
            assert_eq!(
                meta.npm_only.get("acceptDependencies"),
                Some(&serde_json::json!({"a": "^2"}))
            );
        }
    }

    #[test]
    fn null_is_treated_as_empty() {
        let v = parse(r#"{"name":"x","version":"1.0.0","os":null,"cpu":null,"libc":null}"#);
        assert!(v.os.is_empty());
        assert!(v.cpu.is_empty());
        assert!(v.libc.is_empty());
    }

    /// Napi-rs emits `"libc": [null]` on Windows/macOS native-binding
    /// publishes (e.g. `@oxc-parser/binding-win32-x64-msvc`), meaning
    /// "no libc constraint". Drop the null entry so the packument
    /// parses — otherwise every version with that shape blocks resolve.
    #[test]
    fn libc_array_containing_null_drops_null() {
        let v = parse(r#"{"name":"x","version":"1.0.0","libc":[null]}"#);
        assert!(v.libc.is_empty());
    }

    #[test]
    fn os_cpu_libc_arrays_drop_non_string_entries() {
        let v = parse(
            r#"{
                "name":"x","version":"1.0.0",
                "os":["linux",null,42],
                "cpu":["x64",null],
                "libc":["glibc",{"x":1}]
            }"#,
        );
        assert_eq!(v.os.as_slice(), ["linux"]);
        assert_eq!(v.cpu.as_slice(), ["x64"]);
        assert_eq!(v.libc.as_slice(), ["glibc"]);
    }

    #[test]
    fn approver_metadata_is_extracted() {
        let v = parse(
            r#"{
                "name":"x",
                "version":"1.0.0",
                "approver":{"name":"release-manager"}
            }"#,
        );
        assert_eq!(
            v.approver
                .as_ref()
                .and_then(|a| a.get("name"))
                .and_then(serde_json::Value::as_str),
            Some("release-manager")
        );
    }

    #[test]
    fn bin_keeps_the_packument_shape() {
        let missing = parse(r#"{"name":"x","version":"1.0.0"}"#);
        assert!(missing.bin.is_unset(), "missing bin");
        let string_bin = parse(r#"{"name":"x","version":"1.0.0","bin":"cli.js"}"#);
        assert_eq!(string_bin.bin, Bin::Path("cli.js".to_string()));
        let map_bin = parse(r#"{"name":"x","version":"1.0.0","bin":{"foo":"cli.js"}}"#);
        assert_eq!(
            map_bin.bin.commands("x"),
            [("foo".to_string(), "cli.js".to_string())]
        );
        let cached = parse(r#"{"name":"x","version":"1.0.0","bin":{"":"cli.js"}}"#);
        assert_eq!(
            cached.bin,
            Bin::Path("cli.js".to_string()),
            "an older cache entry"
        );
        let dir = parse(r#"{"name":"x","version":"1.0.0","directories":{"lib":"l","bin":"./b"}}"#);
        assert_eq!(dir.bin_dir.as_deref(), Some("./b"));
        let back: VersionMetadata =
            serde_json::from_str(&serde_json::to_string(&dir).unwrap()).unwrap();
        assert_eq!(
            back.bin_dir, dir.bin_dir,
            "the cache keeps `directories.bin`"
        );
    }

    /// The packument cache keeps `bin` as declared, in order.
    #[test]
    fn bin_roundtrips_through_cache_serialization() {
        let bin = Bin::Commands(vec![
            ("semver".to_string(), "bin/semver.js".to_string()),
            ("a-semver".to_string(), "bin/a.js".to_string()),
        ]);
        let v = VersionMetadata {
            name: "semver".to_string(),
            version: "7.7.4".to_string(),
            dependencies: BTreeMap::new(),
            dev_dependencies: BTreeMap::new(),
            peer_dependencies: BTreeMap::new(),
            peer_dependencies_meta: BTreeMap::new(),
            optional_dependencies: BTreeMap::new(),
            bundled_dependencies: None,
            dist: None,
            os: Default::default(),
            cpu: Default::default(),
            libc: Default::default(),
            engines: Default::default(),
            license: Default::default(),
            funding: Default::default(),
            npm_only: Default::default(),
            bin,
            bin_dir: None,
            has_install_script: false,
            has_prepare_script: false,
            version_missing: false,
            deprecated: None,
            approver: None,
            npm_user: None,
        };
        let json = serde_json::to_string(&v).unwrap();
        let back: VersionMetadata = serde_json::from_str(&json).unwrap();
        assert_eq!(
            back.bin, v.bin,
            "bin must round-trip through cache serialization"
        );
    }

    #[test]
    fn missing_fields_default_to_empty() {
        let v = parse(r#"{"name":"x","version":"1.0.0"}"#);
        assert!(v.os.is_empty());
        assert!(v.cpu.is_empty());
        assert!(v.libc.is_empty());
    }

    #[test]
    fn attestations_provenance_is_extracted() {
        let v = parse(
            r#"{"name":"x","version":"1.0.0",
                "dist":{"tarball":"t","attestations":{"provenance":{"predicateType":"slsa"}}}}"#,
        );
        let dist = v.dist.expect("dist present");
        let att = dist.attestations.expect("attestations present");
        assert!(att.provenance.is_some(), "provenance present");
    }

    #[test]
    fn attestations_missing_is_none() {
        let v = parse(r#"{"name":"x","version":"1.0.0","dist":{"tarball":"t"}}"#);
        let dist = v.dist.expect("dist present");
        assert!(dist.attestations.is_none());
    }

    #[test]
    fn npm_user_object_with_trusted_publisher_is_parsed() {
        let v = parse(
            r#"{"name":"x","version":"1.0.0",
                "_npmUser":{"name":"u","email":"u@x","trustedPublisher":{"id":"gh"}}}"#,
        );
        let user = v.npm_user.expect("_npmUser present");
        assert!(user.trusted_publisher.is_some());
    }

    #[test]
    fn npm_user_object_without_trusted_publisher_is_parsed() {
        let v = parse(r#"{"name":"x","version":"1.0.0","_npmUser":{"name":"u","email":"u@x"}}"#);
        let user = v.npm_user.expect("_npmUser present");
        assert!(user.trusted_publisher.is_none());
    }

    /// Regression guard: the tolerant deserializer extracts
    /// `trustedPublisher` *manually* and ignores everything else, so
    /// payloads containing arbitrary garbage in the other `_npmUser`
    /// fields don't fail the whole packument parse. Pinning this means
    /// future contributors can't accidentally route through
    /// `NpmUser::deserialize` again — which would propagate any new
    /// non-defaulted-field error up and break tolerance for real-world
    /// packuments that pre-date the new field.
    #[test]
    fn npm_user_garbage_sibling_fields_still_extract_trusted_publisher() {
        let v = parse(
            r#"{"name":"x","version":"1.0.0",
                "_npmUser":{
                    "trustedPublisher":{"id":"gh"},
                    "name":42,
                    "email":[null,{"deep":{"nested":"garbage"}}],
                    "future_field_with_strict_type":"this would fail strict deserialize"
                }}"#,
        );
        let user = v
            .npm_user
            .expect("_npmUser present despite garbage siblings");
        assert!(user.trusted_publisher.is_some());
    }

    /// Pre-2010 publishes serialize `_npmUser` as a `"name <email>"`
    /// string. Degrade to `None` instead of failing the whole packument.
    #[test]
    fn npm_user_string_form_degrades_to_none() {
        let v = parse(r#"{"name":"x","version":"1.0.0","_npmUser":"isaacs <i@npmjs.com>"}"#);
        assert!(v.npm_user.is_none());
    }

    #[test]
    fn npm_user_null_or_missing_is_none() {
        let v_null = parse(r#"{"name":"x","version":"1.0.0","_npmUser":null}"#);
        assert!(v_null.npm_user.is_none());
        let v_missing = parse(r#"{"name":"x","version":"1.0.0"}"#);
        assert!(v_missing.npm_user.is_none());
    }

    #[test]
    fn deprecated_string_is_preserved_and_false_is_empty() {
        let v = parse(r#"{"name":"x","version":"1.0.0","deprecated":"use y"}"#);
        assert_eq!(v.deprecated.as_deref(), Some("use y"));

        let v = parse(r#"{"name":"x","version":"1.0.1","deprecated":false}"#);
        assert!(v.deprecated.is_none());
    }

    /// Artifactory's npm remote proxies sometimes emit `null` entries
    /// in dep maps where stripped/redacted deps used to be. The
    /// resolver must not bail on that — the null dep is semantically
    /// "not present", same shape npmjs would have served.
    #[test]
    fn dependency_maps_drop_null_entries() {
        let v = parse(
            r#"{
                "name": "x",
                "version": "1.0.0",
                "dependencies": {"kept": "^1", "stripped": null},
                "devDependencies": {"dkept": "^2", "dstripped": null},
                "peerDependencies": {"pkept": "^3", "pstripped": null},
                "optionalDependencies": {"okept": "^4", "ostripped": null}
            }"#,
        );
        assert_eq!(v.dependencies.len(), 1);
        assert_eq!(v.dependencies["kept"], "^1");
        assert_eq!(v.dev_dependencies.len(), 1);
        assert_eq!(v.peer_dependencies.len(), 1);
        assert_eq!(v.optional_dependencies.len(), 1);
    }

    /// `typescript@7.1.1-rc` lists its platform bindings in both maps. A
    /// name in both is one optional edge, so it leaves `dependencies`.
    #[test]
    fn a_name_in_both_dependency_maps_is_only_optional() {
        let v = parse(
            r#"{
                "name": "x",
                "version": "1.0.0",
                "dependencies": {"required": "^1", "binding": "1.0.0"},
                "optionalDependencies": {"binding": "1.0.0"}
            }"#,
        );
        assert_eq!(v.dependencies.keys().collect::<Vec<_>>(), ["required"]);
        assert_eq!(v.optional_dependencies["binding"], "1.0.0");
    }

    /// Ancient publishes (e.g. `deep-diff@0.1.0`, published 2013) have
    /// dep-map entries where the value is an object
    /// (`{"version": "0.6.4", "dependencies": {...}}`) rather than a
    /// version string. That shape would fail a strict string-valued
    /// map — drop those entries, same as null ones, so the packument
    /// still parses and unaffected versions stay resolvable.
    #[test]
    fn dependency_maps_drop_object_valued_entries() {
        let v = parse(
            r#"{
                "name": "deep-diff",
                "version": "0.1.0",
                "devDependencies": {
                    "vows": {"version": "0.6.4", "dependencies": {"diff": {"version": "1.0.4"}}},
                    "extend": {"version": "1.1.1"},
                    "lodash": "0.9.2"
                }
            }"#,
        );
        assert_eq!(v.dev_dependencies.len(), 1);
        assert_eq!(v.dev_dependencies["lodash"], "0.9.2");
    }

    #[test]
    fn dependency_maps_null_whole_field_is_empty() {
        let v = parse(
            r#"{
                "name": "x",
                "version": "1.0.0",
                "dependencies": null,
                "devDependencies": null,
                "peerDependencies": null,
                "optionalDependencies": null
            }"#,
        );
        assert!(v.dependencies.is_empty());
        assert!(v.dev_dependencies.is_empty());
        assert!(v.peer_dependencies.is_empty());
        assert!(v.optional_dependencies.is_empty());
    }

    fn parse_packument(json: &str) -> Packument {
        serde_json::from_str(json).unwrap()
    }

    #[test]
    fn packument_dist_tags_drops_null_tag() {
        let p = parse_packument(
            r#"{
                "name": "pkg",
                "dist-tags": {"latest": "1.2.3", "beta": null}
            }"#,
        );
        assert_eq!(p.dist_tags.len(), 1);
        assert_eq!(p.dist_tags["latest"], "1.2.3");
    }

    #[test]
    fn packument_dist_tags_null_whole_field_is_empty() {
        let p = parse_packument(r#"{"name":"pkg","dist-tags":null}"#);
        assert!(p.dist_tags.is_empty());
    }

    #[test]
    fn packument_preserves_modified_timestamp() {
        let p = parse_packument(
            r#"{
                "name": "pkg",
                "modified": "2026-04-14T14:26:11.557Z"
            }"#,
        );
        assert_eq!(p.modified.as_deref(), Some("2026-04-14T14:26:11.557Z"));
    }

    #[test]
    fn packument_time_drops_null_entries() {
        let p = parse_packument(
            r#"{
                "name": "pkg",
                "time": {"1.0.0": "2024-01-01T00:00:00.000Z", "0.9.0": null}
            }"#,
        );
        assert_eq!(p.time.len(), 1);
        assert!(p.time.contains_key("1.0.0"));
    }

    /// It sorts before every other time, so it would pass each age limit.
    #[test]
    fn an_empty_publish_time_counts_as_none() {
        let json = r#"{"name": "pkg", "modified": "", "time": {"1.0.0": "", "modified": ""}}"#;
        let packument = parse_packument(json);
        assert_eq!((packument.modified, packument.time.len()), (None, 0));
    }

    #[test]
    fn packument_time_null_whole_field_is_empty() {
        let p = parse_packument(r#"{"name":"pkg","time":null}"#);
        assert!(p.time.is_empty());
    }

    /// Pre-npm-2.x publishes (e.g. `madge@0.0.1`, `html-entities@1.x`)
    /// ship `"engines": ["node >= 0.8.0"]` as an array, and some old
    /// entries (e.g. `qs`) ship a bare string. npmjs.org serves those
    /// shapes verbatim, and npm's lockfile copies them, so they parse
    /// and stay as declared rather than failing the packument.
    #[test]
    fn engines_keep_a_legacy_shape_as_declared() {
        let v = parse(r#"{"name":"madge","version":"0.0.1","engines":["node >= 0.8.0"]}"#);
        assert_eq!(
            v.engines.declared(),
            Some(&serde_json::json!(["node >= 0.8.0"]))
        );
        let v = parse(r#"{"name":"qs","version":"0.6.0","engines":"node >= 0.4.0"}"#);
        assert_eq!(v.engines.get("node"), None);
        let v = parse(r#"{"name":"x","version":"1.0.0","engines":{"node":">=18"}}"#);
        assert_eq!(v.engines.get("node"), Some(">=18"));
        let v = parse(r#"{"name":"x","version":"1.0.0","engines":null}"#);
        assert!(v.engines.is_unset());
    }

    /// `esbuild@0.25.12`'s full packument has `scripts.postinstall` and no
    /// `hasInstallScript`, which only the abbreviated one carries.
    #[test]
    fn an_install_script_in_scripts_sets_has_install_script() {
        let has = |json: &str| parse(json).has_install_script;
        assert!(has(
            r#"{"name":"x","version":"1.0.0","scripts":{"postinstall":"node install.js"}}"#
        ));
        assert!(has(
            r#"{"name":"x","version":"1.0.0","scripts":{"preinstall":"a"}}"#
        ));
        assert!(has(
            r#"{"name":"x","version":"1.0.0","hasInstallScript":true}"#
        ));
        assert!(!has(
            r#"{"name":"x","version":"1.0.0","scripts":{"prepare":"tsc","install":""}}"#
        ));
        assert!(!has(
            r#"{"name":"x","version":"1.0.0","scripts":["install"]}"#
        ));
        assert!(!has(
            r#"{"name":"x","version":"1.0.0","scripts":{"install":null}}"#
        ));
    }

    /// Only a manifest from outside a registry records a `prepare`-family
    /// script, which bun's lockfile flags for such a package alone.
    #[test]
    fn a_local_manifest_records_a_prepare_script() {
        let local =
            |json: &str| VersionMetadata::from_package_json(serde_json::from_str(json).unwrap());
        for script in ["preprepare", "prepare", "postprepare"] {
            let json =
                format!(r#"{{"name":"x","version":"1.0.0","scripts":{{"{script}":"tsc"}}}}"#);
            let meta = local(&json);
            assert!(meta.has_prepare_script, "{json}");
            assert!(!meta.has_install_script, "{json}");
            assert!(!parse(&json).has_prepare_script, "a registry's {json}");
        }
        let json = r#"{"name":"x","version":"1.0.0","scripts":{"postinstall":"a","prepare":""}}"#;
        assert!(!local(json).has_prepare_script, "{json}");
    }

    /// Regression: `@lingui/message-utils@5.2.0`+ ships the full
    /// packument with both `bundledDependencies` (canonical) and
    /// `bundleDependencies` (deprecated alias) carrying the same value.
    /// serde's `#[serde(alias)]` rejects that as a duplicate field,
    /// which used to fail the packument parse and abort install.
    #[test]
    fn bundled_deps_accepts_both_canonical_and_alias() {
        let v = parse(
            r#"{
                "name":"x","version":"1.0.0",
                "bundledDependencies":["canonical"],
                "bundleDependencies":["legacy"]
            }"#,
        );
        let deps = BTreeMap::new();
        let names = v.bundled_dependencies.as_ref().unwrap().names(&deps);
        assert_eq!(names, vec!["canonical"]);
    }

    #[test]
    fn bundled_deps_falls_back_to_alias_only() {
        let v = parse(r#"{"name":"x","version":"1.0.0","bundleDependencies":["legacy"]}"#);
        let deps = BTreeMap::new();
        let names = v.bundled_dependencies.as_ref().unwrap().names(&deps);
        assert_eq!(names, vec!["legacy"]);
    }
}
