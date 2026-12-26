use aube_lockfile::LocalSource;
use std::collections::BTreeMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Hook invoked once per resolved package, right after its version has
/// been picked from the packument and before its dependency set is
/// enqueued. Implementations may mutate `dependencies`,
/// `optionalDependencies`, `peerDependencies`, and
/// `peerDependenciesMeta`; every other field is ignored on the way
/// back, matching how pnpm's `readPackage` hook is used in the wild.
///
/// The trait is deliberately shaped to let a single long-lived node
/// subprocess implement it — `&mut self` so the impl can own stdin /
/// stdout halves of the child without interior mutability, and a boxed
/// future because `async fn` in dyn-compatible traits still requires
/// third-party crates we haven't pulled in.
pub trait ReadPackageHook: Send {
    fn read_package<'a>(
        &'a mut self,
        pkg: aube_registry::VersionMetadata,
    ) -> Pin<Box<dyn Future<Output = Result<aube_registry::VersionMetadata, String>> + Send + 'a>>;
}

/// How old a version must be, in the words of the setting that says so.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum AgeLimit {
    /// `minimumReleaseAge`.
    Minutes(u64),
    /// npm's `min-release-age`, which can be a fraction.
    Days(f64),
    /// npm's `before`.
    Before(SystemTime),
}

impl AgeLimit {
    /// The last moment a version may have been published at, counted from the Unix
    /// epoch, or `None` where every version may be installed.
    fn latest(self) -> Option<Duration> {
        let now = SystemTime::now().duration_since(UNIX_EPOCH).ok()?;
        let now = Duration::from_secs(now.as_secs());
        match self {
            Self::Minutes(0) => None,
            Self::Minutes(minutes) => {
                Some(now.saturating_sub(Duration::from_secs(minutes.saturating_mul(60))))
            }
            Self::Days(days) if days <= 0.0 => None,
            Self::Days(days) => {
                let age = Duration::try_from_secs_f64(days * 86_400.0).unwrap_or(Duration::MAX);
                Some(now.saturating_sub(age))
            }
            Self::Before(at) => {
                let at = at.duration_since(UNIX_EPOCH).unwrap_or_default();
                (at < now).then_some(at)
            }
        }
    }

    /// Whether every version may be installed.
    pub fn is_off(self) -> bool {
        self.latest().is_none()
    }

    /// The limit in whole minutes, rounded up. `0` is none.
    pub fn minutes(self) -> u64 {
        let now = SystemTime::now().duration_since(UNIX_EPOCH);
        match (self, self.latest(), now) {
            (Self::Minutes(minutes), ..) => minutes,
            (_, Some(latest), Ok(now)) => now.saturating_sub(latest).as_secs().div_ceil(60),
            _ => 0,
        }
    }

    /// What no version does where the limit leaves none, after "no version of X".
    pub(crate) fn unmet(self) -> String {
        match self {
            Self::Minutes(minutes) => {
                format!("is older than {minutes} minute(s) (minimumReleaseAgeStrict=true)")
            }
            Self::Days(days) => format!("is older than {days} day(s) (min-release-age={days})"),
            Self::Before(_) => {
                let latest = self.latest().unwrap_or_default();
                format!("was published by {} (`before`)", format_instant(latest))
            }
        }
    }
}

/// Which locked registry packages a resolve reads from the registry again. Each keeps its
/// version, and its dependencies keep theirs where what it declares admits them.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum LockedReads {
    #[default]
    None,
    /// Those without an integrity, so that the lockfile gets one.
    WithoutIntegrity,
    /// All of them, for a `readPackage` hook or a package extension that the lockfile was
    /// written without: both apply to the manifests.
    All,
}

