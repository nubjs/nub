use crate::UndatedVersions;
use aube_registry::Packument;
use aube_util::TagStandIn;
pub(crate) use aube_util::pkg::strip_alias_prefix;
use aube_util::pkg::{NpmSpec, parse_npm_spec};
use std::borrow::Cow;

/// Outcome of [`pick_version`]. Distinguishes "nothing in the range
/// at all" from "the cutoff filtered every otherwise-satisfying
/// version" so the caller can surface a meaningful strict-mode error
/// instead of pretending the range itself was wrong.
#[derive(Debug)]
pub enum PickResult<'a> {
    Found(&'a aube_registry::VersionMetadata),
    NoMatch,
    /// Strict mode (or any caller treating the cutoff as a hard wall):
    /// at least one version satisfied the range, but all of them were
    /// filtered out by the cutoff.
    AgeGated(AgeGateCause),
}

/// Why every satisfying version failed the cutoff. The two cases are the
/// same refusal for opposite reasons and have disjoint remedies — one is
/// fixed by waiting or widening the window, the other by getting publish
/// times out of the registry — so the caller reports them under separate
/// error codes rather than one "blocked by age gate".
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AgeGateCause {
    /// At least one candidate carried a publish time later than the cutoff.
    TooNew,
    /// No candidate's age could be established at all (#581): the packument
    /// dated none of them, and its `modified` timestamp did not vouch for
    /// the document either.
    Undeterminable,
}

/// A version's standing against the cutoff that applies to it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AgeVerdict {
    Clears,
    TooNew,
    Undeterminable,
}

#[cfg(test)]
impl<'a> PickResult<'a> {
    pub(crate) fn unwrap(self) -> &'a aube_registry::VersionMetadata {
        match self {
            PickResult::Found(m) => m,
            other => panic!("expected PickResult::Found, got {other:?}"),
        }
    }
}

/// Single-package version pick for `aube add`'s manifest step, honoring
/// `minimumReleaseAge` with the same dist-tag preference, exemption, and
/// strict/lenient fallback semantics [`pick_version`] applies inside full
/// resolution. Without it, `add` writes the freshly published version into
/// the manifest as a pinned spec, which the resolver's lenient fallback then
/// honors — bypassing the very gate `minimumReleaseAge` exists to provide.
///
/// `registry_name` keys the `minimumReleaseAgeExclude` match: the real
/// registry identity, not a user-facing alias. Pass `None` for
/// `minimum_release_age` to get today's ungated pick (dist-tag preference,
/// then highest satisfying).
///
/// A gated dist-tag is steered to an older version by [`pick_version`] itself,
/// so `add`, `dlx` and full resolution get that behavior from one place.
pub fn pick_version_for_add<'a>(
    packument: &'a Packument,
    registry_name: &str,
    range: &str,
    minimum_release_age: Option<&crate::MinimumReleaseAge>,
) -> PickResult<'a> {
    pick_direct_version(
        packument,
        registry_name,
        range,
        minimum_release_age,
        None,
        false,
    )
}

/// [`pick_version_for_add`] as a resolve picks for a dependency of the project:
/// the `locked` version stays when the range admits it, and `lowest` is for the
/// resolution modes that take the lowest version.
pub fn pick_direct_version<'a>(
    packument: &'a Packument,
    registry_name: &str,
    range: &str,
    minimum_release_age: Option<&crate::MinimumReleaseAge>,
    locked: Option<&str>,
    lowest: bool,
) -> PickResult<'a> {
    let cutoff = minimum_release_age.and_then(|m| m.cutoff());
    let range = registry_alias_range(range);
    let strict = minimum_release_age.is_some_and(|m| m.strict);
    let undated = minimum_release_age.map_or_else(UndatedVersions::default, |age| age.undated());
    let is_age_exempt = |ver: &str, parsed: Option<&node_semver::Version>| {
        minimum_release_age.is_some_and(|age| age.exempts(registry_name, ver, parsed))
    };
    pick_version(
        packument,
        range,
        locked.as_slice(),
        lowest,
        cutoff.as_deref(),
        None,
        strict,
        undated,
        is_age_exempt,
    )
}

/// Return the version tail from an `npm:` alias spec. Resolution preprocesses
/// this protocol before picking; report-only callers use this entry point
/// directly, so normalize it here as well.
fn registry_alias_range(range: &str) -> &str {
    match parse_npm_spec(range) {
        Some(NpmSpec::Alias { range, .. }) => range.unwrap_or("latest"),
        Some(NpmSpec::Range(range)) => range,
        None => range,
    }
}

