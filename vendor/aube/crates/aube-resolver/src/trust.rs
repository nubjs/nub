//! Trust-policy enforcement.
//!
//! Mirrors pnpm's `failIfTrustDowngraded`
//! (resolving/npm-resolver/src/trustChecks.ts), verified against pnpm's
//! own test suite. Three trust-evidence sources, ranked
//! `StagedPublish (3) > TrustedPublisher (2) > Provenance (1)`. What counts
//! as each depends on whose policy it is ([`TrustRules`]): in a project that
//! doesn't set one, aube only accepts the structured metadata shapes npm emits after
//! server-side checks: `approver` must be present, `_npmUser.trustedPublisher`
//! must name a publisher id, and `dist.attestations.provenance` must
//! name an SLSA provenance predicate. This is metadata-shape validation,
//! not install-time cryptographic verification of the attestation bundle.
//! The check runs immediately after a version is picked from a packument:
//! if any strictly older version of the same package had stronger trust
//! evidence, the install fails. Pre-2010 packuments without per-version
//! `time` entries error when the picked version isn't excluded — same as
//! pnpm.

use crate::UndatedVersions;
use crate::platform::edges;
use crate::semver_util::{PublishTimes, tag_stand_in};
use aube_lockfile::{DepType, LocalSource, LockedPackage, LockfileGraph, resolve_dep_edge};
use aube_registry::{Attestations, NpmUser, Packument, VersionMetadata, VersionTrustMetadata};
use aube_util::path_glob::{Dots, PathGlob};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

/// Trust-evidence ranks. Higher is stronger. Variants intentionally do
/// not derive `Ord` — the variant declaration order does not match the
/// rank order, so callers must go through [`Self::rank`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrustEvidence {
    StagedPublish,
    TrustedPublisher,
    Provenance,
}

impl TrustEvidence {
    pub fn rank(self) -> u8 {
        match self {
            Self::StagedPublish => 3,
            Self::TrustedPublisher => 2,
            Self::Provenance => 1,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::StagedPublish => "staged publish approval",
            Self::TrustedPublisher => "trusted publisher",
            Self::Provenance => "provenance attestation",
        }
    }
}

/// Whose reading of a release's evidence a check follows.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum TrustRules {
    /// For the check that runs unless a project turns it off: evidence counts
    /// in the shape that npm gives it.
    #[default]
    BuiltIn,
    /// `trustPolicy: no-downgrade` as pnpm 10 applies it: any trusted
    /// publisher or provenance attestation counts.
    Pnpm10,
    /// As pnpm 11 and later apply it: a trusted publisher counts only together
    /// with a provenance attestation, and a staged publish for more than both.
    Pnpm11,
}

impl TrustRules {
    /// The word that a machine remembers a version by which passes. Another pnpm may
    /// refuse that version.
    pub(crate) fn kept_as(self) -> &'static str {
        match self {
            Self::BuiltIn => "built-in",
            Self::Pnpm10 => "no-downgrade-10",
            Self::Pnpm11 => "no-downgrade",
        }
    }

    fn evidence(
        self,
        approver: Option<&serde_json::Value>,
        user: Option<&NpmUser>,
        attestations: Option<&Attestations>,
    ) -> Option<TrustEvidence> {
        let publisher = user.and_then(|user| user.trusted_publisher.as_ref());
        let provenance = attestations.and_then(|all| all.provenance.as_ref());
        let (staged, trusted, attested) = match self {
            Self::BuiltIn => (
                approver.is_some_and(is_approver),
                publisher.is_some_and(is_trusted_publisher),
                provenance.is_some_and(is_provenance),
            ),
            Self::Pnpm10 => (false, publisher.is_some(), provenance.is_some()),
            Self::Pnpm11 => (
                user.is_some_and(|user| user.approver.is_some()),
                publisher.is_some() && provenance.is_some(),
                provenance.is_some(),
            ),
        };
        if staged {
            Some(TrustEvidence::StagedPublish)
        } else if trusted {
            Some(TrustEvidence::TrustedPublisher)
        } else {
            attested.then_some(TrustEvidence::Provenance)
        }
    }

    fn evidence_for(self, meta: &VersionMetadata) -> Option<TrustEvidence> {
        let attestations = meta.dist.as_ref().and_then(|d| d.attestations.as_ref());
        self.evidence(meta.approver.as_ref(), meta.npm_user.as_ref(), attestations)
    }

    fn compact_evidence_for(self, meta: &VersionTrustMetadata) -> Option<TrustEvidence> {
        let attestations = meta.dist.as_ref().and_then(|d| d.attestations.as_ref());
        self.evidence(meta.approver.as_ref(), meta.npm_user.as_ref(), attestations)
    }
}

/// Strongest trust evidence carried by a single version's metadata.
/// `approver` outranks `_npmUser.trustedPublisher`, which outranks
/// `dist.attestations.provenance`.
pub fn evidence_for(meta: &VersionMetadata) -> Option<TrustEvidence> {
    TrustRules::BuiltIn.evidence_for(meta)
}

/// `trustPolicy: no-downgrade` with the settings beside it.
#[derive(Debug, Clone, Default)]
pub struct TrustCheck {
    pub rules: TrustRules,
    pub exclude: TrustExcludeRules,
    /// Minutes after which a version is no longer checked.
    pub ignore_after: Option<u64>,
    /// What becomes of a version that the registry doesn't date, which leaves nothing to
    /// compare it by. The built-in check, which nobody asked for, takes every version of a
    /// registry that keeps no publish times.
    pub undated: UndatedVersions,
}

fn is_approver(v: &serde_json::Value) -> bool {
    match v {
        serde_json::Value::Null => false,
        serde_json::Value::String(s) => !s.is_empty(),
        serde_json::Value::Array(a) => a.iter().any(is_approver),
        serde_json::Value::Object(o) => o.values().any(is_approver),
        serde_json::Value::Bool(b) => *b,
        serde_json::Value::Number(n) => {
            n.as_i64().is_some_and(|i| i != 0)
                || n.as_u64().is_some_and(|u| u != 0)
                || n.as_f64().is_some_and(|f| f != 0.0)
        }
    }
}

fn is_trusted_publisher(v: &serde_json::Value) -> bool {
    v.as_object()
        .and_then(|o| o.get("id"))
        .and_then(|id| id.as_str())
        .is_some_and(|id| !id.is_empty())
}

fn is_provenance(v: &serde_json::Value) -> bool {
    v.as_object()
        .and_then(|o| o.get("predicateType"))
        .and_then(|predicate| predicate.as_str())
        .is_some_and(|predicate| {
            predicate
                .strip_prefix("https://slsa.dev/provenance/v")
                .and_then(|suffix| suffix.chars().next())
                .is_some_and(|c| c.is_ascii_digit())
        })
}

#[derive(Debug)]
pub enum TrustCheckError {
    Downgrade(TrustDowngradeDetails),
    /// The registry doesn't date the version, or no longer has its manifest.
    MissingTime(MissingTimeDetails),
}

#[derive(Debug, Clone)]
pub struct TrustDowngradeDetails {
    pub name: String,
    pub picked_version: String,
    pub current_evidence: Option<TrustEvidence>,
    pub prior_evidence: TrustEvidence,
    pub prior_version: String,
}

impl TrustDowngradeDetails {
    /// Says that `version` takes the place of the refused one.
    pub(crate) fn warn_skipped(&self, version: &str) {
        self.warn(format_args!("resolved to {}@{version} instead", self.name));
    }

    /// Says that nothing takes the place of the refused one, an optional dependency.
    pub(crate) fn warn_left_out(&self) {
        self.warn(format_args!("installing without this optional dependency"));
    }

    /// Says that `optional`, which needs the refused one, is left out.
    fn warn_left_out_above(&self, optional: &str) {
        self.warn(format_args!(
            "installing without {optional}, an optional dependency that needs it"
        ));
    }

    fn warn(&self, outcome: std::fmt::Arguments<'_>) {
        let evidence = self.current_evidence;
        tracing::warn!(
            code = aube_codes::warnings::WARN_AUBE_TRUST_DOWNGRADE_SKIPPED,
            "skipped {}@{} (trustPolicy=no-downgrade): earlier published version {} had {} but \
             this version has {}; {outcome}",
            self.name,
            self.picked_version,
            self.prior_version,
            self.prior_evidence.label(),
            evidence.map_or("no trust evidence", TrustEvidence::label),
        );
    }
}

/// Whether `package` is a folder or an archive on this machine.
pub(crate) fn is_local(package: &LockedPackage) -> bool {
    let source = package.local_source.as_ref();
    source.and_then(LocalSource::path).is_some()
}

/// Leaves out each optional dependency that needs a package in `refused_below`, and what came
/// only with it, as pnpm 12.9 and later do. A key there is a package that depends on a version
/// the policy refuses. Since 12.30 it still stops at what a project or a local package declares.
pub(crate) fn leave_out_what_needs_refused(
    graph: &mut LockfileGraph,
    mut refused_below: BTreeMap<String, TrustDowngradeDetails>,
) -> Result<(), TrustDowngradeDetails> {
    graph.retain_reached();
    let packages = &graph.packages;
    let target =
        |name: &str, tail: &str| resolve_dep_edge(name, tail, |k| packages.contains_key(k));
    loop {
        let mut above = Vec::new();
        for (key, package) in packages {
            let mut required = edges(package).filter(|(_, _, optional)| !optional);
            let cause =
                required.find_map(|(name, tail, _)| refused_below.get(&target(name, tail)?));
            if let Some(cause) = cause.filter(|_| !refused_below.contains_key(key)) {
                above.push((key.clone(), cause.clone()));
            }
        }
        if above.is_empty() {
            break;
        }
        refused_below.extend(above);
    }
    let lacks_own = aube_util::engine_context().lacks_refused_optional(true);
    let mut named = BTreeSet::new();
    let mut warn = |key: &str, cause: &TrustDowngradeDetails| {
        if named.insert(key.to_string()) {
            cause.warn_left_out_above(&packages[key].spec_key());
        }
    };
    for (importer, deps) in &mut graph.importers {
        let (gone, kept): (Vec<_>, _) = std::mem::take(deps)
            .into_iter()
            .partition(|dep| refused_below.contains_key(&dep.dep_path));
        *deps = kept;
        for dep in gone {
            let cause = &refused_below[&dep.dep_path];
            if dep.dep_type != DepType::Optional || !lacks_own {
                return Err(cause.clone());
            }
            warn(&dep.dep_path, cause);
            let skipped = &mut graph.skipped_optional_dependencies;
            let skipped = skipped.entry(importer.clone()).or_default();
            skipped.extend(dep.specifier.map(|specifier| (dep.name, specifier)));
        }
    }
    let mut left_out = Vec::new();
    for (key, package) in packages {
        if refused_below.contains_key(key) {
            continue;
        }
        for (name, tail, _) in edges(package) {
            let Some(child) = target(name, tail) else {
                continue;
            };
            let Some(cause) = refused_below.get(&child) else {
                continue;
            };
            if is_local(package) && !lacks_own {
                return Err(cause.clone());
            }
            warn(&child, cause);
            left_out.push((key.clone(), name.clone()));
        }
    }
    for (key, name) in left_out {
        if let Some(package) = graph.packages.get_mut(&key) {
            package.optional_dependencies.remove(&name);
            package.dependencies.remove(&name);
        }
    }
    graph.retain_reached();
    Ok(())
}