/// Supply-chain mitigation: forbid versions younger than `limit`
/// unless the package (or specific version) is exempted by `exclude`.
/// Mirrors pnpm's `minimumReleaseAge` / `minimumReleaseAgeExclude` /
/// `minimumReleaseAgeStrict` triplet. Constructed by the install
/// command, threaded into [`Resolver::with_minimum_release_age`].
#[derive(Debug, Clone)]
pub struct MinimumReleaseAge {
    /// How long a version must have aged in the registry.
    pub limit: AgeLimit,
    /// Packages exempt from the cutoff. Supports the same syntax pnpm's
    /// `minimumReleaseAgeExclude` does: bare names, `*` name globs (e.g.
    /// `@myorg/*`), and exact-version unions (`pkg@1.2.3 || 1.2.4`).
    pub exclude: crate::trust::PackageVersionPolicy,
    /// When true, fail the install if no version satisfies the range
    /// without violating the cutoff. When false (the pnpm default), the
    /// resolver falls back to the lowest satisfying version, ignoring
    /// the cutoff for that pick only.
    pub strict: bool,
    /// See [`Self::undated`].
    pub undated: UndatedVersions,
}

/// What a limit does with a version whose publish time the registry doesn't give.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum UndatedVersions {
    /// No limit admits it: a version of unknown age could be a minute old. pnpm 10 has
    /// the same rule.
    #[default]
    Refused,
    /// It passes, as in npm and Bun.
    Passed,
    /// The rule of pnpm 11: some registries date only what they published themselves, and
    /// one that leaves out a single version of a package counts as one without times. All
    /// versions of the package pass then, or none does.
    ByPackage { pass: bool },
}

impl UndatedVersions {
    pub(crate) fn pass(self) -> bool {
        match self {
            Self::Refused => false,
            Self::Passed => true,
            Self::ByPackage { pass } => pass,
        }
    }

    /// Whether a setting refuses what the project's package manager takes.
    pub(crate) fn is_off(self) -> bool {
        self == Self::ByPackage { pass: false }
    }

    /// Whether the registry keeps publish times, by what a packument with these
    /// `versions` says.
    pub(crate) fn dates<'a>(
        self,
        time: &BTreeMap<String, String>,
        versions: impl IntoIterator<Item = &'a String>,
    ) -> bool {
        match self {
            Self::ByPackage { .. } => aube_registry::dates_all_versions(time, versions),
            Self::Refused | Self::Passed => aube_registry::dates_versions(time),
        }
    }
}