/// The publish times of a packument, by the rule for the ones it leaves out.
///
/// A known time is always compared. When one is missing, the packument's `modified`
/// timestamp is tried first as an UPPER BOUND on every version's publish time:
/// `modified <= cutoff` proves the whole document predates the wall, so every version in
/// it is mature. That is what keeps abbreviated (corgi) metadata usable without a
/// full-packument fetch for the dormant majority of a dependency tree. When even that
/// cannot settle it, the age is UNDETERMINABLE and [`UndatedVersions`] decides.
///
/// A hole in an otherwise-populated `time` map is no evidence of maturity, so `modified`
/// doesn't vouch for that version, except where the whole map counts for nothing.
#[derive(Clone, Copy)]
pub(crate) struct PublishTimes<'a> {
    packument: &'a Packument,
    /// Whether `time` counts.
    is_dated: bool,
    undated: UndatedVersions,
}

impl<'a> PublishTimes<'a> {
    pub(crate) fn read(packument: &'a Packument, undated: UndatedVersions) -> Self {
        Self {
            packument,
            is_dated: undated.dates(&packument.time, packument.versions.keys()),
            undated,
        }
    }

    /// How `version` stands against `cutoff`. With `None` no wall is in effect, so
    /// everything clears.
    pub(crate) fn verdict(&self, version: &str, cutoff: Option<&str>) -> AgeVerdict {
        let Some(cutoff) = cutoff else {
            return AgeVerdict::Clears;
        };
        match self.time_of(version) {
            Some(time) if time <= cutoff => AgeVerdict::Clears,
            Some(_) => AgeVerdict::TooNew,
            None if self.undated.pass() || self.modified_before(cutoff) => AgeVerdict::Clears,
            None => AgeVerdict::Undeterminable,
        }
    }

    pub(crate) fn clear(&self, version: &str, cutoff: Option<&str>) -> bool {
        self.verdict(version, cutoff) == AgeVerdict::Clears
    }

    /// Whether `version` clears `cutoff` only because an unknown age does.
    pub(crate) fn pass_unknown(&self, version: &str, cutoff: &str) -> bool {
        self.undated.pass() && self.time_of(version).is_none() && !self.modified_before(cutoff)
    }

    fn time_of(&self, version: &str) -> Option<&'a str> {
        let time = self.packument.time.get(version)?;
        self.is_dated.then_some(time)
    }

    fn modified_before(&self, cutoff: &str) -> bool {
        let modified = self.packument.modified.as_deref();
        !self.is_dated && modified.is_some_and(|modified| modified <= cutoff)
    }
}