#[derive(Debug)]
pub struct MissingTimeDetails {
    pub name: String,
    pub version: String,
}

/// The strongest trust evidence carried by a version published before the
/// selected release.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PriorTrustEvidence {
    pub version: String,
    pub evidence: TrustEvidence,
}

/// Find the strongest trust evidence on a release published before
/// `picked_version`.
///
/// Stable releases ignore evidence from prereleases, matching
/// [`check_no_downgrade`]. Returns `None` when the selected version has no
/// publish time or no earlier release carries trust evidence.
pub fn strongest_prior_evidence(
    packument: &Packument,
    picked_version: &str,
) -> Option<PriorTrustEvidence> {
    let all = packument.versions.iter();
    let evidence = all.map(|(version, meta)| (version, evidence_for(meta)));
    strongest_before(&packument.time, picked_version, evidence)
}

fn strongest_before<'a>(
    time: &BTreeMap<String, String>,
    picked_version: &str,
    all: impl Iterator<Item = (&'a String, Option<TrustEvidence>)>,
) -> Option<PriorTrustEvidence> {
    let picked_time = time.get(picked_version)?;
    let exclude_prereleases = !is_prerelease(picked_version);
    let mut best: Option<PriorTrustEvidence> = None;
    for (version, evidence) in all {
        let Some(evidence) = evidence else {
            continue;
        };
        if best
            .as_ref()
            .is_some_and(|best| best.evidence.rank() >= evidence.rank())
            || version == picked_version
            || time.get(version).is_none_or(|time| time >= picked_time)
            || (exclude_prereleases && is_prerelease(version))
        {
            continue;
        }
        best = Some(PriorTrustEvidence {
            version: version.clone(),
            evidence,
        });
    }
    best
}

fn is_prerelease(version: &str) -> bool {
    node_semver::Version::parse(version).is_ok_and(|version| !version.pre_release.is_empty())
}

/// Run the trust-downgrade check. Returns `Ok(())` when the picked
/// version is acceptable (excluded, missing-evidence-everywhere, older
/// than `ignore_after`, or carrying evidence at least as strong
/// as the strongest prior version's). Errors otherwise.
///
/// Step ordering matters: exclude check runs *before* the time lookup
/// so an excluded `name@version` does not surface a `MissingTime` error
/// when the registry omits the `time` field. Verified against pnpm's
/// `does not fail with ERR_PNPM_MISSING_TIME when ... excluded` tests.
pub fn check_no_downgrade(
    packument: &Packument,
    picked_version: &str,
    picked_meta: &VersionMetadata,
    check: &TrustCheck,
) -> Result<(), TrustCheckError> {
    let all = packument.versions.iter();
    check.judge(
        &packument.name,
        &packument.time,
        picked_version,
        Some(check.rules.evidence_for(picked_meta)),
        all.map(|(version, meta)| (version, check.rules.evidence_for(meta))),
    )
}

impl TrustCheck {
    /// Whether the version goes unchecked because its registry keeps no publish
    /// times. pnpm 11 says so where a project has asked for the check.
    pub(crate) fn is_unanswered(&self, name: &str, version: &str, packument: &Packument) -> bool {
        self.rules == TrustRules::Pnpm11
            && self.undated.pass()
            && !(self.undated).dates(&packument.time, packument.versions.keys())
            && !self.exclude.excludes(name, version)
    }

    /// `picked` is the evidence of the version, `None` without its manifest.
    fn judge<'a>(
        &self,
        name: &str,
        time: &BTreeMap<String, String>,
        picked_version: &str,
        picked: Option<Option<TrustEvidence>>,
        all: impl Iterator<Item = (&'a String, Option<TrustEvidence>)> + Clone,
    ) -> Result<(), TrustCheckError> {
        if self.exclude.excludes(name, picked_version) {
            return Ok(());
        }
        let missing = || {
            TrustCheckError::MissingTime(MissingTimeDetails {
                name: name.to_string(),
                version: picked_version.to_string(),
            })
        };

        // Registry doesn't publish `time` at all — local Verdaccio fixtures,
        // some private mirrors, ancient registry forks. Without per-version
        // publish times we can't compare evidence chronologically, so skip
        // the check rather than fail every install. This degrades the
        // protection but preserves install behavior against compliant
        // registries (npmjs.org, JSR, modern Verdaccio). pnpm 10 stops there,
        // which only a project that asked for its policy can want; pnpm 11
        // skips the check too, unless `minimumReleaseAgeIgnoreMissingTime` is
        // off.
        let versions = all.clone().map(|(version, _)| version);
        if !self.undated.dates(time, versions) {
            return if self.rules == TrustRules::BuiltIn || self.undated.pass() {
                Ok(())
            } else {
                Err(missing())
            };
        }

        let Some(picked_time) = time.get(picked_version) else {
            return match self.undated {
                UndatedVersions::Passed => Ok(()),
                UndatedVersions::Refused | UndatedVersions::ByPackage { .. } => Err(missing()),
            };
        };
        if let Some(minutes) = self.ignore_after
            && minutes > 0
            && let Some(cutoff) = cutoff_iso8601(minutes)
            && picked_time.as_str() < cutoff.as_str()
        {
            return Ok(());
        }
        let picked_evidence = picked.ok_or_else(missing)?;

        match strongest_before(time, picked_version, all) {
            Some(prior)
                if picked_evidence.map_or(0, TrustEvidence::rank) < prior.evidence.rank() =>
            {
                Err(TrustCheckError::Downgrade(TrustDowngradeDetails {
                    name: name.to_string(),
                    picked_version: picked_version.to_string(),
                    current_evidence: picked_evidence,
                    prior_evidence: prior.evidence,
                    prior_version: prior.version,
                }))
            }
            _ => Ok(()),
        }
    }
}

/// Find the best version satisfying `range_str` that clears both the age
/// cutoff and [`check_no_downgrade`], searching away from a version the
/// trust gate just rejected.
///
/// The age gate already backtracks: `pick_version` scans every satisfying
/// version and keeps the newest one clearing the cutoff, so a too-new release
/// costs the user an older pick rather than the whole install. The trust gate
/// used to abort instead, which deadlocks whenever a package publishes one
/// version manually between two attested ones — the age gate walks down to the
/// manual publish, the trust gate refuses it, and a fully-signed release
/// sitting one version lower is never considered. This makes the two gates
/// consistent, for a dist-tag too. pnpm does the same from 11.28 on.
///
/// A range is bounded at `rejected_version` in the pick's own direction — strictly
/// lower for a highest-wins pick, strictly higher for `pick_lowest`. Unbounded, a
/// re-pick could climb ABOVE `dist-tags.latest` and hand back a release the
/// publisher has already moved the tag off, which is the same trap
/// `pick_version` avoids for a tag that is too new.
///
/// Two tiers, mirroring [`crate::resolve::vulnerable::prefer_non_vulnerable_pick`]:
/// a known-vulnerable version is a worse answer than a clean one, but still a
/// better answer than failing the install, so it ranks second rather than
/// being excluded. Trust and age are hard filters in both tiers.
///
/// Cost is `O(versions²)` in the worst case — `check_no_downgrade` walks the
/// packument once per candidate — and is paid only on the failure path, after
/// the ordinary pick has already been refused.
#[allow(clippy::too_many_arguments)]
pub(crate) fn repick_past_downgrade<'a>(
    packument: &'a Packument,
    registry_name: &str,
    range_str: &str,
    rejected_version: &str,
    pick_lowest: bool,
    cutoff: Option<&str>,
    exempt_cutoff: Option<&str>,
    undated: UndatedVersions,
    check: &TrustCheck,
    vulnerable_ranges: &std::collections::BTreeMap<String, Vec<String>>,
    is_age_exempt: impl Fn(&str, Option<&node_semver::Version>) -> bool,
) -> Option<&'a VersionMetadata> {
    let times = PublishTimes::read(packument, undated);
    let clears = |raw: &str, version: &node_semver::Version, meta: &VersionMetadata| {
        let cutoff = match is_age_exempt(raw, Some(version)) {
            true => exempt_cutoff,
            false => cutoff,
        };
        times.clear(raw, cutoff) && check_no_downgrade(packument, raw, meta, check).is_ok()
    };
    let is_vulnerable = |raw: &str| {
        crate::resolve::vulnerable::is_vulnerable(registry_name, raw, vulnerable_ranges)
    };
    let Ok(range) = aube_semver::parse_range(crate::semver_util::normalize_range(range_str)) else {
        // A tag moves as it does past a version that is too new.
        let tagged = packument.dist_tags.get(range_str)?;
        let rule = aube_util::engine_context().tag_stand_in;
        let stand_in = |admits: &dyn Fn(&str) -> bool| {
            tag_stand_in(rule, packument, range_str, tagged, |raw, version| {
                admits(raw) && clears(raw, version, &packument.versions[raw])
            })
        };
        return stand_in(&|raw| !is_vulnerable(raw)).or_else(|| stand_in(&|_| true));
    };
    let rejected = node_semver::Version::parse(rejected_version).ok()?;

    let mut best: Option<(node_semver::Version, &'a VersionMetadata)> = None;
    let mut best_vulnerable: Option<(node_semver::Version, &'a VersionMetadata)> = None;
    for (ver_str, meta) in &packument.versions {
        let Ok(version) = node_semver::Version::parse(ver_str) else {
            continue;
        };
        // Away from the rejected pick, never past it.
        if pick_lowest {
            if version <= rejected {
                continue;
            }
        } else if version >= rejected {
            continue;
        }
        if !range.satisfies_node(&version) {
            continue;
        }
        if !clears(ver_str, &version, meta) {
            continue;
        }
        let tier = match is_vulnerable(ver_str) {
            true => &mut best_vulnerable,
            false => &mut best,
        };
        if crate::semver_util::outranks(&version, meta, tier.as_ref(), pick_lowest) {
            *tier = Some((version, meta));
        }
    }
    best.or(best_vulnerable).map(|(_, meta)| meta)
}

/// The version that a resolve takes for `range` in place of `picked`, which
/// [`pick_direct_version`](crate::pick_direct_version) gave, if the check refuses
/// that one. `None` if it doesn't, or if no other version will do either.
pub fn pick_past_downgrade<'a>(
    packument: &'a Packument,
    registry_name: &str,
    range: &str,
    picked: &VersionMetadata,
    minimum_release_age: Option<&crate::MinimumReleaseAge>,
    lowest: bool,
    check: &TrustCheck,
) -> Option<&'a VersionMetadata> {
    let refused = check_no_downgrade(packument, &picked.version, picked, check).err()?;
    let TrustCheckError::Downgrade(refused) = refused else {
        return None;
    };
    let cutoff = minimum_release_age.and_then(crate::MinimumReleaseAge::cutoff);
    let another = repick_past_downgrade(
        packument,
        registry_name,
        range,
        &refused.picked_version,
        lowest,
        cutoff.as_deref(),
        None,
        minimum_release_age.map_or_else(UndatedVersions::default, |age| age.undated()),
        check,
        &BTreeMap::new(),
        |version, parsed| {
            minimum_release_age.is_some_and(|age| age.exempts(registry_name, version, parsed))
        },
    )?;
    refused.warn_skipped(&another.version);
    Some(another)
}

