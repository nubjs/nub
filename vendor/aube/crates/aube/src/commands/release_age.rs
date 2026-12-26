//! How old a version must be before a command picks it: `minimumReleaseAge`, and in an
//! npm project npm's own `min-release-age` and `before` as well.

use aube_resolver::{AgeLimit, MinimumReleaseAge, PackageVersionPolicy, UndatedVersions};
use aube_settings::{ResolveCtx, resolved, values::empty_yaml_map};
use jiff::{Timestamp, civil, tz::TimeZone};
use miette::miette;
use std::time::SystemTime;

/// What a command picks versions under, `None` where there is no limit. `cli_minutes`
/// is a limit of the command's own.
pub(crate) fn resolve(
    ctx: &ResolveCtx<'_>,
    cli_minutes: Option<u64>,
) -> miette::Result<Option<MinimumReleaseAge>> {
    let limit = match cli_minutes {
        Some(minutes) => AgeLimit::Minutes(minutes),
        None => set_by_somebody(ctx)?
            .unwrap_or_else(|| AgeLimit::Minutes(resolved::minimum_release_age(ctx))),
    };
    if limit.is_off() {
        return Ok(None);
    }
    // Parse pattern-by-pattern (bare names, `*` name globs, exact-version
    // unions) so one malformed entry doesn't silently drop the rest and
    // weaken the gate. Same engine pnpm uses for both exclude settings.
    let (mut exclude, parse_errors) = PackageVersionPolicy::parse_lossy(
        resolved::minimum_release_age_exclude(ctx).unwrap_or_default(),
    );
    for err in parse_errors {
        tracing::warn!(
            code = aube_codes::warnings::WARN_AUBE_INVALID_MINIMUM_RELEASE_AGE_EXCLUDE,
            error = %err,
            "ignoring malformed minimumReleaseAgeExclude entry"
        );
    }
    if aube_util::engine_context().npm_release_age {
        let listed = resolved::min_release_age_exclude(ctx).unwrap_or_default();
        let names = listed.iter().flat_map(|names| names.split(','));
        exclude.add_npm_patterns(names.map(str::trim).filter(|name| !name.is_empty()));
    }
    // `paranoid=true` forces the gate to be hard, not advisory.
    let strict = resolved::minimum_release_age_strict(ctx) || resolved::paranoid(ctx);
    Ok(Some(MinimumReleaseAge {
        limit,
        exclude,
        strict,
        undated: undated_under(ctx, Some(limit)),
    }))
}

/// What becomes of a version that its registry doesn't date, under the settings of the
/// project.
pub(super) fn undated_versions(ctx: &ResolveCtx<'_>) -> UndatedVersions {
    undated_under(ctx, set_by_somebody(ctx).ok().flatten())
}

/// A limit keeps the rule of the tool that it belongs to. Nub's own admits no version of
/// unknown age.
fn undated_under(ctx: &ResolveCtx<'_>, limit: Option<AgeLimit>) -> UndatedVersions {
    if aube_util::engine_context().checks_locked_versions {
        return UndatedVersions::ByPackage {
            pass: admits_undated(ctx),
        };
    }
    let takes_undated = match limit {
        Some(AgeLimit::Days(_) | AgeLimit::Before(_)) => true,
        Some(AgeLimit::Minutes(minutes)) => is_in_bunfig(minutes),
        None => false,
    };
    if takes_undated && admits_undated(ctx) {
        UndatedVersions::Passed
    } else {
        UndatedVersions::Refused
    }
}

/// Whether a limit whose tool takes undated versions does so here.
pub(super) fn admits_undated(ctx: &ResolveCtx<'_>) -> bool {
    resolved::minimum_release_age_ignore_missing_time(ctx) && !resolved::paranoid(ctx)
}

/// Whether the limit is that of a `bunfig.toml`, which the settings hold as a line of
/// `.npmrc`.
fn is_in_bunfig(minutes: u64) -> bool {
    let engine = aube_util::engine_context();
    let project = engine.synthetic_project_npmrc_entries.iter();
    let mut lines = project.chain(&engine.synthetic_user_npmrc_entries);
    lines.any(|(key, value)| key == "minimumReleaseAge" && value.parse() == Ok(minutes))
}

/// The limit that a setting holds, without the default for a project that has none.
pub(super) fn set_by_somebody(ctx: &ResolveCtx<'_>) -> miette::Result<Option<AgeLimit>> {
    if aube_util::engine_context().npm_release_age {
        return in_npm_project(ctx);
    }
    let set = ResolveCtx {
        embedder_defaults: &[],
        ..*ctx
    };
    Ok(resolved::minimum_release_age_explicit(&set).map(AgeLimit::Minutes))
}