/// Pick the best version from a packument that satisfies the given range.
///
/// `pick_lowest` flips the scan order — used by
/// `resolution-mode=time-based` for direct deps. `cutoff` filters out
/// versions whose registry publish time is later than the cutoff
/// (lexicographic compare on ISO-8601 UTC strings, which sort
/// correctly). When the packument carries no `time` entry for a version,
/// `undated` decides whether that blocks it (#581) or not. See
/// [`PublishTimes`].
///
/// `strict` controls fallback when the cutoff filters out every
/// satisfying version: with `strict=true` we return `None` and the
/// caller errors out; with `strict=false` (the pnpm default) we make a
/// second pass that ignores the cutoff and picks a `preferred` version, or
/// else the *lowest* satisfying one. The lowest-satisfying fallback is pnpm's
/// deliberate choice — the oldest version in the range is least likely to be
/// the freshly pushed compromise that triggered the filter in the first place.
///
/// `preferred` are the versions to take before any other, the first one in
/// range that clears the cutoff: the locked one, as a rule.
///
/// `is_age_exempt` lets the caller wave a specific version past the
/// cutoff — used to honor `minimumReleaseAgeExclude` (bare names, name
/// globs, and exact-version unions). It receives the candidate version
/// string plus its already-parsed form when the caller has one (every
/// hot-path call site here does, so the exemption check needn't reparse),
/// and returns `true` to treat that version as if it cleared the cutoff.
/// Pass `|_, _| false` when no exemptions apply.
///
/// `exempt_cutoff` is the time-based hard wall applied to exempt
/// versions: a version waved past the age-gate by `is_age_exempt` must
/// still clear `exempt_cutoff` (the time-based resolution cutoff). Pass
/// `None` to fully bypass the cutoff for exempt versions (no time-based
/// wall in effect).
///
/// Deprecated versions stay eligible but never win over a
/// non-deprecated one in the same range — see [`outranks`].
#[inline]
#[allow(clippy::too_many_arguments)]
pub(crate) fn pick_version<'a>(
    packument: &'a Packument,
    range_str: &str,
    preferred: &[&str],
    pick_lowest: bool,
    cutoff: Option<&str>,
    exempt_cutoff: Option<&str>,
    strict: bool,
    undated: UndatedVersions,
    is_age_exempt: impl Fn(&str, Option<&node_semver::Version>) -> bool,
) -> PickResult<'a> {
    let times = PublishTimes::read(packument, undated);

    // A version's effective cutoff: exempt versions answer to the
    // time-based wall (`exempt_cutoff`) only; everyone else answers to
    // the merged `cutoff`.
    let classify_cutoff = |ver: &str, parsed: Option<&node_semver::Version>| -> AgeVerdict {
        let effective = if is_age_exempt(ver, parsed) {
            exempt_cutoff
        } else {
            cutoff
        };
        times.verdict(ver, effective)
    };
    let passes_cutoff = |ver: &str, parsed: Option<&node_semver::Version>| -> bool {
        classify_cutoff(ver, parsed) == AgeVerdict::Clears
    };

    let is_met = || preferred.iter().any(|it| version_satisfies(it, range_str));
    let range_str = match pick_lowest || is_met() {
        true => range_str,
        false => star_as_latest(packument, range_str),
    };

    // Handle dist-tag references. If the requested range is a tag
    // name and the packument has that tag, use the tagged version
    // as the effective range. Special case `latest`: some registries
    // serve packuments where dist-tags.latest is absent (fresh
    // publish race, all versions deprecated, private mirror bug).
    // Old code then tried to parse "latest" as a semver range,
    // failed, returned NoMatch. Caller could not tell whether the
    // range was genuinely unsatisfiable or the tag was just missing.
    // npm and pnpm fall back to the highest non-prerelease version.
    // Do the same so `aube install foo` does not silently fail on a
    // packument that just happens to lack the tag.
    let range = match aube_semver::parse_range(normalize_range(range_str)) {
        Ok(r) => r,
        Err(_) => {
            // Reject protocol-prefixed ranges that survived workspace /
            // catalog / npm-alias preprocessing. An attacker can register
            // a dist-tag literally named `workspace:*` or `catalog:` on
            // a package they publish; without this gate the dist-tag
            // fallback below would resolve the protocol spec to whatever
            // version they pinned (dependency-confusion class). npm's
            // own dist-tag rules forbid colon in tag names but the
            // registry does not enforce that.
            if looks_like_protocol_range(range_str) {
                return PickResult::NoMatch;
            }
            let effective_range = if let Some(tagged_version) = packument.dist_tags.get(range_str) {
                tagged_version.clone()
            } else if range_str == "latest" {
                match highest_stable_version(packument) {
                    Some(v) => v,
                    None => return PickResult::NoMatch,
                }
            } else {
                return PickResult::NoMatch;
            };
            // A tag that clears the cutoff keeps the exact version it names, so that
            // a lockfile's lower one doesn't hold the dependency there. One that
            // doesn't is no reason to fail while an older version stands for it, nor,
            // in lenient mode, to install the release the cutoff blocks (#681).
            if cutoff.is_some()
                && !passes_cutoff(&effective_range, None)
                && let Some(meta) = tag_stand_in(
                    aube_util::engine_context().tag_stand_in,
                    packument,
                    range_str,
                    &effective_range,
                    |version, parsed| passes_cutoff(version, Some(parsed)),
                )
            {
                return PickResult::Found(meta);
            }
            match aube_semver::parse_range(normalize_range(&effective_range)) {
                Ok(r) => r,
                Err(_) => return PickResult::NoMatch,
            }
        }
    };

    let in_range = |version: &&'_ str| {
        let parsed = node_semver::Version::parse(version).ok()?;
        let meta = packument.versions.get(*version)?;
        range.satisfies_node(&parsed).then_some((parsed, meta))
    };
    let mut preferred = preferred.iter().filter_map(|it| Some((*it, in_range(it)?)));
    if let Some((_, (_, meta))) = preferred
        .clone()
        .find(|(version, (parsed, _))| passes_cutoff(version, Some(parsed)))
    {
        return PickResult::Found(meta);
    }

    // If `dist-tags.latest` satisfies the range, prefer it over the
    // strictly-highest matching version. Matches npm and pnpm: a fresh
    // `npm install foo@^1.0.0` returns the version the publisher last
    // tagged `latest`, not whatever happens to be the highest in the
    // version list (which can be a stray prerelease, hotfix on an old
    // line, or unwithdrawn experimental publish). Skipped when
    // `pick_lowest` is on (TimeBased mode wants the floor of the range,
    // not the publisher's preferred build).
    //
    // A deprecated `latest` is the pick only where the range admits nothing
    // but deprecated versions, or the project's package manager takes it anyway.
    let latest = packument.dist_tags.get("latest").filter(|latest| {
        !pick_lowest
            && node_semver::Version::parse(latest)
                .is_ok_and(|v| range.satisfies_node(&v) && passes_cutoff(latest, Some(&v)))
    });
    let latest = latest.and_then(|latest| packument.versions.get(latest));
    let takes_deprecated = aube_util::engine_context().takes_deprecated_latest;
    if let Some(meta) = latest.filter(|meta| takes_deprecated || meta.deprecated.is_none()) {
        return PickResult::Found(meta);
    }

    // Track whether *any* version satisfied the range — if so but
    // every one was rejected by the cutoff, the failure is age-gate
    // related, not a real "no match in range". A provably-too-new
    // candidate outranks an undateable one: waiting or widening the
    // window is a real remedy for the former, so the diagnostic must not
    // hide it behind the latter.
    let mut gated_cause: Option<AgeGateCause> = None;

    let mut best: Option<(node_semver::Version, &'a aube_registry::VersionMetadata)> = None;
    let mut fallback_lowest: Option<(node_semver::Version, &'a aube_registry::VersionMetadata)> =
        None;

    for (ver_str, meta) in &packument.versions {
        let Ok(v) = node_semver::Version::parse(ver_str) else {
            continue;
        };
        if !range.satisfies_node(&v) {
            continue;
        }

        // The lenient fallback drops the minimumReleaseAge gate but never
        // the time-based hard wall, so only versions that clear
        // `exempt_cutoff` are eligible (a no-op `None` when time-based
        // mode is off).
        if times.clear(ver_str, exempt_cutoff) && outranks(&v, meta, fallback_lowest.as_ref(), true)
        {
            fallback_lowest = Some((v.clone(), meta));
        }

        match classify_cutoff(ver_str, Some(&v)) {
            AgeVerdict::Clears => {
                if outranks(&v, meta, best.as_ref(), pick_lowest) {
                    best = Some((v, meta));
                }
            }
            AgeVerdict::TooNew => gated_cause = Some(AgeGateCause::TooNew),
            AgeVerdict::Undeterminable => {
                gated_cause.get_or_insert(AgeGateCause::Undeterminable);
            }
        }
    }

    if let Some((_, meta)) = best {
        let latest = latest.filter(|_| meta.deprecated.is_some());
        return PickResult::Found(latest.unwrap_or(meta));
    }

    // Strict mode (or no cutoff active): give up. Distinguish age-gate
    // failures so the caller can surface a meaningful error instead of
    // pretending the range itself was wrong. pnpm 11 has no fallback for a
    // package without times either.
    let is_refused = undated.is_off() && gated_cause == Some(AgeGateCause::Undeterminable);
    if strict || cutoff.is_none() || is_refused {
        return match gated_cause {
            Some(cause) => PickResult::AgeGated(cause),
            None => PickResult::NoMatch,
        };
    }

    // Lenient fallback: pnpm bypasses the minimumReleaseAge gate and picks a
    // preferred version, or else the *lowest* satisfying one (lowest
    // non-deprecated, per `outranks`), which already cleared the time-based
    // wall above.
    let kept = preferred.find(|(version, _)| times.clear(version, exempt_cutoff));
    if let Some((_, meta)) = kept.map(|(_, it)| it).or(fallback_lowest) {
        return PickResult::Found(meta);
    }
    // Nothing left: either the range was unsatisfiable, or the
    // time-based wall excluded every satisfying version. Report the age
    // gate in the latter case so the caller surfaces a meaningful error
    // rather than a bogus "no matching version".
    match gated_cause {
        Some(cause) => PickResult::AgeGated(cause),
        None => PickResult::NoMatch,
    }
}

/// The version `tag` stands for while the `named` one is too new.
pub(crate) fn tag_stand_in<'a>(
    rule: TagStandIn,
    packument: &'a Packument,
    tag: &str,
    named: &str,
    clears: impl Fn(&str, &node_semver::Version) -> bool,
) -> Option<&'a aube_registry::VersionMetadata> {
    let named = node_semver::Version::parse(named).ok()?;
    let latest = packument.dist_tags.get("latest");
    let candidates = packument.versions.iter().filter_map(|(raw, meta)| {
        let version = node_semver::Version::parse(raw).ok()?;
        let rank = stand_in_rank(rule, tag, &named, &version, latest == Some(raw))?;
        clears(raw, &version).then_some(((meta.deprecated.is_none(), rank, version), meta))
    });
    let (_, meta) = candidates.max_by(|(a, _), (b, _)| a.cmp(b))?;
    Some(meta)
}

