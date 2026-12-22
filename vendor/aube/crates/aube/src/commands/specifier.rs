//! The range a command saves in `package.json` for a version it picked, as pnpm
//! 12 saves it.

/// The package and the range `npm:<name>[@<range>]` stands for.
fn alias(spec: &str) -> Option<(&str, &str)> {
    let (name, range) = aube_util::pkg::split_name_spec(spec.strip_prefix("npm:")?);
    Some((name, range.unwrap_or_default()))
}

/// The package a dependency declared as `key: spec` installs.
pub(crate) fn real_name<'a>(key: &'a str, spec: &'a str) -> &'a str {
    alias(spec).map_or(key, |(name, _)| name)
}

/// The range `spec` declares, past any `npm:<name>@`.
pub(crate) fn range_of(spec: &str) -> &str {
    alias(spec).map_or(spec, |(_, range)| range)
}

/// `spec` declaring `range` instead, behind the `npm:` alias it had.
pub(crate) fn with_range(spec: &str, real_name: &str, range: &str) -> String {
    if spec.starts_with("npm:") {
        format!("npm:{real_name}@{range}")
    } else {
        range.to_string()
    }
}

/// Whether an `update` that names no version raises `spec`.
pub(crate) fn follows_updates(spec: &str) -> bool {
    range_of(spec).starts_with(['^', '~'])
}

pub(crate) fn admits(range: &str, version: &str) -> bool {
    node_semver::Version::parse(version)
        .ok()
        .zip(aube_semver::parse_range(range).ok())
        .is_some_and(|(version, range)| range.satisfies_node(&version))
}

/// The operator that reaches as far from one version as `range` does, by how
/// pnpm reads it: nothing for a version or `7.0.x`, `~` for `7.0`, `^` for `7`,
/// `*` or a tag. `None` for no range, a bound (`<8`) or a compound one. Put before
/// a new version, `<` would exclude the very one it is saved for.
pub(crate) fn operator(range: &str) -> Option<&'static str> {
    let range = range.trim();
    let version = range.trim_start_matches(['^', '~', '=', '<', '>']);
    let operator = &range[..range.len() - version.len()];
    let version = version.trim_start();
    if version.contains("||") || version.contains(char::is_whitespace) {
        return None;
    }
    match operator {
        "^" => Some("^"),
        "~" => Some("~"),
        "=" => Some("="),
        "" if version.starts_with(|c: char| c.is_ascii_digit()) => {
            let release = version.split(['-', '+']).next().unwrap_or(version);
            Some(match release.split('.').count() {
                1 => "^",
                2 => "~",
                _ => "",
            })
        }
        "" if !version.is_empty() => Some("^"),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_alias_names_a_package_and_its_range() {
        for (spec, name, range) in [
            ("^7.0.0", "key", "^7.0.0"),
            ("npm:semver@^7.0.0", "semver", "^7.0.0"),
            ("npm:semver", "semver", ""),
            ("npm:@types/semver@^7.0.0", "@types/semver", "^7.0.0"),
            ("npm:@types/semver", "@types/semver", ""),
        ] {
            assert_eq!(
                (real_name("key", spec), range_of(spec)),
                (name, range),
                "{spec}"
            );
        }
    }

    #[test]
    fn an_operator_is_kept_only_where_it_admits_the_version_it_precedes() {
        for (range, expected) in [
            ("^7.0.0", Some("^")),
            ("^ 7.0.0", Some("^")),
            ("~7.0.0", Some("~")),
            ("=7.0.0", Some("=")),
            ("7.0.0", Some("")),
            ("7.0.0-beta.1", Some("")),
            ("7.0", Some("~")),
            ("7.x", Some("~")),
            ("7.0.x", Some("")),
            ("7", Some("^")),
            ("*", Some("^")),
            ("latest", Some("^")),
            ("", None),
            (">7.0.0", None),
            (">= 7.0.0", None),
            ("<8.0.0", None),
            ("<=8.0.0", None),
            ("^6.0.0 || ^7.0.0", None),
            (">=6.0.0 <8.0.0", None),
            ("6.0.0 - 8.0.0", None),
        ] {
            assert_eq!(operator(range), expected, "{range}");
            if let Some(operator) = expected {
                assert!(admits(&format!("{operator}7.6.0"), "7.6.0"), "{range}");
            }
        }
    }
}