/// Trust-policy check using the compact history fetched for an exact
/// dependency. The selected release remains full [`VersionMetadata`]; only
/// historical releases use the evidence-only representation.
pub fn check_no_downgrade_compact(
    packument: &Packument,
    picked_version: &str,
    picked_meta: &VersionMetadata,
    history: &BTreeMap<String, VersionTrustMetadata>,
    check: &TrustCheck,
) -> Result<(), TrustCheckError> {
    check.judge(
        &packument.name,
        &packument.time,
        picked_version,
        Some(check.rules.evidence_for(picked_meta)),
        compact_evidence(history, check.rules),
    )
}

/// Trust-policy check over a standalone compact trust history — no full
/// [`Packument`] or [`VersionMetadata`] in hand. Used for the versions in a
/// lockfile, by [`crate::LockedCheck`].
pub fn check_no_downgrade_history(
    name: &str,
    history: &aube_registry::PackumentTrustHistory,
    picked_version: &str,
    check: &TrustCheck,
) -> Result<(), TrustCheckError> {
    let picked = history.versions.get(picked_version);
    check.judge(
        name,
        &history.time,
        picked_version,
        picked.map(|meta| check.rules.compact_evidence_for(meta)),
        compact_evidence(&history.versions, check.rules),
    )
}

fn compact_evidence(
    history: &BTreeMap<String, VersionTrustMetadata>,
    rules: TrustRules,
) -> impl Iterator<Item = (&String, Option<TrustEvidence>)> + Clone {
    let all = history.iter();
    all.map(move |(version, meta)| (version, rules.compact_evidence_for(meta)))
}

fn cutoff_iso8601(minutes_ago: u64) -> Option<String> {
    let now = SystemTime::now().duration_since(UNIX_EPOCH).ok()?.as_secs();
    let cutoff_secs = now.saturating_sub(minutes_ago * 60);
    Some(crate::types::format_iso8601_utc(cutoff_secs))
}

/// Parsed `trustPolicyExclude` rules. Mirrors pnpm's
/// `createPackageVersionPolicy` (config/version-policy/src/index.ts).
/// Each rule is `<name>` (matches all versions, supports `*` glob in
/// the name) or `<name>@<semver-range>[ || <semver-range>]…` (no name
/// globs combined with versions).
pub const DEFAULT_TRUST_POLICY_EXCLUDES: &[&str] = &[
    // @octokit maintains several major-version lines in parallel and backports
    // fixes to older lines without provenance attestation. A backport (e.g.
    // @octokit/endpoint@9.0.6) is published after an attested newer major
    // (10.1.0), so the no-downgrade check flags the legitimate older release.
    "@octokit/endpoint",
    // @hono/node-server@1.19.15 (2026-07-24) was hand-published without
    // attestation after the trusted 2.0.10 release (2026-07-15). Trusted
    // publishing resumed with 1.19.17, so keep the exception version-scoped.
    "@hono/node-server@1.19.15",
    "chokidar",
    "eslint-config-prettier",
    "eslint-import-resolver-typescript",
    "nanoid",
    "react-redux",
    "reselect",
    "semver",
    "ua-parser-js",
    "undici",
    "undici-types",
    "vite",
];

/// A parsed package-version policy: a set of `<name>[@<semver-range>…]`
/// rules with `*` name globs. pnpm backs both `trustPolicyExclude` and
/// `minimumReleaseAgeExclude` with the same `createPackageVersionPolicy`
/// engine, so we do too — `TrustExcludeRules` is the neutral
/// [`PackageVersionPolicy`] type seeded with the trust defaults, while
/// `minimumReleaseAgeExclude` builds an empty one from user rules only.
///
/// # Warning
///
/// Because this is an alias for [`TrustExcludeRules`],
/// `PackageVersionPolicy::default()` runs that type's [`Default`] impl,
/// which seeds [`DEFAULT_TRUST_POLICY_EXCLUDES`] (40+ well-known
/// packages). For the age gate that is wrong — it would silently exempt
/// those packages from `minimumReleaseAge`. Age-gate call sites must use
/// [`TrustExcludeRules::empty`]; never `default()`, `#[derive(Default)]`
/// on a containing struct, or `unwrap_or_default()`.
pub type PackageVersionPolicy = TrustExcludeRules;

#[derive(Debug, Clone)]
pub struct TrustExcludeRules {
    rules: Vec<TrustExcludeRule>,
}

impl Default for TrustExcludeRules {
    fn default() -> Self {
        // Parse the entries rather than assuming each is a bare name, so a
        // future `name@range` default actually works. The previous
        // `from_name_excludes` hardcoded `version_ranges: None`, which would
        // have compiled such an entry into a name matcher for the literal
        // string `"name@range"` — silently matching nothing and dropping the
        // exemption rather than erroring. Every current entry is a bare name,
        // for which this is behavior-identical. The list is a compile-time
        // constant, so a malformed entry is an authoring bug;
        // `default_excludes_known_provenance_churn_packages` asserts each one
        // parses.
        Self::parse(DEFAULT_TRUST_POLICY_EXCLUDES)
            .expect("DEFAULT_TRUST_POLICY_EXCLUDES must be valid exclude patterns")
    }
}

#[derive(Debug, Clone)]
struct TrustExcludeRule {
    name_matcher: NameMatcher,
    /// `None` → rule matches every version of any name match.
    /// `Some(ranges)` → rule matches any version satisfying one range.
    version_ranges: Option<Vec<aube_semver::Range>>,
}

#[derive(Debug, Clone)]
enum NameMatcher {
    Exact(String),
    Glob(GlobMatcher),
    Any,
    /// As npm matches a name, whose `*` stops at the `/` of a scope.
    Npm(Arc<[PathGlob]>),
}

#[derive(Debug, Clone)]
struct GlobMatcher {
    parts: Vec<String>,
    leading_wildcard: bool,
    trailing_wildcard: bool,
}

// Shared by both `trustPolicyExclude` and `minimumReleaseAgeExclude`, so
// the message text stays setting-neutral — the caller's log line names
// the specific setting the bad entry came from.
#[derive(Debug, thiserror::Error, miette::Diagnostic)]
pub enum TrustExcludeParseError {
    #[error("invalid exclude pattern `{pattern}`: version selectors must be valid semver ranges")]
    #[diagnostic(code(ERR_AUBE_TRUST_EXCLUDE_INVALID_VERSION_UNION))]
    InvalidVersionUnion { pattern: String },
    #[error(
        "invalid exclude pattern `{pattern}`: name patterns (`*`) cannot be combined with version unions"
    )]
    #[diagnostic(code(ERR_AUBE_TRUST_EXCLUDE_NAME_GLOB_WITH_VERSIONS))]
    NameGlobWithVersions { pattern: String },
}

impl TrustExcludeRules {
    /// A policy that matches nothing. Used as the
    /// `minimumReleaseAgeExclude` default — unlike [`Default`], which
    /// seeds the trust-specific exclude list, the age gate must start
    /// with no exemptions.
    pub fn empty() -> Self {
        Self { rules: Vec::new() }
    }

    pub fn is_empty(&self) -> bool {
        self.rules.is_empty()
    }

    pub fn len(&self) -> usize {
        self.rules.len()
    }

    /// Return whether this policy excludes `name@version`.
    pub fn excludes(&self, name: &str, version: &str) -> bool {
        match node_semver::Version::parse(version) {
            Ok(version) => self.matches(name, &version),
            Err(_) => self.matches_name_only(name),
        }
    }