/// How well `version` stands for a `tag` that names `named`. The highest version of the
/// highest rank does; `None` never does.
fn stand_in_rank(
    rule: TagStandIn,
    tag: &str,
    named: &node_semver::Version,
    version: &node_semver::Version,
    is_latest: bool,
) -> Option<u8> {
    if version >= named {
        return None;
    }
    let is_release = |version: &node_semver::Version| version.pre_release.is_empty();
    let same_kind = is_release(version) == is_release(named);
    let by_major = |prerelease_for_release| match (same_kind, version.major == named.major) {
        (true, true) => Some(2),
        (false, true) if is_release(named) && prerelease_for_release => Some(1),
        (true, false) if tag == "latest" => Some(0),
        _ => None,
    };
    match rule {
        TagStandIn::Pnpm => by_major(true),
        TagStandIn::Pnpm10 => by_major(false),
        TagStandIn::Yarn if tag != "latest" => by_major(false),
        TagStandIn::Bun => {
            let same_channel = version.pre_release.first() == named.pre_release.first();
            (same_kind && same_channel).then_some(0)
        }
        TagStandIn::Npm | TagStandIn::Yarn => {
            let core =
                |version: &node_semver::Version| (version.major, version.minor, version.patch);
            // `<=2.0.0-beta.2` admits no prerelease but those of 2.0.0.
            let admitted =
                is_release(version) || (!is_release(named) && core(version) == core(named));
            admitted.then_some(u8::from(is_latest))
        }
    }
}

