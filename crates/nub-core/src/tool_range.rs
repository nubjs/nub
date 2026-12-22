//! The version range a project asks a tool for: Node in `engines.node` and
//! `devEngines.runtime`, the package manager in `packageManager` and
//! `devEngines.packageManager`.
//!
//! npm owns these fields and pnpm reads them the same way, so they are read by
//! `aube-semver`, the port of npm's own `semver` that installs already use.
//! Cargo's `semver` crate behind a rewrite of npm's grammar is what this
//! replaced: it refused ranges npm accepts and the project's pin was then
//! ignored.

use std::fmt;

/// One range, with the text it was written as.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolRange {
    text: String,
    range: aube_semver::Range,
}

impl ToolRange {
    /// `None` for a spec npm rejects, with one exception. Cargo's spelling,
    /// comparators joined by commas (`>=22, <25`), has always been accepted in
    /// these fields and still is, read as the npm range [`Self::npm_text`]
    /// spells out.
    pub fn parse(spec: &str) -> Option<Self> {
        let text = aube_semver::js_trim(spec);
        let range = aube_semver::Range::parse(&commas_to_spaces(text)?)?;
        Some(Self {
            text: text.to_string(),
            range,
        })
    }

    /// Whether `version` is one this range picks: npm's `satisfies`, where a
    /// prerelease only counts when the range names one of the same version.
    pub fn matches(&self, version: &semver::Version) -> bool {
        self.range.satisfies(&npm_version(version))
    }

    /// The range in npm's grammar, for writing back to `package.json`.
    pub(crate) fn npm_text(&self) -> String {
        // `parse` accepted this text, so its commas translate.
        commas_to_spaces(&self.text).unwrap_or_else(|| self.text.clone())
    }

    /// The lowest version the range admits, or `None` when it sets no lower
    /// bound (`<23`, `*`) or admits nothing.
    pub(crate) fn floor(&self) -> Option<semver::Version> {
        let floor = self.range.min_version()?;
        (floor != aube_semver::Version::from_parts(0, 0, 0, ""))
            .then(|| semver::Version::parse(&floor.to_string()).ok())?
    }
}

/// As written, for messages.
impl fmt::Display for ToolRange {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.text)
    }
}

/// Whether a tool already running at `version` meets an `engines` entry, as npm
/// and pnpm check it: unlike when a version is being picked, a prerelease
/// counts, so `>=20` admits a `27.0.0-nightly` build.
pub(crate) fn engines_admit(spec: &str, version: &semver::Version) -> bool {
    commas_to_spaces(spec)
        .and_then(|spec| aube_semver::Range::parse_for_engines(&spec))
        .is_some_and(|range| range.satisfies(&npm_version(version)))
}

fn npm_version(version: &semver::Version) -> aube_semver::Version {
    aube_semver::Version::from_parts(
        version.major,
        version.minor,
        version.patch,
        version.pre.as_str(),
    )
}

