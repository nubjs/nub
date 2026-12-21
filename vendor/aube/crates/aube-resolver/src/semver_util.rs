use aube_registry::Packument;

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
/// A gated `latest` is steered to the newest version clearing the cutoff by
/// [`pick_version`] itself, so `add` and full resolution get that behavior
/// from one place. `add` used to normalize the range to `*` here at the API
/// boundary instead; the widening moved down into `pick_version` (#681) both
/// so the install path gets it — `dlx` synthesizes a literal `latest` range
/// and had no fallback at all — and because `pick_version` bounds the
/// fallback at the tagged version, where `*` could reach a HIGHER major the
/// publisher had already untagged.
pub fn pick_version_for_add<'a>(
    packument: &'a Packument,
    registry_name: &str,
    range: &str,
    minimum_release_age: Option<&crate::MinimumReleaseAge>,
) -> PickResult<'a> {
    let cutoff = minimum_release_age.and_then(|m| m.cutoff());
    let range = registry_alias_range(range);
    let strict = minimum_release_age.is_some_and(|m| m.strict);
    let exclude = minimum_release_age.map(|m| &m.exclude);
    let is_age_exempt = |ver: &str, parsed: Option<&node_semver::Version>| {
        exclude.is_some_and(|ex| match parsed {
            Some(v) => ex.matches(registry_name, v),
            None => match node_semver::Version::parse(ver) {
                Ok(v) => ex.matches(registry_name, &v),
                Err(_) => ex.matches_name_only(registry_name),
            },
        })
    };
    pick_version(
        packument,
        range,
        None,
        false,
        cutoff.as_deref(),
        None,
        strict,
        is_age_exempt,
    )
}

/// Return the version tail from an `npm:` alias spec. Resolution preprocesses
/// this protocol before picking; report-only callers use this entry point
/// directly, so normalize it here as well.
fn registry_alias_range(range: &str) -> &str {
    if let Some(rest) = range.strip_prefix("npm:") {
        match rest.rfind('@') {
            Some(at) if at > 0 => &rest[at + 1..],
            _ => "latest",
        }
    } else {
        range
    }
}

/// Does `ver` clear `effective`, the publish-age cutoff that applies to it?
/// `None` means no wall is in effect, so everything clears.
///
/// A known publish time is always compared. When one is missing, the packument's
/// `modified` timestamp is tried first as an UPPER BOUND on every version's
/// publish time: `modified <= cutoff` proves the whole document predates the
/// wall, so every version in it is mature. That is what keeps abbreviated
/// (corgi) metadata usable without a full-packument fetch for the dormant
/// majority of a dependency tree.
///
/// When even that cannot settle it, the age is UNDETERMINABLE and `strict`
/// decides:
///
/// - **`strict`** — block. A gate is only as strong as the metadata feeding it,
///   and an unprovable age must not be a silent bypass (#581). nub pins
///   `minimumReleaseAgeStrict` on, so this is nub's posture.
/// - **lenient** — stay eligible, preserving upstream aube's default: lenient
///   mode already means "fall back rather than fail", and gating it here would
///   change standalone aube's out-of-box behavior rather than the embedder's.
///
/// A hole in an otherwise-populated `time` map is treated as undeterminable
/// too — anomalous, and not evidence of maturity.
///
/// Shared with the vulnerability re-pick (`resolve::vulnerable`), which passes
/// `strict` to mean "provably mature" for its first-choice tier.
pub(crate) fn version_clears_cutoff(
    packument: &Packument,
    ver: &str,
    effective: Option<&str>,
    strict: bool,
) -> bool {
    matches!(
        classify_version_age(packument, ver, effective, strict),
        AgeVerdict::Clears
    )
}