/// Does the candidate `(v, meta)` beat the incumbent pick?
///
/// A non-deprecated version outranks a deprecated one whatever their
/// order; between two versions of equal deprecation status `lowest`
/// decides the direction. This is pnpm's `pickVersionByVersionRange`
/// rule — when the highest match carries a `deprecated` message it
/// re-runs the range match over the non-deprecated versions and only
/// keeps the deprecated pick when the range admits nothing else —
/// expressed as a comparison so every scan in this crate gets it from
/// one place. Real case: `codemirror@6.65.7` is an accidentally
/// mis-tagged republish of `5.65.7`, so it sorts above every genuine
/// 6.x and a plain highest-satisfying scan hands it to anyone whose
/// range reaches past `dist-tags.latest`.
///
/// pnpm applies the rule on its highest-version path only; aube applies
/// it in both directions on purpose. A deprecated floor is no safer
/// than a non-deprecated one, so `resolution-mode=time-based` has
/// nothing to gain from pinning a version the publisher withdrew.
#[inline]
pub(crate) fn outranks(
    v: &node_semver::Version,
    meta: &aube_registry::VersionMetadata,
    incumbent: Option<&(node_semver::Version, &aube_registry::VersionMetadata)>,
    lowest: bool,
) -> bool {
    let Some((cur_v, cur_meta)) = incumbent else {
        return true;
    };
    let live = meta.deprecated.is_none();
    if live != cur_meta.deprecated.is_none() {
        return live;
    }
    if lowest { v < cur_v } else { v > cur_v }
}

/// `latest` for a `*` where that names a prerelease, else `range_str`. No range admits one by
/// itself, but npm, pnpm, and Bun 1.5 give `*` whatever `latest` names. A deprecated one gives
/// way to a release, as in [`pick_version`].
pub(crate) fn star_as_latest<'r>(packument: &Packument, range_str: &'r str) -> &'r str {
    let latest = packument.dist_tags.get("latest");
    let latest = latest.and_then(|latest| packument.versions.get(latest));
    let is_taken = |it: &aube_registry::VersionMetadata| {
        node_semver::Version::parse(&it.version).is_ok_and(|it| !it.pre_release.is_empty())
            && (it.deprecated.is_none()
                || aube_util::engine_context().takes_deprecated_latest
                || highest_stable_version(packument).is_none())
    };
    match normalize_range(range_str) == "*" && latest.is_some_and(is_taken) {
        true => "latest",
        false => range_str,
    }
}

/// True when `range_str` is a dist-tag reference (`latest`, `next`, a
/// custom tag) rather than a semver range — i.e. `pick_version` would
/// resolve it through `packument.dist_tags` (or the bare-`latest`
/// highest-stable fallback) instead of parsing it as a range.
///
/// A dist-tag is a *mutable pointer* the publisher can repoint at any
/// time, so the primer's build-time snapshot of it cannot be trusted the
/// way an immutable semver-range pick can: `classify_regime` (which keys
/// freshness on the picked version's position in settled history) is the
/// right gate for a range, but it has no way to see that a dist-tag's
/// *target* moved on the registry since the binary was built. The
/// pick-site freshness gate uses this to force a live refetch for any
/// primer-seeded dist-tag pick. Mirrors the dist-tag branch in
/// `pick_version`: a protocol-shaped spec is never a tag.
#[inline]
pub(crate) fn range_resolves_via_dist_tag(packument: &Packument, range_str: &str) -> bool {
    if aube_semver::parse_range(normalize_range(range_str)).is_ok() {
        return false;
    }
    if looks_like_protocol_range(range_str) {
        return false;
    }
    packument.dist_tags.contains_key(range_str) || range_str == "latest"
}