/// npm has two settings for one limit, and takes it from the nearest source that has
/// either: `before` where one source has both. `minimumReleaseAge` stands above the two
/// within a source, because it is the one that addresses Nub.
fn in_npm_project(ctx: &ResolveCtx<'_>) -> miette::Result<Option<AgeLimit>> {
    let nothing = ResolveCtx {
        embedder_defaults: &[],
        ..ResolveCtx::files_only(&[], empty_yaml_map())
    };
    let nearest_first = [
        (
            "on the command line",
            ResolveCtx {
                cli: ctx.cli,
                ..nothing
            },
        ),
        (
            "in the environment",
            ResolveCtx {
                env: ctx.env,
                ..nothing
            },
        ),
        (
            "in the project's settings",
            ResolveCtx {
                project_config: ctx.project_config,
                workspace_yaml: ctx.workspace_yaml,
                global_config_yaml: ctx.global_config_yaml,
                project_aube_config: ctx.project_aube_config,
                ..nothing
            },
        ),
        (
            "in the project's .npmrc",
            ResolveCtx {
                project_npmrc: ctx.project_npmrc,
                ..nothing
            },
        ),
        (
            "in the user's settings",
            ResolveCtx {
                user_aube_config: ctx.user_aube_config,
                ..nothing
            },
        ),
        (
            "in the user's .npmrc",
            ResolveCtx {
                user_npmrc: ctx.user_npmrc,
                ..nothing
            },
        ),
    ];
    let managed = ResolveCtx {
        managed_aube_config: ctx.managed_aube_config,
        ..nothing
    };
    let managed = resolved::minimum_release_age_explicit(&managed);

    let mut limit = None;
    // `before=null` takes back both of npm's settings in the sources behind it.
    let mut is_taken_back = false;
    for (place, source) in &nearest_first {
        // npm skips an empty variable. An empty line in a file is a value.
        let is_set = |value: &String| source.env.is_empty() || !value.trim().is_empty();
        limit = resolved::minimum_release_age_explicit(source).map(AgeLimit::Minutes);
        if limit.is_some() {
            break;
        }
        if is_taken_back {
            continue;
        }
        let days = resolved::min_release_age(source).filter(is_set);
        match (resolved::before(source).filter(is_set), days) {
            (Some(date), _) if date.trim() == "null" => is_taken_back = true,
            (Some(date), _) => limit = Some(before(&date, place)?),
            (None, Some(days)) if days.trim() != "null" => limit = Some(in_days(&days, place)?),
            _ => {}
        }
        if limit.is_some() {
            break;
        }
    }
    Ok(match managed {
        Some(managed) if managed > limit.map_or(0, AgeLimit::minutes) => {
            Some(AgeLimit::Minutes(managed))
        }
        _ => limit,
    })
}

fn in_days(text: &str, place: &str) -> miette::Result<AgeLimit> {
    let days = match text.trim() {
        "" => Some(0.0),
        text => text.parse::<f64>().ok().filter(|days| days.is_finite()),
    };
    days.map(AgeLimit::Days).ok_or_else(|| {
        miette!(
            code = aube_codes::errors::ERR_AUBE_INVALID_RELEASE_AGE,
            help = "npm reads `min-release-age` in days, as a number without a unit: `7`",
            "`min-release-age={text}` {place} isn't a number"
        )
    })
}

fn before(text: &str, place: &str) -> miette::Result<AgeLimit> {
    moment(text.trim()).map(AgeLimit::Before).ok_or_else(|| {
        miette!(
            code = aube_codes::errors::ERR_AUBE_INVALID_RELEASE_AGE,
            help = "write a day, `2026-12-01`, or a time, `2026-12-01T10:00:00Z`",
            "`before={text}` {place} isn't a date"
        )
    })
}

/// As JavaScript reads the ISO form: a day starts in UTC, and a time without an offset
/// is a local one.
fn moment(text: &str) -> Option<SystemTime> {
    if let Ok(at) = text.parse::<Timestamp>() {
        return Some(at.into());
    }
    let zone = match text.parse::<civil::Date>() {
        Ok(_) if text.len() == "2026-12-01".len() => TimeZone::UTC,
        _ => TimeZone::system(),
    };
    let at = text.parse::<civil::DateTime>().ok()?;
    Some(at.to_zoned(zone).ok()?.timestamp().into())
}

#[cfg(test)]
mod tests {
    use super::*;

    const DAY: u64 = 24 * 60;

    fn limit(
        env: &[(&str, &str)],
        project: &[(&str, &str)],
        user: &[(&str, &str)],
    ) -> Result<Option<AgeLimit>, String> {
        let owned = |entries: &[(&str, &str)]| -> Vec<(String, String)> {
            let entries = entries.iter();
            entries
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect()
        };
        let (env, project, user) = (owned(env), owned(project), owned(user));
        let ctx = ResolveCtx {
            env: &env,
            user_npmrc: &user,
            ..ResolveCtx::files_only(&project, empty_yaml_map())
        };
        in_npm_project(&ctx).map_err(|error| error.to_string())
    }