    /// Adds the names and globs of npm's `min-release-age-exclude`. npm turns extended
    /// globs, comments and negation off, so one written with them exempts nothing.
    pub fn add_npm_patterns<'p>(&mut self, patterns: impl IntoIterator<Item = &'p str>) {
        let patterns = patterns.into_iter().filter(|it| !it.contains('('));
        self.rules.extend(patterns.map(|pattern| TrustExcludeRule {
            name_matcher: NameMatcher::Npm(PathGlob::alternatives(pattern).into()),
            version_ranges: None,
        }));
    }

    pub fn with_defaults_and_user_rules(user_rules: Self) -> Self {
        let mut rules = Self::default();
        rules.rules.extend(user_rules.rules);
        rules
    }

    pub fn parse<I, S>(patterns: I) -> Result<Self, TrustExcludeParseError>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let mut rules = Vec::new();
        for pattern in patterns {
            let pattern = pattern.as_ref();
            if pattern.is_empty() {
                continue;
            }
            rules.push(parse_one(pattern)?);
        }
        Ok(Self { rules })
    }

    /// Parse a list of patterns, keeping every rule that succeeds and
    /// returning the per-pattern errors for everything that didn't.
    /// Lets the caller log malformed entries individually without
    /// dropping the rules that did parse — a strict batch `parse` would
    /// turn one typo into a silent security regression where every
    /// exclude vanishes.
    pub fn parse_lossy<I, S>(patterns: I) -> (Self, Vec<TrustExcludeParseError>)
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let mut rules = Vec::new();
        let mut errors = Vec::new();
        for pattern in patterns {
            let pattern = pattern.as_ref();
            if pattern.is_empty() {
                continue;
            }
            match parse_one(pattern) {
                Ok(rule) => rules.push(rule),
                Err(err) => errors.push(err),
            }
        }
        (Self { rules }, errors)
    }

    pub(crate) fn matches(&self, name: &str, version: &node_semver::Version) -> bool {
        for rule in &self.rules {
            if !rule.name_matcher.matches(name) {
                continue;
            }
            match &rule.version_ranges {
                None => return true,
                Some(ranges) => {
                    if ranges.iter().any(|r| r.satisfies_node(version)) {
                        return true;
                    }
                }
            }
        }
        false
    }

    /// Used when the picked version string fails semver parse — only a
    /// no-version rule can match in that case (pnpm behavior:
    /// `evaluateVersionPolicy` returns `true` for name-only rules
    /// before the version array branch is taken).
    pub(crate) fn matches_name_only(&self, name: &str) -> bool {
        self.rules
            .iter()
            .any(|r| r.version_ranges.is_none() && r.name_matcher.matches(name))
    }

    /// True when `name` is matched by at least one *version-pinned* rule
    /// (a rule carrying a version-range union — jdx/aube#989 generalized the
    /// former exact-version list to ranges; the predicate is unchanged).
    /// Callers use this to know the cutoff must be evaluated per-candidate
    /// version rather than skipped wholesale — a name-only match is handled by
    /// [`Self::matches_name_only`] instead.
    pub(crate) fn has_versioned_match(&self, name: &str) -> bool {
        self.rules
            .iter()
            .any(|r| r.version_ranges.is_some() && r.name_matcher.matches(name))
    }
}

/// Split `<name>[@<versions>]` on the separator that isn't a scope marker,
/// so a scoped name's leading `@` isn't mistaken for a version selector.
fn split_name_and_versions(pattern: &str) -> (&str, Option<&str>) {
    let at_index = match pattern.strip_prefix('@') {
        // Scoped name: the leading `@` is the scope marker, so the version
        // separator is the next `@`, offset back past the one we stripped.
        Some(rest) => rest.find('@').map(|i| i + 1),
        None => pattern.find('@'),
    };
    match at_index {
        Some(i) => (&pattern[..i], Some(&pattern[i + 1..])),
        None => (pattern, None),
    }
}

fn parse_one(pattern: &str) -> Result<TrustExcludeRule, TrustExcludeParseError> {
    let (name_part, versions_part) = split_name_and_versions(pattern);

    let version_ranges = match versions_part {
        None => None,
        Some(versions_str) => {
            if name_part.contains('*') {
                return Err(TrustExcludeParseError::NameGlobWithVersions {
                    pattern: pattern.to_string(),
                });
            }
            let mut parsed = Vec::new();
            for chunk in versions_str.split("||") {
                let trimmed = chunk.trim();
                if trimmed.is_empty() {
                    return Err(TrustExcludeParseError::InvalidVersionUnion {
                        pattern: pattern.to_string(),
                    });
                }
                let r = aube_semver::parse_range(trimmed).map_err(|_| {
                    TrustExcludeParseError::InvalidVersionUnion {
                        pattern: pattern.to_string(),
                    }
                })?;
                parsed.push(r);
            }
            Some(parsed)
        }
    };

    Ok(TrustExcludeRule {
        name_matcher: NameMatcher::compile(name_part),
        version_ranges,
    })
}

impl NameMatcher {
    fn compile(pattern: &str) -> Self {
        if pattern == "*" {
            return Self::Any;
        }
        if !pattern.contains('*') {
            return Self::Exact(pattern.to_string());
        }
        let parts: Vec<String> = pattern.split('*').map(str::to_string).collect();
        Self::Glob(GlobMatcher {
            leading_wildcard: parts.first().is_some_and(String::is_empty),
            trailing_wildcard: parts.last().is_some_and(String::is_empty),
            parts: parts.into_iter().filter(|s| !s.is_empty()).collect(),
        })
    }

    fn matches(&self, input: &str) -> bool {
        match self {
            Self::Any => true,
            Self::Exact(s) => s == input,
            Self::Glob(g) => g.matches(input),
            Self::Npm(globs) => globs.iter().any(|glob| glob.is_match(input, Dots::Spelled)),
        }
    }
}