/// Could a version the primer's age prune DROPPED be what the full
/// packument picks for `range_str`? `packument` is the sparse seed and
/// `picked_version` what `pick_version` chose from it.
///
/// The prune (`scripts/generate-primer.mjs`, `--prune-age-days`) keeps the
/// highest version of every `major.minor` line (prereleases on their own
/// line) and every dist-tag target, and drops other old versions. So a
/// dropped version lies below the highest held version of a line the
/// seed still holds, and a `^x` / `~x.y` pick, which lands on a line's
/// highest, has nothing dropped above it. A range with an explicit upper
/// bound (`<4.17.21` against lodash: 4.17.20 dropped, 4.16.6 held) can,
/// and refetches.
///
/// Conservative wherever the seed cannot prove the pick: `pick_lowest`
/// (the floor of a range is exactly what was dropped), a preferred version
/// the seed does not hold, and a deprecated pick (`outranks` prefers any
/// live version, so a dropped live one anywhere in the range beats it)
/// refetch outright, so does anything unparseable, and the gap check is
/// `Range::overlaps`, which compares bounds without npm's prerelease rule
/// (npm's `intersects` would let a named prerelease of another patch of
/// the line skip the refetch).
pub(crate) fn sparse_pick_needs_refetch(
    packument: &Packument,
    picked_version: &str,
    range_str: &str,
    pick_lowest: bool,
    preferred: &[&str],
) -> bool {
    let mut passed_over = preferred.iter().take_while(|it| **it != picked_version);
    if pick_lowest || passed_over.any(|it| !packument.versions.contains_key(*it)) {
        return true;
    }
    let Ok(picked) = node_semver::Version::parse(picked_version) else {
        return true;
    };
    // An exact pin the seed holds is the full packument's pick too.
    if node_semver::Version::parse(range_str.trim().trim_start_matches(['=', 'v']))
        .is_ok_and(|pinned| pinned == picked)
    {
        return false;
    }
    if packument
        .versions
        .get(picked_version)
        .is_some_and(|meta| meta.deprecated.is_some())
    {
        return true;
    }
    let Ok(range) = aube_semver::parse_range(normalize_range(range_str)) else {
        return true;
    };
    // Highest held version per line, keyed `(major, minor, prerelease)`.
    let mut lines: std::collections::BTreeMap<(u64, u64, bool), node_semver::Version> =
        std::collections::BTreeMap::new();
    for v in packument
        .versions
        .keys()
        .filter_map(|v| node_semver::Version::parse(v).ok())
    {
        let slot = lines
            .entry((v.major, v.minor, !v.pre_release.is_empty()))
            .or_insert_with(|| v.clone());
        if v > *slot {
            *slot = v;
        }
    }
    let picked_line = (picked.major, picked.minor, !picked.pre_release.is_empty());
    for (&(major, minor, pre), highest) in &lines {
        if *highest <= picked {
            continue;
        }
        // Where a dropped version of this line could sit above the pick.
        // `overlaps` compares bounds only, so a prerelease line is
        // consulted just when the range names a prerelease of that
        // `major.minor` — npm's rule for admitting one at all.
        let gap = if (major, minor, pre) == picked_line {
            format!(">{picked} <{highest}")
        } else if pre {
            if !range_names_prerelease_of(range_str, major, minor) {
                continue;
            }
            format!(">={major}.{minor}.0-0 <{highest}")
        } else if highest.patch == 0 {
            continue;
        } else {
            format!(">={major}.{minor}.0 <{highest}")
        };
        match aube_semver::parse_range(&gap) {
            Ok(gap) if range.overlaps(&gap) => return true,
            Ok(_) => {}
            Err(_) => return true,
        }
    }
    false
}

fn range_names_prerelease_of(range_str: &str, major: u64, minor: u64) -> bool {
    range_str
        .split(|c: char| c.is_whitespace() || c == '|')
        .map(|token| token.trim_start_matches(['<', '>', '=', '~', '^', 'v']))
        .filter_map(|token| node_semver::Version::parse(token).ok())
        .any(|v| !v.pre_release.is_empty() && v.major == major && v.minor == minor)
}

/// Walk the packument's versions and return the highest non
/// prerelease version string. Used as the `latest` tag fallback
/// when the registry response lacks `dist-tags.latest`. Some
/// private mirrors and mid-publish races drop the tag briefly
/// and returning NoMatch there would break `aube install foo` for
/// no real reason. npm and pnpm both fall back to highest stable.
#[inline]
/// True when `range_str` carries a URL-scheme-shaped prefix and so must
/// never reach the dist-tag fallback — workspace / catalog / file / link
/// / npm-alias / jsr-alias / git / http(s), but also any scheme aube
/// does not enumerate.
///
/// This is a *denylist by shape*, not an allowlist of known protocols.
/// The earlier allowlist (workspace/catalog/npm/.../gist) only blocked
/// the ~18 enumerated prefixes, so an attacker could pick a scheme aube
/// never listed (`evil:steal`, `patch:foo`), register a dist-tag of that
/// literal name on a package they control, and have the colon-scheme
/// spec resolve straight to it (dependency-confusion). npm forbids colons
/// in dist-tag names — and npm / pnpm / bun all reject a colon-scheme
/// spec rather than treating it as a tag — so a colon-after-a-scheme is
/// unambiguously a protocol selector, never a registry tag. We match the
/// RFC-3986 scheme grammar `ALPHA *( ALPHA / DIGIT / "+" / "-" / "." )`
/// followed by `:`. A bare dist-tag (`latest`, `next`, `beta-1`) has no
/// colon and so is never blocked; this strengthens the existing guard
/// without rejecting anything that legitimately resolved before.
fn looks_like_protocol_range(range_str: &str) -> bool {
    let Some(idx) = range_str.find(':') else {
        return false;
    };
    let scheme = &range_str[..idx];
    let mut chars = scheme.chars();
    // Scheme must start with a letter, then letters/digits/`+`/`-`/`.`.
    matches!(chars.next(), Some(c) if c.is_ascii_alphabetic())
        && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
}