impl Default for MinimumReleaseAge {
    fn default() -> Self {
        // `PackageVersionPolicy::default()` carries the *trust* exclude
        // list; the age gate must start with no exemptions, so use the
        // explicitly-empty constructor.
        Self {
            limit: AgeLimit::Minutes(0),
            exclude: crate::trust::PackageVersionPolicy::empty(),
            strict: false,
            undated: UndatedVersions::default(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct DependencyPolicy {
    pub package_extensions: Vec<PackageExtension>,
    /// Set where the project's npm or Bun has `packageExtensions` of its own, without any
    /// rules too: the lockfile can have what earlier ones did.
    pub recorded_extensions: Option<crate::RecordedExtensions>,
    /// pnpm 12's `addMissingPeerTypes`: every package gets an optional peer on the types
    /// of each peer it has.
    pub add_missing_peer_types: bool,
    pub allowed_deprecated_versions: BTreeMap<String, String>,
    /// `trustPolicy: no-downgrade`, or `None` for `off`.
    pub trust_check: Option<crate::trust::TrustCheck>,
    pub block_exotic_subdeps: bool,
    pub allowed_sources: aube_util::AllowedSources,
    /// Whether that includes one the lockfile has already.
    pub block_locked_exotic_subdeps: bool,
}

impl Default for DependencyPolicy {
    fn default() -> Self {
        Self {
            package_extensions: Vec::new(),
            recorded_extensions: None,
            add_missing_peer_types: false,
            allowed_deprecated_versions: BTreeMap::new(),
            // As in `crates/aube-settings/settings.toml`, for a library consumer
            // that builds a `Resolver` without the settings.
            trust_check: Some(crate::trust::TrustCheck::default()),
            block_exotic_subdeps: true,
            allowed_sources: aube_util::AllowedSources::default(),
            block_locked_exotic_subdeps: false,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PackageExtension {
    pub selector: String,
    pub dependencies: BTreeMap<String, String>,
    pub optional_dependencies: BTreeMap<String, String>,
    pub peer_dependencies: BTreeMap<String, String>,
    pub peer_dependencies_meta: BTreeMap<String, aube_registry::PeerDepMeta>,
    /// Optional peers from an embedder's compatibility database, `name ->
    /// range`. They repair a package's undeclared import, which the package
    /// manager being mirrored does not know about, so they must not change how
    /// many copies of the package get installed: unlike `peer_dependencies`
    /// they are part of no resolve.
    /// See [`crate::DatabasePeers`].
    pub database_peers: BTreeMap<String, String>,
    pub reach: ExtensionReach,
}

/// Whose manifests a [`PackageExtension`] rewrites.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ExtensionReach {
    /// Every dependency's, whatever it is taken from.
    #[default]
    Dependencies,
    /// The projects' own as well, as pnpm and Yarn apply what the project sets.
    Projects,
}

impl MinimumReleaseAge {
    /// Compute the absolute ISO-8601 UTC cutoff string. Returns `None`
    /// when the feature is disabled. Format matches
    /// the npm registry's `time` map so a lexicographic compare on the
    /// raw strings doubles as an instant compare.
    pub fn cutoff(&self) -> Option<String> {
        self.limit.latest().map(format_instant)
    }

    /// What the limit does with versions that the registry doesn't date. A lenient one
    /// falls back rather than fail, so it takes them.
    pub fn undated(&self) -> UndatedVersions {
        match self.undated {
            UndatedVersions::Refused if !self.strict => UndatedVersions::Passed,
            undated => undated,
        }
    }

    /// Whether `exclude` lets `name@version` past the limit. `parsed` saves parsing
    /// the version again; one that is no version meets rules for a name alone.
    pub fn exempts(
        &self,
        name: &str,
        version: &str,
        parsed: Option<&node_semver::Version>,
    ) -> bool {
        match parsed {
            Some(version) => self.exclude.matches(name, version),
            None => self.exclude.excludes(name, version),
        }
    }

    /// True when a *name-only* exclude rule matches `name` — the whole
    /// package is exempt from the age gate regardless of which version is
    /// picked (the original `minimumReleaseAgeExclude` behavior, preserved
    /// exactly). Version-pinned rules are evaluated per-candidate during
    /// the pick instead, so they do NOT trip this.
    pub fn excludes_all_versions(&self, name: &str) -> bool {
        self.exclude.matches_name_only(name)
    }

    /// True when `name` has at least one version-pinned exclude rule, so
    /// the cutoff must be evaluated per-candidate rather than skipped for
    /// the whole package. `false` means the package's exclude rules (if
    /// any) are all name-only and were already handled by
    /// [`Self::excludes_all_versions`].
    pub fn has_versioned_exclude(&self, name: &str) -> bool {
        self.exclude.has_versioned_match(name)
    }
}

/// Format a Unix epoch second count as an ISO-8601 UTC `Z` string. The
/// resolver only ever compares these against npm registry timestamps,
/// which are emitted in this exact shape — so we can ship our own
/// formatter and skip pulling in `chrono`/`time`. Algorithm adapted
/// from the days-from-epoch trick used by `time` and `civil` crates.
///
/// `aube/src/commands/sbom.rs` carries a near-identical formatter
/// for the SPDX/CycloneDX writers; that one emits seconds-only
/// (`...:00Z`) since SBOM consumers don't expect millis. Don't merge
/// without checking which format each caller needs — the npm registry
/// `time` map always has milliseconds, lex compare relies on it.
pub(crate) fn format_iso8601_utc(epoch_secs: u64) -> String {
    format_instant(Duration::from_secs(epoch_secs))
}

/// [`format_iso8601_utc`] for a moment between two seconds.
fn format_instant(since_epoch: Duration) -> String {
    let epoch_secs = since_epoch.as_secs();
    let days = (epoch_secs / 86_400) as i64;
    let secs_of_day = epoch_secs % 86_400;
    let h = secs_of_day / 3600;
    let m = (secs_of_day % 3600) / 60;
    let s = secs_of_day % 60;
    let (y, mo, d) = civil_from_days(days);
    let millis = since_epoch.subsec_millis();
    format!("{y:04}-{mo:02}-{d:02}T{h:02}:{m:02}:{s:02}.{millis:03}Z")
}

/// Convert a day count from the Unix epoch (1970-01-01) to a
/// proleptic Gregorian (year, month, day). Lifted from Howard Hinnant's
/// `civil_from_days` paper, which the `time` crate uses.
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let y = if m <= 2 { y + 1 } else { y };
    (y, m, d)
}

/// A resolved package emitted during resolution, allowing the caller
/// to start fetching tarballs before resolution is fully complete.
#[derive(Debug, Clone)]
pub struct ResolvedPackage {
    pub dep_path: String,
    pub name: String,
    pub version: String,
    pub integrity: Option<String>,
    /// Exact tarball URL reported by the packument's `dist.tarball`
    /// field, or preserved from an existing lockfile. Most npm
    /// packages can re-derive this from name + version, but JSR's
    /// npm-compatible registry uses opaque tarball paths, so fetchers
    /// must prefer this when it is available.
    pub tarball_url: Option<String>,
    /// Real registry name when this package is an npm-alias
    /// (`"h3-v2": "npm:h3@..."`). `name` is the alias (`h3-v2` — the
    /// folder in `node_modules/`), `alias_of` is what the streaming
    /// fetch client uses to derive the tarball URL and store-index
    /// key. `None` for non-aliased packages, in which case `name`
    /// already matches the registry.
    pub alias_of: Option<String>,
    /// Set for non-registry packages (`file:` / `link:`). Downstream
    /// fetchers short-circuit the tarball path and materialize from
    /// disk instead.
    pub local_source: Option<LocalSource>,
    /// npm `os`/`cpu`/`libc` arrays and `engines` straight from the
    /// packument (or lockfile). The streaming fetch coordinator uses them
    /// to defer tarball downloads for optional packages that won't install
    /// on the host — a post-resolve catch-up pass after `filter_graph`
    /// fetches anything that survived the graph trim but got deferred,
    /// so required mismatched packages (which `filter_graph` doesn't
    /// drop) still get their tarball before link.
    pub os: aube_lockfile::PlatformList,
    pub cpu: aube_lockfile::PlatformList,
    pub libc: aube_lockfile::PlatformList,
    pub engines: aube_manifest::Engines,
    /// Deprecation message from the registry, carried forward so the
    /// install command can render user-facing warnings without a
    /// second packument fetch. Only populated on the fresh-resolve
    /// path; lockfile-reuse and `file:`/`link:` packages carry `None`
    /// because the packument wasn't consulted. `allowedDeprecatedVersions`
    /// suppression is applied upstream, so anything set here is meant
    /// to surface to the user.
    pub deprecated: Option<Arc<str>>,
    /// Best-effort install-size hint from the packument's
    /// `dist.unpackedSize`. Summed across the resolve stream to drive
    /// the `4.2 MB / ~13.8 MB` segment in the progress bar. `None`
    /// when the packument doesn't carry the field (older publishes,
    /// `file:`/`link:` deps, JSR packages without npm metadata).
    pub unpacked_size: Option<u64>,
    /// Resolver's view of remaining work at the moment this package
    /// was sent: the size of the BFS queue plus any packument fetches
    /// still in flight plus transitives deferred behind a time-based
    /// cutoff. `received_count + pending` is a non-strict lower bound
    /// on the final resolved-package count, used by the install
    /// progress UI to render a real bar during the resolving phase
    /// instead of an empty placeholder. Approximate by construction —
    /// a packument fetch completing without enqueueing children can
    /// transiently shrink the frontier, so the install side raises
    /// the displayed denominator with `fetch_max` semantics.
    pub pending: usize,
}

impl ResolvedPackage {
    /// Registry lookup name — `alias_of` when set, otherwise `name`.
    /// Every tarball URL + store index site routes through this
    /// accessor so aliased packages resolve to the real registry
    /// entry without leaking the alias-qualified name into network
    /// requests (where it would 404).
    pub fn registry_name(&self) -> &str {
        self.alias_of.as_deref().unwrap_or(&self.name)
    }

    /// See [`aube_lockfile::LockedPackage::archive_key`].
    pub fn archive_key(&self) -> String {
        let package = aube_lockfile::LockedPackage {
            name: self.name.clone(),
            version: self.version.clone(),
            alias_of: self.alias_of.clone(),
            local_source: self.local_source.clone(),
            dep_path: self.dep_path.clone(),
            ..Default::default()
        };
        package.archive_key()
    }

    /// See [`aube_lockfile::LockedPackage::named_registry`].
    pub fn named_registry(&self) -> Option<&str> {
        aube_lockfile::registry_in_key(&self.name, &self.dep_path)
    }
}

/// Whose dependencies on workspace projects are copies: pnpm's `injected` ones. A linked
/// project loads the peers it has itself. A copy is a package, `ui@file:ui`, and binds
/// its peers where it is installed.
#[derive(Debug, Clone, Copy)]
pub struct InjectedProjects {
    /// `injectWorkspacePackages`: everybody's. Otherwise those that `dependenciesMeta`
    /// marks as `injected`.
    pub all: bool,
    /// `dedupeInjectedDeps`: link the project after all where a copy would be the same.
    pub dedupe: bool,
}

/// Which version-picking strategy the resolver uses for a workspace.
/// Mirrors pnpm's `resolution-mode` setting.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[non_exhaustive]
pub enum ResolutionMode {
    /// Classic pnpm behavior: every dep resolves to the highest version
    /// satisfying its range.
    #[default]
    Highest,
    /// Pick the lowest version that satisfies each direct-dep range,
    /// then constrain transitive picks to versions published on or
    /// before a cutoff date derived from the max publish time of
    /// already-locked packages. Matches pnpm's `time-based` mode.
    TimeBased,
    /// Pick the lowest version that satisfies each direct-dependency range,
    /// while resolving transitive dependencies normally. Unlike `TimeBased`,
    /// this mode does not apply a publish-date cutoff.
    LowestDirect,
}

/// What a command picked for a dependency before the resolve.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Pick {
    Version {
        version: String,
        /// What the command asks for, which takes more than the range that's saved for the
        /// version. In an npm project a peer can bring about another version in it.
        asked: String,
    },
    /// The newest commit a git dependency's spec leads to, whichever one the lockfile
    /// holds.
    NewestCommit,
    /// The version that a tag in the command leads to, as in `update x@latest`. In an npm
    /// project no peer changes that, as it would for a tag in `package.json`.
    Tagged,
}

impl Pick {
    pub fn version(&self) -> Option<&str> {
        match self {
            Self::Version { version, .. } => Some(version),
            Self::NewestCommit | Self::Tagged => None,
        }
    }
}

/// See [`Resolver::with_picks`](crate::Resolver::with_picks). The inner maps go by the name in `package.json`.
#[derive(Clone, Debug, Default)]
pub struct Picks {
    /// For the dependencies of a project, by its importer path.
    pub projects: BTreeMap<String, BTreeMap<String, Pick>>,
    /// For the entries of a catalog, by its name. Every project that refers to
    /// one installs the pick.
    pub catalogs: BTreeMap<String, BTreeMap<String, Pick>>,
    /// The ranges and tags that count in place of what the packages declare, by name, as in
    /// `update x@2.0.0` where only packages need `x`.
    pub packages: BTreeMap<String, String>,
}