impl GlobMatcher {
    fn matches(&self, input: &str) -> bool {
        if self.parts.is_empty() {
            return true;
        }
        let mut cursor = 0usize;
        for (i, segment) in self.parts.iter().enumerate() {
            let search_window = &input[cursor..];
            let is_first = i == 0;
            let is_last = i == self.parts.len() - 1;
            if is_first && !self.leading_wildcard {
                if !search_window.starts_with(segment.as_str()) {
                    return false;
                }
                cursor += segment.len();
            } else if is_last && !self.trailing_wildcard {
                if !search_window.ends_with(segment.as_str()) {
                    return false;
                }
                if search_window.len() < segment.len() {
                    return false;
                }
                cursor = input.len();
            } else {
                let Some(idx) = search_window.find(segment.as_str()) else {
                    return false;
                };
                cursor += idx + segment.len();
            }
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use aube_registry::{Attestations, Dist, NpmUser};
    use std::collections::BTreeMap;

    fn version(name: &str, ver: &str) -> VersionMetadata {
        VersionMetadata {
            name: name.to_string(),
            version: ver.to_string(),
            dependencies: BTreeMap::new(),
            dev_dependencies: BTreeMap::new(),
            peer_dependencies: BTreeMap::new(),
            peer_dependencies_meta: BTreeMap::new(),
            optional_dependencies: BTreeMap::new(),
            bundled_dependencies: None,
            dist: Some(Dist {
                tarball: format!("https://r/{name}/-/{name}-{ver}.tgz"),
                integrity: None,
                shasum: None,
                unpacked_size: None,
                attestations: None,
            }),
            os: Default::default(),
            cpu: Default::default(),
            libc: Default::default(),
            engines: Default::default(),
            license: Default::default(),
            funding: Default::default(),
            npm_only: Default::default(),
            bin: Default::default(),
            bin_dir: None,
            has_install_script: false,
            has_prepare_script: false,
            version_missing: false,
            deprecated: None,
            approver: None,
            npm_user: None,
        }
    }

    fn with_provenance(mut v: VersionMetadata) -> VersionMetadata {
        let dist = v.dist.as_mut().unwrap();
        dist.attestations = Some(Attestations {
            provenance: Some(serde_json::json!({
                "predicateType": "https://slsa.dev/provenance/v1"
            })),
        });
        v
    }

    fn with_trusted_publisher(mut v: VersionMetadata) -> VersionMetadata {
        v.npm_user = Some(NpmUser {
            trusted_publisher: Some(serde_json::json!({"id": "gh"})),
            ..Default::default()
        });
        v
    }

    fn with_staged_publish(mut v: VersionMetadata) -> VersionMetadata {
        v.approver = Some(serde_json::json!({"name": "release-manager"}));
        v
    }

    fn packument(name: &str, versions: Vec<(&str, &str, VersionMetadata)>) -> Packument {
        let mut p = Packument {
            name: name.to_string(),
            modified: None,
            versions: BTreeMap::new(),
            dist_tags: BTreeMap::new(),
            time: BTreeMap::new(),
        };
        for (ver, time, meta) in versions {
            p.versions.insert(ver.to_string(), meta);
            p.time.insert(ver.to_string(), time.to_string());
        }
        p
    }

    fn excluding(exclude: TrustExcludeRules) -> TrustCheck {
        TrustCheck {
            exclude,
            ..Default::default()
        }
    }

    fn checked_for(minutes: u64) -> TrustCheck {
        TrustCheck {
            ignore_after: Some(minutes),
            ..Default::default()
        }
    }

    /// What pnpm 10.34, 11.29 and 12.30 refuse, measured with an exact version
    /// published after another. Each release is spelled by its evidence: `t` a
    /// trusted publisher, `T` one without an id, `p` SLSA provenance, `P`
    /// provenance of another kind, `a` the approver npm names for a staged
    /// publish, `A` one beside `_npmUser`.
    #[test]
    fn a_policy_that_a_project_sets_counts_evidence_as_its_pnpm_does() {
        let release = |number: &str, evidence: &str| {
            let mut v = version("foo", number);
            let has = |letter: char| evidence.contains(letter);
            let publisher = match (has('t'), has('T')) {
                (true, _) => Some(serde_json::json!({ "id": "github" })),
                (_, true) => Some(serde_json::json!({ "oidcConfigId": "x" })),
                _ => None,
            };
            let someone = serde_json::json!({ "name": "someone" });
            v.approver = has('A').then(|| someone.clone());
            v.npm_user = Some(NpmUser {
                trusted_publisher: publisher,
                approver: has('a').then_some(someone),
            });
            let kind = match (has('p'), has('P')) {
                (true, _) => Some("https://slsa.dev/provenance/v1"),
                (_, true) => Some("https://example.com/other"),
                _ => None,
            };
            let provenance = kind.map(|kind| serde_json::json!({ "predicateType": kind }));
            v.dist.as_mut().unwrap().attestations = Some(Attestations { provenance });
            v
        };
        let rules = [TrustRules::BuiltIn, TrustRules::Pnpm10, TrustRules::Pnpm11];
        for (before, after, refused) in [
            ("tp", "", [true, true, true]),
            ("tp", "p", [true, true, true]),
            ("p", "", [true, true, true]),
            ("t", "", [true, true, false]),
            ("tp", "t", [false, false, true]),
            ("p", "t", [false, false, true]),
            ("a", "tp", [false, false, true]),
            ("a", "", [false, false, true]),
            ("A", "", [true, false, false]),
            ("P", "", [false, true, true]),
            ("T", "", [false, true, false]),
            ("tp", "tp", [false, false, false]),
            ("t", "tp", [false, false, false]),
        ] {
            let dated = packument(
                "foo",
                vec![
                    (
                        "1.0.0",
                        "2025-01-01T00:00:00.000Z",
                        release("1.0.0", before),
                    ),
                    ("1.1.0", "2025-02-01T00:00:00.000Z", release("1.1.0", after)),
                ],
            );
            let mut undated = dated.clone();
            undated.time = BTreeMap::from([("modified".into(), "2025-02-01T00:00:00.000Z".into())]);
            for (rules, refused) in rules.into_iter().zip(refused) {
                let check = TrustCheck {
                    rules,
                    undated: match rules {
                        TrustRules::BuiltIn | TrustRules::Pnpm10 => UndatedVersions::Refused,
                        TrustRules::Pnpm11 => UndatedVersions::ByPackage { pass: true },
                    },
                    ..Default::default()
                };
                let judged =
                    |p: &Packument| check_no_downgrade(p, "1.1.0", &p.versions["1.1.0"], &check);
                let case = format!("{before:?} then {after:?}, {rules:?}");
                let downgrade = matches!(judged(&dated), Err(TrustCheckError::Downgrade(_)));
                assert_eq!(downgrade, refused, "{case}");
                let stops = matches!(judged(&undated), Err(TrustCheckError::MissingTime(_)));
                assert_eq!(stops, rules == TrustRules::Pnpm10, "undated, {case}");
            }
        }
    }

    #[test]
    fn evidence_trusted_publisher_outranks_provenance() {
        let v = with_trusted_publisher(with_provenance(version("foo", "1.0.0")));
        assert_eq!(evidence_for(&v), Some(TrustEvidence::TrustedPublisher));
    }

    #[test]
    fn evidence_staged_publish_outranks_trusted_publisher() {
        let v = with_staged_publish(with_trusted_publisher(with_provenance(version(
            "foo", "1.0.0",
        ))));
        assert_eq!(evidence_for(&v), Some(TrustEvidence::StagedPublish));
    }

    #[test]
    fn evidence_provenance_only() {
        let v = with_provenance(version("foo", "1.0.0"));
        assert_eq!(evidence_for(&v), Some(TrustEvidence::Provenance));
    }

    #[test]
    fn evidence_npm_user_without_trusted_publisher_is_none() {
        let mut v = version("foo", "1.0.0");
        v.npm_user = Some(NpmUser::default());
        assert_eq!(evidence_for(&v), None);
    }

    #[test]
    fn evidence_malformed_trusted_publisher_is_none() {
        let mut v = version("foo", "1.0.0");
        for malformed in [
            serde_json::Value::Bool(false),
            serde_json::Value::Null,
            serde_json::json!(0),
            serde_json::json!(0.0),
            serde_json::json!(""),
            serde_json::json!([]),
            serde_json::json!({}),
            serde_json::json!({"id": ""}),
        ] {
            v.npm_user = Some(NpmUser {
                trusted_publisher: Some(malformed.clone()),
                ..Default::default()
            });
            assert_eq!(
                evidence_for(&v),
                None,
                "{malformed:?} should not count as trusted-publisher evidence"
            );
        }
    }

    #[test]
    fn evidence_empty_approver_is_none() {
        let mut v = version("foo", "1.0.0");
        for malformed in [
            serde_json::Value::Bool(false),
            serde_json::Value::Null,
            serde_json::json!(0),
            serde_json::json!(0.0),
            serde_json::json!(""),
            serde_json::json!([]),
            serde_json::json!([null]),
            serde_json::json!([false]),
            serde_json::json!([""]),
            serde_json::json!([[], {}]),
            serde_json::json!({}),
            serde_json::json!({"name": null}),
            serde_json::json!({"name": null, "email": null}),
            serde_json::json!({"name": ""}),
            serde_json::json!({"nested": {}}),
        ] {
            v.approver = Some(malformed.clone());
            assert_eq!(
                evidence_for(&v),
                None,
                "{malformed:?} should not count as staged-publish evidence"
            );
        }
    }

    #[test]
    fn evidence_truthy_scalar_approver_counts() {
        let mut v = version("foo", "1.0.0");
        for approver in [
            serde_json::Value::Bool(true),
            serde_json::json!(1),
            serde_json::json!("release-manager"),
            serde_json::json!(["release-manager"]),
            serde_json::json!({"name": "release-manager"}),
        ] {
            v.approver = Some(approver.clone());
            assert_eq!(
                evidence_for(&v),
                Some(TrustEvidence::StagedPublish),
                "{approver:?} should count as staged-publish evidence"
            );
        }
    }

    #[test]
    fn evidence_malformed_provenance_is_none() {
        let mut v = version("foo", "1.0.0");
        for malformed in [
            serde_json::Value::Bool(false),
            serde_json::Value::Null,
            serde_json::json!(0),
            serde_json::json!(""),
            serde_json::json!([]),
            serde_json::json!({}),
            serde_json::json!({"predicateType": ""}),
            serde_json::json!({"predicateType": "https://slsa.dev/provenance/"}),
            serde_json::json!({"predicateType": "https://slsa.dev/provenance/v"}),
            serde_json::json!({"predicateType": "https://slsa.dev/provenance/latest"}),
            serde_json::json!({"predicateType": "https://example.com/provenance/v1"}),
        ] {
            v.dist.as_mut().unwrap().attestations = Some(Attestations {
                provenance: Some(malformed.clone()),
            });
            assert_eq!(
                evidence_for(&v),
                None,
                "{malformed:?} should not count as provenance evidence"
            );
        }
    }

    #[test]
    fn evidence_structured_trusted_publisher_counts() {
        let mut v = version("foo", "1.0.0");
        v.npm_user = Some(NpmUser {
            trusted_publisher: Some(serde_json::json!({
                "id": "github",
                "oidcConfigId": "oidc:example"
            })),
            ..Default::default()
        });
        assert_eq!(evidence_for(&v), Some(TrustEvidence::TrustedPublisher));
    }

    #[test]
    fn evidence_none_when_neither() {
        let v = version("foo", "1.0.0");
        assert_eq!(evidence_for(&v), None);
    }

    #[test]
    fn no_evidence_anywhere_passes() {
        let p = packument(
            "foo",
            vec![
                ("1.0.0", "2025-01-01T00:00:00.000Z", version("foo", "1.0.0")),
                ("2.0.0", "2025-02-01T00:00:00.000Z", version("foo", "2.0.0")),
            ],
        );
        let picked = p.versions.get("2.0.0").unwrap();
        let result = check_no_downgrade(&p, "2.0.0", picked, &TrustCheck::default());
        assert!(result.is_ok());
    }

    #[test]
    fn first_attested_version_passes() {
        let p = packument(
            "foo",
            vec![
                ("1.0.0", "2025-01-01T00:00:00.000Z", version("foo", "1.0.0")),
                (
                    "2.0.0",
                    "2025-02-01T00:00:00.000Z",
                    with_provenance(version("foo", "2.0.0")),
                ),
            ],
        );
        let picked = p.versions.get("1.0.0").unwrap();
        let result = check_no_downgrade(&p, "1.0.0", picked, &TrustCheck::default());
        assert!(
            result.is_ok(),
            "version 1.0.0 was published first; it has nothing prior to compare against"
        );
    }

    #[test]
    fn downgrade_provenance_to_none_fails() {
        let p = packument(
            "foo",
            vec![
                ("1.0.0", "2025-01-01T00:00:00.000Z", version("foo", "1.0.0")),
                (
                    "2.0.0",
                    "2025-02-01T00:00:00.000Z",
                    with_provenance(version("foo", "2.0.0")),
                ),
                ("3.0.0", "2025-03-01T00:00:00.000Z", version("foo", "3.0.0")),
            ],
        );
        let picked = p.versions.get("3.0.0").unwrap();
        let err = check_no_downgrade(&p, "3.0.0", picked, &TrustCheck::default())
            .expect_err("3.0.0 should fail: prior version had provenance, this one has none");
        match err {
            TrustCheckError::Downgrade(d) => {
                assert_eq!(d.prior_evidence, TrustEvidence::Provenance);
                assert_eq!(d.prior_version, "2.0.0");
                assert_eq!(d.current_evidence, None);
            }
            _ => panic!("expected Downgrade"),
        }
    }

    #[test]
    fn compact_history_preserves_downgrade_detection() {
        let p = packument(
            "foo",
            vec![("3.0.0", "2025-03-01T00:00:00.000Z", version("foo", "3.0.0"))],
        );
        let history = BTreeMap::from([
            (
                "2.0.0".to_string(),
                aube_registry::VersionTrustMetadata {
                    approver: None,
                    npm_user: None,
                    dist: Some(aube_registry::VersionTrustDist {
                        attestations: Some(Attestations {
                            provenance: Some(serde_json::json!({
                                "predicateType": "https://slsa.dev/provenance/v1"
                            })),
                        }),
                    }),
                },
            ),
            (
                "3.0.0".to_string(),
                aube_registry::VersionTrustMetadata {
                    approver: None,
                    npm_user: None,
                    dist: None,
                },
            ),
        ]);
        let mut p = p;
        p.time
            .insert("2.0.0".to_string(), "2025-02-01T00:00:00.000Z".to_string());
        let picked = &p.versions["3.0.0"];

        let err = check_no_downgrade_compact(&p, "3.0.0", picked, &history, &TrustCheck::default())
            .expect_err("compact prior provenance must still block a downgrade");
        let TrustCheckError::Downgrade(details) = err else {
            panic!("expected Downgrade");
        };
        assert_eq!(details.prior_version, "2.0.0");
        assert_eq!(details.prior_evidence, TrustEvidence::Provenance);
    }

    #[test]
    fn standalone_history_detects_downgrade_and_skips_picked_version() {
        let trust_meta =
            |dist: Option<aube_registry::VersionTrustDist>| aube_registry::VersionTrustMetadata {
                approver: None,
                npm_user: None,
                dist,
            };
        let provenance_dist = aube_registry::VersionTrustDist {
            attestations: Some(Attestations {
                provenance: Some(serde_json::json!({
                    "predicateType": "https://slsa.dev/provenance/v1"
                })),
            }),
        };
        // Unlike the compact map, the standalone history includes the
        // picked version itself — the ranking loop must skip it even
        // when it carries evidence.
        let history = aube_registry::PackumentTrustHistory {
            time: BTreeMap::from([
                ("2.0.0".to_string(), "2025-02-01T00:00:00.000Z".to_string()),
                ("3.0.0".to_string(), "2025-03-01T00:00:00.000Z".to_string()),
            ]),
            versions: BTreeMap::from([
                ("2.0.0".to_string(), trust_meta(Some(provenance_dist))),
                ("3.0.0".to_string(), trust_meta(None)),
            ]),
        };

        let err = check_no_downgrade_history("foo", &history, "3.0.0", &TrustCheck::default())
            .expect_err("prior provenance must block a downgrade");
        let TrustCheckError::Downgrade(details) = err else {
            panic!("expected Downgrade");
        };
        assert_eq!(details.name, "foo");
        assert_eq!(details.prior_version, "2.0.0");
        assert_eq!(details.prior_evidence, TrustEvidence::Provenance);
        assert_eq!(details.current_evidence, None);

        // Same history, but picking the version that carries the
        // evidence: no prior outranks it, so the check passes.
        check_no_downgrade_history("foo", &history, "2.0.0", &TrustCheck::default())
            .expect("strongest evidence so far must pass");
    }

    #[test]
    fn downgrade_trusted_publisher_to_provenance_fails() {
        let p = packument(
            "foo",
            vec![
                ("1.0.0", "2025-01-01T00:00:00.000Z", version("foo", "1.0.0")),
                (
                    "2.0.0",
                    "2025-02-01T00:00:00.000Z",
                    with_trusted_publisher(version("foo", "2.0.0")),
                ),
                (
                    "3.0.0",
                    "2025-03-01T00:00:00.000Z",
                    with_provenance(version("foo", "3.0.0")),
                ),
            ],
        );
        let picked = p.versions.get("3.0.0").unwrap();
        let err = check_no_downgrade(&p, "3.0.0", picked, &TrustCheck::default())
            .expect_err("trustedPublisher → provenance is a downgrade");
        match err {
            TrustCheckError::Downgrade(d) => {
                assert_eq!(d.prior_evidence, TrustEvidence::TrustedPublisher);
                assert_eq!(d.current_evidence, Some(TrustEvidence::Provenance));
            }
            _ => panic!("expected Downgrade"),
        }
    }

    #[test]
    fn downgrade_staged_publish_to_trusted_publisher_fails() {
        let p = packument(
            "foo",
            vec![
                ("1.0.0", "2025-01-01T00:00:00.000Z", version("foo", "1.0.0")),
                (
                    "2.0.0",
                    "2025-02-01T00:00:00.000Z",
                    with_staged_publish(version("foo", "2.0.0")),
                ),
                (
                    "3.0.0",
                    "2025-03-01T00:00:00.000Z",
                    with_trusted_publisher(version("foo", "3.0.0")),
                ),
            ],
        );
        let picked = p.versions.get("3.0.0").unwrap();
        let err = check_no_downgrade(&p, "3.0.0", picked, &TrustCheck::default())
            .expect_err("staged publish → trusted publisher is a downgrade");
        match err {
            TrustCheckError::Downgrade(d) => {
                assert_eq!(d.prior_evidence, TrustEvidence::StagedPublish);
                assert_eq!(d.prior_version, "2.0.0");
                assert_eq!(d.current_evidence, Some(TrustEvidence::TrustedPublisher));
            }
            _ => panic!("expected Downgrade"),
        }
    }

    #[test]
    fn staged_publish_after_trusted_publisher_passes() {
        let p = packument(
            "foo",
            vec![
                (
                    "1.0.0",
                    "2025-01-01T00:00:00.000Z",
                    with_trusted_publisher(version("foo", "1.0.0")),
                ),
                (
                    "2.0.0",
                    "2025-02-01T00:00:00.000Z",
                    with_staged_publish(version("foo", "2.0.0")),
                ),
            ],
        );
        let picked = p.versions.get("2.0.0").unwrap();
        let result = check_no_downgrade(&p, "2.0.0", picked, &TrustCheck::default());
        assert!(result.is_ok());
    }

    #[test]
    fn same_trust_level_passes() {
        let p = packument(
            "foo",
            vec![
                (
                    "2.0.0",
                    "2025-02-01T00:00:00.000Z",
                    with_trusted_publisher(version("foo", "2.0.0")),
                ),
                (
                    "3.0.0",
                    "2025-03-01T00:00:00.000Z",
                    with_trusted_publisher(version("foo", "3.0.0")),
                ),
            ],
        );
        let picked = p.versions.get("3.0.0").unwrap();
        let result = check_no_downgrade(&p, "3.0.0", picked, &TrustCheck::default());
        assert!(result.is_ok());
    }

    #[test]
    fn prior_prerelease_ignored_when_picking_stable() {
        let p = packument(
            "foo",
            vec![
                ("1.0.0", "2025-01-01T00:00:00.000Z", version("foo", "1.0.0")),
                (
                    "2.0.0-0",
                    "2025-02-01T00:00:00.000Z",
                    with_provenance(version("foo", "2.0.0-0")),
                ),
                ("3.0.0", "2025-03-01T00:00:00.000Z", version("foo", "3.0.0")),
            ],
        );
        let picked = p.versions.get("3.0.0").unwrap();
        let result = check_no_downgrade(&p, "3.0.0", picked, &TrustCheck::default());
        assert!(
            result.is_ok(),
            "trusted prerelease shouldn't block a stable that omits attestation"
        );
    }

    #[test]
    fn prior_prerelease_counts_when_picking_prerelease() {
        let p = packument(
            "foo",
            vec![
                (
                    "2.0.0-0",
                    "2025-02-01T00:00:00.000Z",
                    with_provenance(version("foo", "2.0.0-0")),
                ),
                (
                    "3.0.0-0",
                    "2025-03-01T00:00:00.000Z",
                    version("foo", "3.0.0-0"),
                ),
            ],
        );
        let picked = p.versions.get("3.0.0-0").unwrap();
        let result = check_no_downgrade(&p, "3.0.0-0", picked, &TrustCheck::default());
        assert!(
            result.is_err(),
            "prerelease pick should compare against prior prereleases"
        );
    }

    /// Registries that don't publish `time` at all (Verdaccio without
    /// the `--store-info` middleware, private mirrors that strip it,
    /// old registry forks) must not break every install. Verified by
    /// constructing a packument with versions but no `time` map.
    #[test]
    fn empty_time_map_skips_check() {
        let p = Packument {
            name: "foo".to_string(),
            modified: None,
            versions: {
                let mut m = BTreeMap::new();
                m.insert(
                    "1.0.0".to_string(),
                    with_provenance(version("foo", "1.0.0")),
                );
                m.insert("2.0.0".to_string(), version("foo", "2.0.0"));
                m
            },
            dist_tags: BTreeMap::new(),
            time: BTreeMap::new(), // Empty — registry doesn't ship time at all.
        };
        let picked = p.versions.get("2.0.0").unwrap();
        // Would normally be a downgrade (2.0.0 lost provenance), but
        // without `time` we can't establish chronology and degrade safely.
        let result = check_no_downgrade(&p, "2.0.0", picked, &TrustCheck::default());
        assert!(result.is_ok(), "empty time map should skip the check");
    }

    #[test]
    fn missing_time_for_picked_version_errors() {
        let mut p = packument(
            "foo",
            vec![
                (
                    "1.0.0",
                    "2025-01-01T00:00:00.000Z",
                    with_provenance(version("foo", "1.0.0")),
                ),
                ("2.0.0", "2025-02-01T00:00:00.000Z", version("foo", "2.0.0")),
            ],
        );
        // Drop the time entry for 2.0.0.
        p.time.remove("2.0.0");
        let picked = p.versions.get("2.0.0").unwrap();
        let err = check_no_downgrade(&p, "2.0.0", picked, &TrustCheck::default())
            .expect_err("missing time should error");
        assert!(matches!(err, TrustCheckError::MissingTime(_)));
    }

    #[test]
    fn exclude_name_at_version_bypasses_missing_time() {
        // No time field anywhere — would normally error.
        let p = Packument {
            name: "baz".to_string(),
            modified: None,
            versions: {
                let mut m = BTreeMap::new();
                m.insert("1.0.0".to_string(), version("baz", "1.0.0"));
                m
            },
            dist_tags: BTreeMap::new(),
            time: BTreeMap::new(),
        };
        let picked = p.versions.get("1.0.0").unwrap();
        let exclude = TrustExcludeRules::parse(["baz@1.0.0"]).unwrap();
        let result = check_no_downgrade(&p, "1.0.0", picked, &excluding(exclude));
        assert!(result.is_ok(), "excluded version must skip the time lookup");
    }

    #[test]
    fn exclude_name_only_bypasses_missing_time() {
        let p = Packument {
            name: "qux".to_string(),
            modified: None,
            versions: {
                let mut m = BTreeMap::new();
                m.insert("2.0.0".to_string(), version("qux", "2.0.0"));
                m
            },
            dist_tags: BTreeMap::new(),
            time: BTreeMap::new(),
        };
        let picked = p.versions.get("2.0.0").unwrap();
        let exclude = TrustExcludeRules::parse(["qux"]).unwrap();
        let result = check_no_downgrade(&p, "2.0.0", picked, &excluding(exclude));
        assert!(result.is_ok());
    }

    #[test]
    fn exclude_blocks_downgrade_failure() {
        let p = packument(
            "foo",
            vec![
                (
                    "2.0.0",
                    "2025-02-01T00:00:00.000Z",
                    with_provenance(version("foo", "2.0.0")),
                ),
                ("3.0.0", "2025-03-01T00:00:00.000Z", version("foo", "3.0.0")),
            ],
        );
        let picked = p.versions.get("3.0.0").unwrap();
        let exclude = TrustExcludeRules::parse(["foo@3.0.0"]).unwrap();
        let result = check_no_downgrade(&p, "3.0.0", picked, &excluding(exclude));
        assert!(result.is_ok(), "exclude should bypass the downgrade");
    }

    #[test]
    fn ignore_after_skips_old_versions() {
        let p = packument(
            "foo",
            vec![
                (
                    "2.0.0",
                    "2025-02-01T00:00:00.000Z",
                    with_provenance(version("foo", "2.0.0")),
                ),
                ("3.0.0", "2025-03-01T00:00:00.000Z", version("foo", "3.0.0")),
            ],
        );
        let picked = p.versions.get("3.0.0").unwrap();
        // 1 minute cutoff — both versions are way older, should skip.
        let result = check_no_downgrade(&p, "3.0.0", picked, &checked_for(1));
        assert!(result.is_ok());
    }

    /// A registry-shaped ISO-8601 timestamp `days` before now. Window tests
    /// must be relative to the wall-clock they run under, not fixed dates, so
    /// they stay correct at any point in time.
    fn iso_days_ago(days: u64) -> String {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("system clock before unix epoch")
            .as_secs();
        crate::types::format_iso8601_utc(now.saturating_sub(days * 86_400))
    }

    // nub's default `trustPolicyIgnoreAfter` (14 days, in minutes). The two
    // tests below pin the security contract of that default: aged → exempt,
    // fresh → still caught.
    const NUB_IGNORE_AFTER_MIN: u64 = 14 * 24 * 60;

    /// The 14-day window exempts an *aged* legitimate backport — the #270
    /// shape. An old-major maintenance release (`tailwind-merge@2.6.1`, no
    /// evidence) is published later in wall-clock than a newer major that
    /// adopted trusted publishing (`3.4.0`), so the date-ordered scan finds the
    /// stronger prior evidence and would fail. Aged well past the window, the
    /// pick clears the check instead.
    #[test]
    fn ignore_after_14d_exempts_aged_backport() {
        let prior_time = iso_days_ago(210);
        let picked_time = iso_days_ago(150);
        let p = packument(
            "tailwind-merge",
            vec![
                (
                    "3.4.0",
                    &prior_time,
                    with_trusted_publisher(version("tailwind-merge", "3.4.0")),
                ),
                ("2.6.1", &picked_time, version("tailwind-merge", "2.6.1")),
            ],
        );
        let picked = p.versions.get("2.6.1").unwrap();
        let result = check_no_downgrade(&p, "2.6.1", picked, &checked_for(NUB_IGNORE_AFTER_MIN));
        assert!(
            result.is_ok(),
            "a backport aged past the 14-day window must not trip the downgrade check"
        );
    }

    /// The window must NOT hide a *fresh* downgrade — the load-bearing security
    /// property. A version published inside the window with weaker evidence
    /// than a stronger earlier-published sibling is still a downgrade (the
    /// stolen-token-into-an-old-line attack shape), and must still fail. A
    /// regression here means the 14-day default opened the exact hole the
    /// analysis behind #270 warned about.
    #[test]
    fn ignore_after_14d_still_catches_fresh_downgrade() {
        let prior_time = iso_days_ago(2);
        let picked_time = iso_days_ago(1);
        let p = packument(
            "foo",
            vec![
                (
                    "2.0.0",
                    &prior_time,
                    with_trusted_publisher(version("foo", "2.0.0")),
                ),
                ("2.0.1", &picked_time, version("foo", "2.0.1")),
            ],
        );
        let picked = p.versions.get("2.0.1").unwrap();
        let err = check_no_downgrade(&p, "2.0.1", picked, &checked_for(NUB_IGNORE_AFTER_MIN))
            .expect_err("a fresh weak-evidence publish inside the window must still fail");
        match err {
            TrustCheckError::Downgrade(d) => {
                assert_eq!(d.prior_evidence, TrustEvidence::TrustedPublisher);
                assert_eq!(d.prior_version, "2.0.0");
                assert_eq!(d.current_evidence, None);
            }
            _ => panic!("expected Downgrade"),
        }
    }

    // ---------- TrustExcludeRules parsing ----------

    #[test]
    fn exclude_parses_name_only() {
        let r = TrustExcludeRules::parse(["foo"]).unwrap();
        assert!(r.matches("foo", &node_semver::Version::parse("1.0.0").unwrap()));
        assert!(r.matches("foo", &node_semver::Version::parse("99.0.0").unwrap()));
        assert!(!r.matches("bar", &node_semver::Version::parse("1.0.0").unwrap()));
    }

    #[test]
    fn default_excludes_known_provenance_churn_packages() {
        let r = TrustExcludeRules::default();
        // Every entry parses into exactly one rule — a malformed default
        // would otherwise silently drop protection or panic at first use.
        assert_eq!(r.len(), DEFAULT_TRUST_POLICY_EXCLUDES.len());
        for package in DEFAULT_TRUST_POLICY_EXCLUDES {
            let (name, versions) = split_name_and_versions(package);
            // Bare-name entries exempt every version. Version-scoped entries
            // deliberately do not, so they get their own targeted tests.
            if versions.is_some() {
                continue;
            }
            assert!(
                r.matches(name, &node_semver::Version::parse("1.0.0").unwrap()),
                "{name} should be globally excluded"
            );
        }
        assert!(!r.matches("left-pad", &node_semver::Version::parse("1.0.0").unwrap()));
    }

    #[test]
    fn default_excludes_scoped_octokit_endpoint_backport() {
        // Regression: @octokit backports fixes to older major lines without
        // provenance, so a legitimate older release (e.g. 9.0.6) published
        // after an attested newer major (10.1.0) tripped no-downgrade. The
        // scoped name must match every version, and the leading `@` must not
        // be misparsed as a version separator.
        let r = TrustExcludeRules::default();
        assert!(r.matches(
            "@octokit/endpoint",
            &node_semver::Version::parse("9.0.6").unwrap()
        ));
        assert!(r.matches(
            "@octokit/endpoint",
            &node_semver::Version::parse("10.1.0").unwrap()
        ));
        assert!(!r.matches(
            "@octokit/core",
            &node_semver::Version::parse("9.0.6").unwrap()
        ));
    }

    #[test]
    fn default_excludes_scoped_hono_node_server_backport() {
        // Regression: 1.19.15 was published without provenance after the
        // attested 2.0.10 release. Trusted publishing resumed with 1.19.17,
        // so the default must not disable protection for future releases.
        let r = TrustExcludeRules::default();
        assert!(r.matches(
            "@hono/node-server",
            &node_semver::Version::parse("1.19.15").unwrap()
        ));
        assert!(!r.matches(
            "@hono/node-server",
            &node_semver::Version::parse("1.19.17").unwrap()
        ));
        assert!(!r.matches(
            "@hono/node-server",
            &node_semver::Version::parse("2.0.10").unwrap()
        ));
        assert!(!r.matches("hono", &node_semver::Version::parse("1.19.15").unwrap()));
    }

    #[test]
    fn exclude_parses_name_at_version() {
        let r = TrustExcludeRules::parse(["foo@1.0.0"]).unwrap();
        assert!(r.matches("foo", &node_semver::Version::parse("1.0.0").unwrap()));
        assert!(!r.matches("foo", &node_semver::Version::parse("1.0.1").unwrap()));
    }

    #[test]
    fn exclude_parses_version_union() {
        let r = TrustExcludeRules::parse(["foo@1.0.0 || 2.0.0 || 3.0.0"]).unwrap();
        assert!(r.matches("foo", &node_semver::Version::parse("1.0.0").unwrap()));
        assert!(r.matches("foo", &node_semver::Version::parse("2.0.0").unwrap()));
        assert!(r.matches("foo", &node_semver::Version::parse("3.0.0").unwrap()));
        assert!(!r.matches("foo", &node_semver::Version::parse("4.0.0").unwrap()));
    }

    #[test]
    fn exclude_parses_scoped_name() {
        let r = TrustExcludeRules::parse(["@babel/core@7.20.0"]).unwrap();
        assert!(r.matches(
            "@babel/core",
            &node_semver::Version::parse("7.20.0").unwrap()
        ));
        assert!(!r.matches(
            "@babel/core",
            &node_semver::Version::parse("7.20.1").unwrap()
        ));
    }

    #[test]
    fn exclude_parses_scoped_name_only() {
        let r = TrustExcludeRules::parse(["@babel/core"]).unwrap();
        assert!(r.matches(
            "@babel/core",
            &node_semver::Version::parse("9.9.9").unwrap()
        ));
    }

    #[test]
    fn exclude_parses_glob() {
        let r = TrustExcludeRules::parse(["is-*"]).unwrap();
        assert!(r.matches("is-odd", &node_semver::Version::parse("1.0.0").unwrap()));
        assert!(r.matches("is-even", &node_semver::Version::parse("1.0.0").unwrap()));
        assert!(!r.matches("lodash", &node_semver::Version::parse("1.0.0").unwrap()));
    }

    #[test]
    fn exclude_parses_star_matches_all() {
        let r = TrustExcludeRules::parse(["*"]).unwrap();
        assert!(r.matches("anything", &node_semver::Version::parse("0.0.1").unwrap()));
    }

    #[test]
    fn exclude_parses_version_ranges() {
        let r = TrustExcludeRules::parse(["foo@^1.0.0 || ~2.1.0 || >=3.0.0 <4.0.0"]).unwrap();
        assert!(r.matches("foo", &node_semver::Version::parse("1.2.3").unwrap()));
        assert!(r.matches("foo", &node_semver::Version::parse("2.1.9").unwrap()));
        assert!(r.matches("foo", &node_semver::Version::parse("3.5.0").unwrap()));
        assert!(!r.matches("foo", &node_semver::Version::parse("2.2.0").unwrap()));
        assert!(!r.matches("foo", &node_semver::Version::parse("4.0.0").unwrap()));
    }

    #[test]
    fn exclude_rejects_invalid_version_ranges() {
        let err = TrustExcludeRules::parse(["foo@definitely-not-a-range"]).expect_err("bad range");
        assert!(matches!(
            err,
            TrustExcludeParseError::InvalidVersionUnion { .. }
        ));
    }

    #[test]
    fn exclude_rejects_glob_with_version() {
        let err = TrustExcludeRules::parse(["is-*@1.0.0"]).expect_err("glob+version");
        assert!(matches!(
            err,
            TrustExcludeParseError::NameGlobWithVersions { .. }
        ));
    }

    #[test]
    fn parse_lossy_keeps_valid_drops_invalid() {
        let (rules, errors) = TrustExcludeRules::parse_lossy([
            "good",
            "bad@definitely-not-a-range",
            "@scope/also-good@1.0.0",
            "is-*@nope",
        ]);
        // Two valid rules survive; two invalid surface as separate errors.
        assert!(rules.matches("good", &node_semver::Version::parse("1.0.0").unwrap()));
        assert!(rules.matches(
            "@scope/also-good",
            &node_semver::Version::parse("1.0.0").unwrap()
        ));
        assert_eq!(errors.len(), 2, "two malformed entries reported");
    }

    #[test]
    fn exclude_skips_empty_patterns() {
        // npm config arrays sometimes include empty entries; ignore them.
        let r = TrustExcludeRules::parse(["", "foo", ""]).unwrap();
        assert!(r.matches("foo", &node_semver::Version::parse("1.0.0").unwrap()));
    }

    // ── backtracking past a refused pick ────────────────────────────

    /// No exemptions and no ignore-window, so every candidate faces the full
    /// chronological scan. The empty policy matters: `TrustExcludeRules::default`
    /// seeds 40-odd real package names.
    fn repick<'a>(
        packument: &'a Packument,
        range: &str,
        rejected: &str,
        cutoff: Option<&str>,
    ) -> Option<&'a VersionMetadata> {
        repick_past_downgrade(
            packument,
            &packument.name,
            range,
            rejected,
            false,
            cutoff,
            None,
            UndatedVersions::Refused,
            &excluding(TrustExcludeRules::empty()),
            &std::collections::BTreeMap::new(),
            |_, _| false,
        )
    }