/// Freshness regime of a picked version *relative to the rest of the
/// packument we can see*. Used by the primer pick-site gate to decide
/// whether an offline (primer-seeded) pick is safe to serve without a
/// freshness refetch.
///
/// The intuition: a pick is "frozen" when newer releases already exist
/// past it, so the registry can never produce a *newer* satisfying
/// answer than what we already hold — the slice we picked from is
/// immutable history and a refetch would change nothing. A pick is
/// "current/live" when nothing newer exists past it, so the registry
/// *could* have published a newer version since the primer was built
/// and a stale offline pick would silently miss it.
///
/// `HardFrozen` (a higher minor exists in the same major) is the
/// strongest signal — the user's caret range almost certainly would
/// have moved to that higher minor were it reachable, so the fact that
/// we picked below it means the range is pinned to an older line whose
/// history is settled. `SoftFrozen` (only a higher *major* exists) is
/// weaker: the next publish on the picked major line is still possible,
/// but the existence of a whole newer major strongly implies the
/// picked line is in maintenance, not active churn.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Regime {
    /// A higher minor (or patch within a higher minor) exists in the
    /// same major as the pick. History below it is settled.
    HardFrozen,
    /// No higher minor in the pick's major, but a higher major exists.
    /// The picked line is plausibly in maintenance.
    SoftFrozen,
    /// The pick is at (or above) the visible frontier — nothing newer
    /// exists in the packument we hold. A newer publish could exist
    /// upstream that the offline seed can't see.
    Current,
}

/// Classify the freshness regime of `picked_version` against the
/// other versions present in `packument`. Pure + total: an unparseable
/// pick, or one with no comparable peers, is treated as `Current`
/// (the conservative/posture-preserving default — never assume frozen
/// when we can't prove it).
///
/// Only *stable* (non-prerelease) versions are considered when scanning
/// for "something higher exists", to match the way ranges resolve in
/// practice — a dangling `2.0.0-rc.1` shouldn't make a `1.x` pick look
/// frozen, nor should it count as a higher major over a stable `1.x`.
#[inline]
pub(crate) fn classify_regime(packument: &Packument, picked_version: &str) -> Regime {
    let Ok(picked) = node_semver::Version::parse(picked_version) else {
        return Regime::Current;
    };
    let mut higher_minor_same_major = false;
    let mut higher_major = false;
    for ver_str in packument.versions.keys() {
        let Ok(v) = node_semver::Version::parse(ver_str) else {
            continue;
        };
        // Ignore prereleases — they don't gate a stable pick's regime.
        if !v.pre_release.is_empty() {
            continue;
        }
        if v <= picked {
            continue;
        }
        if v.major == picked.major {
            // Strictly newer within the same major (higher minor, or a
            // higher patch on a higher minor): hard-frozen evidence.
            higher_minor_same_major = true;
        } else if v.major > picked.major {
            higher_major = true;
        }
    }
    if higher_minor_same_major {
        Regime::HardFrozen
    } else if higher_major {
        Regime::SoftFrozen
    } else {
        Regime::Current
    }
}

#[inline]
pub(crate) fn highest_stable_version(packument: &Packument) -> Option<String> {
    let mut best: Option<(node_semver::Version, String)> = None;
    for key in packument.versions.keys() {
        let Ok(v) = node_semver::Version::parse(key) else {
            continue;
        };
        // Skip prereleases so we match npm semantics. Registry
        // with only prereleases returns None and caller gets
        // NoMatch, same as before.
        if !v.pre_release.is_empty() {
            continue;
        }
        match &best {
            None => best = Some((v, key.clone())),
            Some((cur, _)) if v > *cur => best = Some((v, key.clone())),
            _ => {}
        }
    }
    best.map(|(_, k)| k)
}

#[inline]
pub(crate) fn version_satisfies(version: &str, range_str: &str) -> bool {
    with_cached_version(version, |v| {
        let Some(v) = v else { return false };
        with_cached_range(normalize_range(range_str), |r| match r {
            Some(r) => r.satisfies_node(v),
            None => false,
        })
    })
}

/// Whether the registry's `version` is newer than `member`, a workspace
/// member's. A member whose version is no semver never outranks it, as in pnpm.
pub fn is_newer(version: &str, member: &str) -> bool {
    match (
        node_semver::Version::parse(version),
        node_semver::Version::parse(member),
    ) {
        (Ok(version), Ok(member)) => version > member,
        _ => true,
    }
}