/// [`version_clears_cutoff`] with the rejection reason kept. Callers that only
/// need the yes/no answer go through the predicate; [`pick_version`] uses this
/// so the error it raises can name which of the two refusals happened.
pub(crate) fn classify_version_age(
    packument: &Packument,
    ver: &str,
    effective: Option<&str>,
    strict: bool,
) -> AgeVerdict {
    let Some(c) = effective else {
        return AgeVerdict::Clears;
    };
    match packument.time.get(ver) {
        Some(t) => {
            if t.as_str() <= c {
                AgeVerdict::Clears
            } else {
                AgeVerdict::TooNew
            }
        }
        // npm's FULL `time` map always carries the `created`/`modified`
        // bookkeeping keys beside the version keys, so a raw `is_empty()` would
        // misread a mirror serving only those as "populated, with holes" and
        // gate every version. Key on any non-bookkeeping entry instead.
        None => {
            let has_version_times = packument
                .time
                .keys()
                .any(|k| k != "created" && k != "modified");
            let modified_proves_maturity =
                !has_version_times && packument.modified.as_deref().is_some_and(|m| m <= c);
            if modified_proves_maturity || !strict {
                AgeVerdict::Clears
            } else {
                AgeVerdict::Undeterminable
            }
        }
    }
}

/// Pick the best version from a packument that satisfies the given range.
///
/// `pick_lowest` flips the scan order — used by
/// `resolution-mode=time-based` for direct deps. `cutoff` filters out
/// versions whose registry publish time is later than the cutoff
/// (lexicographic compare on ISO-8601 UTC strings, which sort
/// correctly). When the packument carries no `time` entry for a version,
/// the packument's `modified` timestamp can still prove the whole
/// document mature; failing that the age is undeterminable, and `strict`
/// decides whether it blocks (#581) or stays eligible. See
/// [`version_clears_cutoff`].
///
/// `strict` controls fallback when the cutoff filters out every
/// satisfying version: with `strict=true` we return `None` and the
/// caller errors out; with `strict=false` (the pnpm default) we make a
/// second pass that picks the *lowest* satisfying version ignoring the
/// cutoff. The lowest-satisfying fallback is pnpm's deliberate choice
/// — the oldest version in the range is least likely to be the freshly
/// pushed compromise that triggered the filter in the first place.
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
    locked: Option<&str>,
    pick_lowest: bool,
    cutoff: Option<&str>,
    exempt_cutoff: Option<&str>,
    strict: bool,
    is_age_exempt: impl Fn(&str, Option<&node_semver::Version>) -> bool,
) -> PickResult<'a> {
    let passes_effective_cutoff = |ver: &str, effective: Option<&str>| {
        version_clears_cutoff(packument, ver, effective, strict)
    };

    // A version's effective cutoff: exempt versions answer to the
    // time-based wall (`exempt_cutoff`) only; everyone else answers to
    // the merged `cutoff`.
    let classify_cutoff = |ver: &str, parsed: Option<&node_semver::Version>| -> AgeVerdict {
        let effective = if is_age_exempt(ver, parsed) {
            exempt_cutoff
        } else {
            cutoff
        };
        classify_version_age(packument, ver, effective, strict)
    };
    let passes_cutoff = |ver: &str, parsed: Option<&node_semver::Version>| -> bool {
        matches!(classify_cutoff(ver, parsed), AgeVerdict::Clears)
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
            // A `latest` the cutoff blocks widens from the tagged version's
            // exact range to everything at or below it, so the scan below can
            // reach the newest release that *does* clear the cutoff (#681).
            // Without this the tag narrows to a one-version range and the two
            // modes fail in opposite directions: strict errors out with a
            // mature release sitting right there, and lenient re-picks the
            // very publish the gate blocked — it is the only candidate, so
            // `fallback_lowest` is it — which is a silent bypass.
            //
            // pnpm 11 reaches the same outcome by a different route:
            // `filterPkgMetadataByPublishDate` strips too-new versions from the
            // packument and REPOPULATES each dist-tag to the highest surviving
            // version before the tag lookup runs
            // (`resolving/registry/pkg-metadata-filter/src/index.ts`). Two
            // deliberate divergences from it:
            //
            // - **Bounded at the tagged version.** pnpm's repopulation scans
            //   every surviving version for `latest`, so it can land ABOVE the
            //   tag. `latest` is a pointer the publisher can move backwards —
            //   ship 3.0.0, find it broken, tag a fresh 2.9.1 as `latest` — and
            //   there the unbounded scan answers with the 3.0.0 they retracted.
            //   `<=` keeps the fallback on the line they currently bless.
            // - **`latest` only, and only when it points at a stable release.**
            //   pnpm repopulates every tag, constrained to the same major and
            //   the same prerelease-ness so a channel cannot leak into a stable
            //   release. Expressing that pair of constraints as a semver range
            //   is awkward, and the reported case is the unversioned request,
            //   which is always `latest`. A blocked `foo@next` still fails.
            //
            // The remaining conditions are load-bearing:
            //
            // - A `latest` that points at a PRERELEASE is a channel pointer
            //   too, and `<=` leaks straight through it: `<=3.0.0-beta.2`
            //   admits a stable `2.9.0`, because npm's prerelease rule only
            //   constrains prerelease CANDIDATES. That drops a full major onto
            //   a line the publisher has moved off, so only a provably-stable
            //   tag widens.
            // - A tag that CLEARS the cutoff keeps the exact pin, so the
            //   `locked` and dist-tag-preference branches below still see the
            //   one-version range they always did. Widening unconditionally
            //   would let a lockfile pin far below `latest` satisfy the range
            //   and freeze the dep there.
            // - `pick_lowest` (`resolution-mode=time-based`) is excluded: it
            //   deliberately takes the FLOOR of the range, so a widened
            //   `latest` would resolve to the oldest release ever published.
            let effective_range = if range_str == "latest"
                && !pick_lowest
                && cutoff.is_some()
                && !passes_cutoff(&effective_range, None)
                && node_semver::Version::parse(&effective_range)
                    .is_ok_and(|v| v.pre_release.is_empty())
            {
                format!("<={effective_range}")
            } else {
                effective_range
            };
            match aube_semver::parse_range(normalize_range(&effective_range)) {
                Ok(r) => r,
                Err(_) => return PickResult::NoMatch,
            }
        }
    };

    // Prefer locked version if it satisfies and clears the cutoff.
    if let Some(locked_ver) = locked
        && let Ok(v) = node_semver::Version::parse(locked_ver)
        && range.satisfies_node(&v)
        && passes_cutoff(locked_ver, Some(&v))
        && let Some(meta) = packument.versions.get(locked_ver)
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
    if !pick_lowest
        && let Some(latest_ver) = packument.dist_tags.get("latest")
        && let Ok(v) = node_semver::Version::parse(latest_ver)
        && range.satisfies_node(&v)
        && passes_cutoff(latest_ver, Some(&v))
        && let Some(meta) = packument.versions.get(latest_ver)
    {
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
        if passes_effective_cutoff(ver_str, exempt_cutoff)
            && outranks(&v, meta, fallback_lowest.as_ref(), true)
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
        return PickResult::Found(meta);
    }

    // Strict mode (or no cutoff active): give up. Distinguish age-gate
    // failures so the caller can surface a meaningful error instead of
    // pretending the range itself was wrong.
    if strict || cutoff.is_none() {
        return match gated_cause {
            Some(cause) => PickResult::AgeGated(cause),
            None => PickResult::NoMatch,
        };
    }

    // Lenient fallback: pnpm's `pickPackageFromMetaUsingTime` bypasses
    // the minimumReleaseAge gate and picks the *lowest* satisfying
    // version (lowest non-deprecated, per `outranks`) — the candidate
    // already cleared the time-based wall above.
    if let Some((_, meta)) = fallback_lowest {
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

/// Could a version the primer generator DROPPED be what the full packument
/// picks for `range_str`? `packument` is the sparse seed, `picked_version`
/// what `pick_version` chose from it, and `dropped_tops` the highest
/// version of each `major.minor` line (prereleases on their own line) the
/// seed leaves out, from its lowest held version up (`Seed::dropped_tops`).
///
/// Every dropped version lies at or below the highest version of its line,
/// held or listed. The age prune (`--prune-age-days`) keeps every line's
/// highest and every dist-tag target, so its seeds list nothing and a
/// `^x` / `~x.y` pick, which lands on a line's highest, has nothing dropped
/// above it. A `--selection` seed holds only the chosen versions and their
/// dist-tag targets, and lists each line highest it left out. A range with
/// an explicit upper bound (`<4.17.21` against lodash: 4.17.20 dropped,
/// 4.16.6 held) or a listed highest above the pick in the range refetches.
/// Versions below the lowest held one cannot outrank a pick from the seed.
///
/// Conservative wherever the seed cannot prove the pick: `pick_lowest`
/// (the floor of a range is exactly what was dropped), a locked version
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
    locked: Option<&str>,
    dropped_tops: &[String],
) -> bool {
    if pick_lowest || locked.is_some_and(|v| !packument.versions.contains_key(v)) {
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
    // Highest version per line, keyed `(major, minor, prerelease)`, and
    // whether the seed holds it: a held highest would have been the pick
    // had the range admitted it, a listed one is itself a candidate.
    let mut lines: std::collections::BTreeMap<(u64, u64, bool), (node_semver::Version, bool)> =
        std::collections::BTreeMap::new();
    let held = packument.versions.keys().map(|v| (v, true));
    let listed = dropped_tops.iter().map(|v| (v, false));
    for (v, is_held) in held.chain(listed) {
        let Ok(v) = node_semver::Version::parse(v) else {
            if is_held {
                continue;
            }
            return true;
        };
        let slot = lines
            .entry((v.major, v.minor, !v.pre_release.is_empty()))
            .or_insert_with(|| (v.clone(), is_held));
        if v > slot.0 {
            *slot = (v, is_held);
        }
    }
    let picked_line = (picked.major, picked.minor, !picked.pre_release.is_empty());
    for (&(major, minor, pre), (highest, highest_held)) in &lines {
        if *highest <= picked {
            continue;
        }
        let upper = if *highest_held { "<" } else { "<=" };
        // Where a dropped version of this line could sit above the pick.
        // `overlaps` compares bounds only, so a prerelease line is
        // consulted just when the range names a prerelease of that
        // `major.minor` — npm's rule for admitting one at all.
        let gap = if (major, minor, pre) == picked_line {
            format!(">{picked} {upper}{highest}")
        } else if pre {
            if !range_names_prerelease_of(range_str, major, minor) {
                continue;
            }
            format!(">={major}.{minor}.0-0 {upper}{highest}")
        } else if *highest_held && highest.patch == 0 {
            continue;
        } else {
            format!(">={major}.{minor}.0 {upper}{highest}")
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
///
/// `dropped_tops` are versions a sparse primer seed lists without holding
/// (`Seed::dropped_tops`): published all the same, so they count.
#[inline]
pub(crate) fn classify_regime(
    packument: &Packument,
    picked_version: &str,
    dropped_tops: &[String],
) -> Regime {
    let Ok(picked) = node_semver::Version::parse(picked_version) else {
        return Regime::Current;
    };
    let mut higher_minor_same_major = false;
    let mut higher_major = false;
    for ver_str in packument.versions.keys().chain(dropped_tops) {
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
/// Extract the trailing `@<version>` from an `npm:<name>@<version>`
/// or `jsr:<name>@<version>` alias spec. Returns the input unchanged
/// when the spec isn't an alias or doesn't carry a version tail.
#[inline]
pub(crate) fn strip_alias_prefix(range: &str) -> &str {
    for prefix in ["npm:", "jsr:"] {
        if let Some(rest) = range.strip_prefix(prefix) {
            return match rest.rfind('@') {
                Some(at) if at > 0 => &rest[at + 1..],
                _ => rest,
            };
        }
    }
    range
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
/// peer-context fixed-point, catalog pick) call `version_satisfies`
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