/// Rewrites the alternatives of `spec` that join their comparators with commas,
/// which only Cargo's grammar does, into npm's grammar. The comma becomes a
/// space, and a version with no operator gains the caret Cargo gives it, since
/// npm would read `24.0.0` as exactly that version. `None` for an alternative
/// that is neither grammar.
fn commas_to_spaces(spec: &str) -> Option<String> {
    if !spec.contains(',') {
        return Some(spec.to_string());
    }
    let alternatives: Option<Vec<String>> = spec
        .split("||")
        .map(|alternative| {
            let words: Vec<&str> = alternative.split_whitespace().collect();
            if !alternative.contains(',') {
                return Some(words.join(" "));
            }
            words
                .concat()
                .split(',')
                .map(|comparator| {
                    let version = comparator.trim_start_matches(['>', '<', '=', '^', '~']);
                    let numbers = version.split(['-', '+']).next().unwrap_or(version);
                    if numbers.is_empty() {
                        return None;
                    }
                    // A wildcard (`24.22.x`, `*`) means the same bare in both.
                    let wildcard = numbers.split('.').any(|n| matches!(n, "*" | "x" | "X"));
                    let caret = if version.len() == comparator.len() && !wildcard {
                        "^"
                    } else {
                        ""
                    };
                    Some(format!("{caret}{comparator}"))
                })
                .collect::<Option<Vec<_>>>()
                .map(|comparators| comparators.join(" "))
        })
        .collect();
    Some(alternatives?.join(" || "))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(version: &str) -> semver::Version {
        semver::Version::parse(version).unwrap()
    }

    /// The comma form is Cargo's, so Cargo's own `semver` says what it means.
    #[test]
    fn a_comma_range_admits_what_cargo_reads_it_as() {
        let sides = [
            ">=22",
            "<25",
            "24.0.0",
            "24.22.x",
            "~22.1",
            ">22.1.3",
            "<=24",
            "=22.1",
            "^24.1",
            "24",
            "<22.1.3",
            "<= 22.1",
            ">=22.0.0-rc.1",
            "^0.2.3",
        ];
        let versions = [
            "0.2.3",
            "0.2.9",
            "0.3.0",
            "21.9.9",
            "22.0.0-rc.1",
            "22.0.0-rc.2",
            "22.0.0",
            "22.1.0-rc.1",
            "22.1.2",
            "22.1.3",
            "22.1.4",
            "22.2.0",
            "23.0.0",
            "24.0.0",
            "24.1.0",
            "24.22.1",
            "24.23.0",
            "25.0.0-0",
            "25.0.0",
            "26.0.0",
        ];
        for a in sides {
            for b in sides {
                for spec in [format!("{a}, {b}"), format!("{a},{b}")] {
                    let cargo = semver::VersionReq::parse(&spec).unwrap();
                    let ours = ToolRange::parse(&spec).unwrap_or_else(|| panic!("{spec} parses"));
                    let written = ToolRange::parse(&ours.npm_text()).unwrap();
                    assert!(!ours.npm_text().contains(','), "{spec}");
                    for version in versions {
                        let want = cargo.matches(&v(version));
                        assert_eq!(ours.matches(&v(version)), want, "{spec} at {version}");
                        assert_eq!(written.matches(&v(version)), want, "{spec} at {version}");
                    }
                }
            }
        }
        for not_a_range in [">=22,", ",", ">=22, , <25", ">=22, latest", ">=22, <"] {
            assert!(ToolRange::parse(not_a_range).is_none(), "{not_a_range:?}");
        }
    }

    #[test]
    fn a_pin_is_written_in_npm_grammar_and_prints_as_typed() {
        for (typed, npm) in [
            (">=22, <25", ">=22 <25"),
            ("24.0.0, <25", "^24.0.0 <25"),
            ("22.14, <23 || >=24, <25", "^22.14 <23 || >=24 <25"),
            ("~22.1, >22.1.3 || 26", "~22.1 >22.1.3 || 26"),
            ("24.22.x, <25", "24.22.x <25"),
            ("<=27, >=27.0.0-rc.1", "<=27 >=27.0.0-rc.1"),
            (">=20 <23", ">=20 <23"),
        ] {
            let range = ToolRange::parse(typed).unwrap();
            assert_eq!(range.npm_text(), npm);
            assert_eq!(range.to_string(), typed);
        }
    }

    #[test]
    fn floor_is_the_lowest_version_a_range_with_a_lower_bound_admits() {
        for (spec, floor) in [
            (">=20 >=20.11 <23", Some("20.11.0")),
            ("^18 || >=20", Some("18.0.0")),
            (">20", Some("21.0.0")),
            (">20.1", Some("20.2.0")),
            (">20.1.2", Some("20.1.3")),
            ("=20.1.2", Some("20.1.2")),
            ("~20.1.2", Some("20.1.2")),
            ("24.1.x", Some("24.1.0")),
            (">=22.0.0-rc.1", Some("22.0.0-rc.1")),
            ("<23", None),
            ("<=24", None),
            ("*", None),
            ("<18 || >=20", None),
            (">20 <20", None),
        ] {
            let floor_of = ToolRange::parse(spec).unwrap().floor();
            assert_eq!(floor_of, floor.map(v), "{spec}");
        }
    }
}