/// Whether `range_str` parses as a semver range at all.
///
/// Distinct from [`version_satisfies`], which folds "does not parse"
/// and "parses but does not match" into one `false`. Callers that must
/// tell a RANGE from some other kind of tail — a `workspace:` locator
/// naming a member directory, say — need the two apart. Shares the
/// parse cache, so asking is as cheap as matching.
#[inline]
pub(crate) fn is_semver_range(range_str: &str) -> bool {
    with_cached_range(normalize_range(range_str), |r| r.is_some())
}

/// Whether some version is in both ranges.
pub(crate) fn ranges_intersect(a: &str, b: &str) -> bool {
    let parse = |range| aube_semver::parse_range(normalize_range(range));
    matches!((parse(a), parse(b)), (Ok(a), Ok(b)) if a.intersects(&b))
}

/// The range that a version is compared with for a peer declared as `declared`. Behind a
/// scheme, as in `workspace:^5`, `npm:bar@^5` or `work:^5`, it is the one given there. A
/// peer that gives none, such as `workspace:*` or a path, takes any version
/// (`getPeerVersionRange` in pnpm).
pub fn peer_version_range(declared: &str) -> Cow<'_, str> {
    if is_semver_range(declared) || declared.contains("catalog:") {
        return Cow::Borrowed(declared);
    }
    if declared.contains("||") {
        let ranges: Vec<_> = declared
            .split("||")
            .map(|range| peer_version_range(range.trim()))
            .collect();
        return Cow::Owned(ranges.join(" || "));
    }
    let behind = declared.split_once(':').map_or("", |(_, behind)| behind);
    let versioned = behind.rsplit_once('@').map_or("", |(_, range)| range);
    let mut ranges = [behind, versioned].into_iter();
    let range = ranges.find(|range| !range.is_empty() && is_semver_range(range));
    Cow::Borrowed(range.unwrap_or("*"))
}

/// Whether `version` is in range for a peer declared as `declared`.
pub(crate) fn satisfies_peer(version: &str, declared: &str) -> bool {
    version_satisfies(version, &peer_version_range(declared))
}

/// npm / pnpm / yarn all treat an empty or whitespace-only version
/// range as equivalent to `"*"` (match any). `node_semver` rejects it
/// with `No valid ranges could be parsed`. Normalize here so the
/// resolver and every `version_satisfies` caller agree with the
/// upstream registry semantics. Real-world case: `hashring@0.0.8`
/// declares `"bisection": ""` in its dependencies.
pub(crate) fn normalize_range(range_str: &str) -> &str {
    if range_str.trim().is_empty() {
        "*"
    } else {
        range_str
    }
}

/// Thread-local `aube_semver::Range` parse cache.
///
/// Resolver hot loops (sibling dedupe, lockfile-reuse scan,
/// peer-context binding, catalog pick) call `version_satisfies`
/// thousands of times against a small repeating range set
/// (`"^18.2.0"`, `"*"`, `"1.x"`). Re-parsing burns CPU. Memo turns
/// 15k reparses on a 500-pkg graph into ~500 parses plus hits.
///
/// `thread_local!` beats a global mutex. Each tokio worker owns its
/// slice of ranges, lock contention would erase the parse savings.
/// Two workers parsing the same range twice is cheaper than one
/// lock round-trip.
fn with_cached_range<R>(range_str: &str, f: impl FnOnce(Option<&aube_semver::Range>) -> R) -> R {
    thread_local! {
        static CACHE: std::cell::RefCell<crate::FxHashMap<String, Option<aube_semver::Range>>> =
            std::cell::RefCell::default();
    }
    CACHE.with(|cell| {
        let mut map = cell.borrow_mut();
        if !map.contains_key(range_str) {
            core::hint::cold_path();
            let parsed = aube_semver::parse_range(range_str).ok();
            map.insert(range_str.to_string(), parsed);
        }
        f(map.get(range_str).and_then(Option::as_ref))
    })
}

// Mirrors with_cached_range. Locked-version side hits same string
// thousands of times across peer-context + dedupe passes. Hit rate
// trends to 1.0 after first BFS layer.
fn with_cached_version<R>(version: &str, f: impl FnOnce(Option<&node_semver::Version>) -> R) -> R {
    thread_local! {
        static CACHE: std::cell::RefCell<crate::FxHashMap<String, Option<node_semver::Version>>> =
            std::cell::RefCell::default();
    }
    CACHE.with(|cell| {
        let mut map = cell.borrow_mut();
        if !map.contains_key(version) {
            core::hint::cold_path();
            let parsed = node_semver::Version::parse(version).ok();
            map.insert(version.to_string(), parsed);
        }
        f(map.get(version).and_then(Option::as_ref))
    })
}