    /// The `fastq` shape: two attested releases, one hand-published on top of
    /// them, and the range's head refused. The install must land on the newest
    /// release that still carries its evidence rather than abort.
    #[test]
    fn repick_walks_down_to_the_newest_still_trusted_version() {
        let p = packument(
            "fastq",
            vec![
                (
                    "1.20.0",
                    "2025-12-23T07:49:07.472Z",
                    with_trusted_publisher(version("fastq", "1.20.0")),
                ),
                (
                    "1.20.1",
                    "2025-12-23T07:58:58.958Z",
                    with_trusted_publisher(version("fastq", "1.20.1")),
                ),
                (
                    "1.20.2",
                    "2026-08-28T00:52:38.498Z",
                    version("fastq", "1.20.2"),
                ),
            ],
        );
        assert!(
            check_no_downgrade(
                &p,
                "1.20.2",
                p.versions.get("1.20.2").unwrap(),
                &excluding(TrustExcludeRules::empty()),
            )
            .is_err()
        );
        let picked = repick(&p, "^1.20.0", "1.20.2", None).expect("1.20.1 satisfies and is signed");
        assert_eq!(picked.version, "1.20.1");
    }

    /// Measured on npm 11.20 and 12.2, with a list split at its commas.
    #[test]
    fn npms_patterns_exempt_the_names_they_match_in_npm() {
        for (list, exempt) in [
            ("tool", &["tool"][..]),
            ("tool,leaf", &["tool", "leaf"]),
            ("*", &["tool", "leaf"]),
            ("@acme/*", &["@acme/lib"]),
            ("t?ol", &["tool"]),
            ("!leaf", &[]),
            ("{tool,x}", &[]),
            ("+(tool)", &[]),
            ("tool@1.2.0", &[]),
        ] {
            let mut rules = TrustExcludeRules::default();
            rules.add_npm_patterns(list.split(','));
            let version = node_semver::Version::parse("1.2.0").unwrap();
            let names = ["tool", "leaf", "@acme/lib"];
            let found = names
                .into_iter()
                .filter(|name| rules.matches(name, &version));
            assert_eq!(Vec::from_iter(found), exempt, "{list}");
        }
    }

