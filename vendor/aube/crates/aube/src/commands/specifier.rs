//! The range a command saves in `package.json` for a version it picked, as pnpm
//! 12 saves it.

/// The range `spec` declares, past any `npm:<name>@`.
pub(crate) fn range_of(spec: &str) -> &str {
    match spec.strip_prefix("npm:") {
        Some(alias) => alias.rsplit_once('@').map_or("", |(_, range)| range),
        None => spec,
    }
}

/// `spec` declaring `range` instead, behind the `npm:` alias it had.
pub(crate) fn with_range(spec: &str, real_name: &str, range: &str) -> String {
    if spec.starts_with("npm:") {
        format!("npm:{real_name}@{range}")
    } else {
        range.to_string()
    }
}

pub(crate) fn admits(range: &str, version: &str) -> bool {
    node_semver::Version::parse(version)
        .ok()
        .zip(aube_semver::parse_range(range).ok())
        .is_some_and(|(version, range)| range.satisfies_node(&version))
}

/// The operator that reaches as far from one version as `range` does, by how
/// pnpm reads it: nothing for a version or `7.0.x`, `~` for `7.0`, `^` for `7`,
/// `*` or a tag. `None` for a bound (`<8`) or a compound range. Put before a new
/// version, `<` would exclude the very one it is saved for.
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
        "" => Some("^"),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