    /// Measured with npm 11.20 and 12.2, but for the rows with `minimumReleaseAge`.
    #[test]
    fn the_nearest_source_of_an_npm_project_sets_the_limit() {
        use AgeLimit::{Days, Minutes};
        let age = |days: &'static str| ("min-release-age", days);
        let before = |day: &'static str| ("before", day);
        let own = |minutes: &'static str| ("minimumReleaseAge", minutes);
        let day = |day: &str| AgeLimit::Before(moment(day).unwrap());
        let variable = [("npm_config_min_release_age", "5")];
        let upper = [("NPM_CONFIG_BEFORE", "2026-12-01")];
        let empty = [
            ("npm_config_min_release_age", ""),
            ("npm_config_before", ""),
        ];
        for (env, project, user, expected) in [
            (&[][..], &[][..], &[][..], None),
            (&[], &[age("5")], &[], Some(Days(5.0))),
            (&[], &[], &[age("2.5")], Some(Days(2.5))),
            (&variable, &[age("9")], &[], Some(Days(5.0))),
            (&upper, &[age("9")], &[], Some(day("2026-12-01"))),
            (&empty, &[age("9")], &[], Some(Days(9.0))),
            (
                &[],
                &[before("2026-12-01"), age("5")],
                &[],
                Some(day("2026-12-01")),
            ),
            (
                &[],
                &[age("5"), before("2026-12-01")],
                &[],
                Some(day("2026-12-01")),
            ),
            (&[], &[age("5")], &[before("2026-12-01")], Some(Days(5.0))),
            (
                &[],
                &[before("2026-12-01")],
                &[age("5")],
                Some(day("2026-12-01")),
            ),
            // `0`, nothing and less than nothing turn the limit off.
            (&[], &[age("0")], &[age("5")], Some(Days(0.0))),
            (&[], &[age("")], &[age("5")], Some(Days(0.0))),
            (&[], &[age("-5")], &[age("5")], Some(Days(-5.0))),
            // `null` is no value for the one, and no limit for the other.
            (&[], &[age("null")], &[age("5")], Some(Days(5.0))),
            (&[], &[before("null")], &[before("2026-12-01")], None),
            (&[], &[before("null"), age("5")], &[age("5")], None),
            // Nub's own setting, in the same file and in a farther one.
            (&[], &[age("5"), own("60")], &[], Some(Minutes(60))),
            (&[], &[own("0")], &[age("5")], Some(Minutes(0))),
            (&[], &[age("5")], &[own("0")], Some(Days(5.0))),
            (&[], &[before("null")], &[own("60")], Some(Minutes(60))),
        ] {
            assert_eq!(
                limit(env, project, user),
                Ok(expected),
                "{env:?} {project:?} {user:?}"
            );
        }
        for days in ["0", "", "-5"] {
            assert!(limit(&[], &[age(days)], &[]).unwrap().unwrap().is_off());
        }
        assert_eq!(Days(2.5).minutes(), 2 * DAY + DAY / 2);
    }

    #[test]
    fn a_managed_limit_is_the_least_there_is() {
        let managed = [("minimumReleaseAge".to_string(), (7 * DAY).to_string())];
        for (days, expected) in [
            ("5", AgeLimit::Minutes(7 * DAY)),
            ("9", AgeLimit::Days(9.0)),
        ] {
            let project = [("min-release-age".to_string(), days.to_string())];
            let ctx = ResolveCtx {
                managed_aube_config: &managed,
                ..ResolveCtx::files_only(&project, empty_yaml_map())
            };
            assert_eq!(in_npm_project(&ctx).unwrap(), Some(expected), "{days}");
        }
    }

    #[test]
    fn an_unreadable_limit_is_an_error_that_says_where_it_is() {
        for (project, message) in [
            (
                ("min-release-age", "7d"),
                "`min-release-age=7d` in the project's .npmrc isn't a number",
            ),
            (
                ("min-release-age", "Infinity"),
                "`min-release-age=Infinity` in the project's .npmrc isn't a number",
            ),
            (
                ("before", "last week"),
                "`before=last week` in the project's .npmrc isn't a date",
            ),
            (
                ("before", ""),
                "`before=` in the project's .npmrc isn't a date",
            ),
        ] {
            assert_eq!(limit(&[], &[project], &[]), Err(message.to_string()));
        }
    }

    #[test]
    fn a_date_is_read_as_in_javascript() {
        let utc = |text| Some(moment(text).unwrap());
        let ten = utc("2026-12-01T10:00:00Z");
        for text in [
            "2026-12-01T10:00:00.000Z",
            "2026-12-01T10:00Z",
            "2026-12-01T12:00:00+02:00",
        ] {
            assert_eq!(moment(text), ten, "{text}");
        }
        assert_eq!(moment("2026-12-01"), utc("2026-12-01T00:00:00Z"));
        let local = civil::date(2026, 12, 1).at(10, 0, 0, 0);
        let local = local.to_zoned(TimeZone::system()).unwrap().timestamp();
        for text in ["2026-12-01T10:00:00", "2026-12-01 10:00"] {
            assert_eq!(moment(text), Some(local.into()), "{text}");
        }
    }
}