    /// A tag moves to an older version of its major, or to a prerelease below it. Only
    /// `latest` moves on to a lower major.
    #[test]
    fn repick_moves_a_refused_tag() {
        let release = |v: &str, day: u8, is_trusted: bool| {
            let published = match is_trusted {
                true => with_trusted_publisher(version("foo", v)),
                false => version("foo", v),
            };
            (
                v.to_string(),
                format!("2025-01-{day:02}T00:00:00.000Z"),
                published,
            )
        };
        let releases = [
            release("1.0.0", 1, true),
            release("1.1.0", 2, true),
            release("1.2.0", 3, false),
            release("2.0.0-beta.1", 4, true),
            release("2.0.0-beta.2", 5, false),
            release("3.0.0", 6, false),
        ];
        let versions = releases
            .iter()
            .map(|(v, at, meta)| (&**v, &**at, meta.clone()));
        let mut p = packument("foo", versions.collect());
        for (tag, named, moved) in [
            ("next", "1.2.0", Some("1.1.0")),
            ("next", "2.0.0-beta.2", Some("2.0.0-beta.1")),
            ("next", "3.0.0", None),
            ("latest", "1.2.0", Some("1.1.0")),
            ("latest", "2.0.0-beta.2", Some("2.0.0-beta.1")),
            ("latest", "3.0.0", Some("1.1.0")),
        ] {
            p.dist_tags.insert(tag.to_string(), named.to_string());
            let picked = repick(&p, tag, named, None);
            let picked = picked.map(|meta| &*meta.version);
            assert_eq!(picked, moved, "{tag} at {named}");
        }
    }

    /// The gate is not weakened: when the range admits nothing that clears the
    /// trust check, the caller still gets its refusal. `>=1.1.0` cannot reach
    /// the attested 1.0.0 below it.
    #[test]
    fn repick_gives_up_when_no_satisfying_version_keeps_its_evidence() {
        let p = packument(
            "foo",
            vec![
                (
                    "1.0.0",
                    "2025-01-01T00:00:00.000Z",
                    with_trusted_publisher(version("foo", "1.0.0")),
                ),
                ("1.1.0", "2025-02-01T00:00:00.000Z", version("foo", "1.1.0")),
                ("1.2.0", "2025-03-01T00:00:00.000Z", version("foo", "1.2.0")),
            ],
        );
        assert!(repick(&p, ">=1.1.0", "1.2.0", None).is_none());
    }

    /// Bounded at the refused version. 1.3.0 satisfies the range and is signed,
    /// but it sits ABOVE the pick — reaching it would hand back a release the
    /// publisher has already moved `dist-tags.latest` off.
    #[test]
    fn repick_never_climbs_above_the_refused_version() {
        let mut p = packument(
            "foo",
            vec![
                (
                    "1.0.0",
                    "2025-01-01T00:00:00.000Z",
                    with_trusted_publisher(version("foo", "1.0.0")),
                ),
                (
                    "1.1.0",
                    "2025-02-01T00:00:00.000Z",
                    with_trusted_publisher(version("foo", "1.1.0")),
                ),
                ("1.2.0", "2025-03-01T00:00:00.000Z", version("foo", "1.2.0")),
                (
                    "1.3.0",
                    "2025-04-01T00:00:00.000Z",
                    with_trusted_publisher(version("foo", "1.3.0")),
                ),
            ],
        );
        p.dist_tags
            .insert("latest".to_string(), "1.2.0".to_string());
        let picked = repick(&p, "^1.0.0", "1.2.0", None).expect("1.1.0 is reachable");
        assert_eq!(picked.version, "1.1.0");

        // `resolution-mode=time-based` takes the FLOOR of the range, so its
        // backtrack runs the other way and 1.3.0 is what comes into reach. The
        // bound is "away from the refusal", not "downward".
        let picked = repick_past_downgrade(
            &p,
            &p.name,
            "^1.0.0",
            "1.2.0",
            true,
            None,
            None,
            UndatedVersions::Refused,
            &excluding(TrustExcludeRules::empty()),
            &std::collections::BTreeMap::new(),
            |_, _| false,
        )
        .expect("1.3.0 is reachable upward");
        assert_eq!(picked.version, "1.3.0");
    }

    /// The age gate still binds inside the backtrack: a signed release that is
    /// too new is no more installable here than it was at the original pick.
    #[test]
    fn repick_still_honors_the_age_cutoff() {
        let p = packument(
            "foo",
            vec![
                (
                    "1.0.0",
                    "2025-01-01T00:00:00.000Z",
                    with_trusted_publisher(version("foo", "1.0.0")),
                ),
                (
                    "1.1.0",
                    "2026-08-28T00:00:00.000Z",
                    with_trusted_publisher(version("foo", "1.1.0")),
                ),
                ("1.2.0", "2026-08-29T00:00:00.000Z", version("foo", "1.2.0")),
            ],
        );
        let picked = repick(&p, "^1.0.0", "1.2.0", Some("2026-01-01T00:00:00.000Z"))
            .expect("1.0.0 clears both gates");
        assert_eq!(picked.version, "1.0.0");
    }
}
