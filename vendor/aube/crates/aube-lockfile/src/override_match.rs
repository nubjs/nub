//! The yarn.lock reader's fallback for npm/pnpm-style override keys,
//! consulted after its own yarn `resolutions` matcher declines a
//! dependency. Only a key with no ancestors (`foo`, `foo@<range>`)
//! applies, a version-keyed rule ahead of a bare one, and a range-keyed
//! rule matches by the declared range's lower bound rather than by the
//! intersection resolution uses (`aube_util::overrides`).
use aube_util::overrides::OverrideRule;

/// The replacement the first applicable rule gives `(name, spec)`.
pub(crate) fn apply_by_lower_bound<'a>(
    rules: &'a [OverrideRule],
    name: &str,
    spec: &str,
) -> Option<&'a str> {
    let catalog_reference = aube_util::pkg::is_catalog_spec(spec);
    let applies = |rule: &&OverrideRule| {
        let req = rule.target.version_req.as_deref();
        rule.block.is_empty()
            && rule.parents.is_empty()
            && rule.section.is_none()
            && !rule.converges()
            && rule.replacement.is_some()
            && rule.target.names(name)
            && if catalog_reference {
                rule.target.claims_range(spec)
            } else {
                req.is_none_or(|req| lower_bound_could_satisfy(spec, req))
            }
    };
    let keyed = |versioned: bool| {
        rules
            .iter()
            .filter(move |r| r.target.version_req.is_some() == versioned)
            .find(applies)
    };
    keyed(true)
        .or_else(|| keyed(false))
        .and_then(|r| r.replacement.as_deref())
}

/// Lower-bound probe. A range whose extractable lower bound satisfies
/// the req counts as a hit. Ranges we can't parse fall through to
/// "probably matches" so a user override is never silently dropped.
///
/// Exclusive `>X.Y.Z` is special-cased: trimming the prefix yields the
/// boundary itself, which fails any `<X.Y.Z` req and would otherwise
/// fall through to "probably matches" — spuriously firing the override
/// for two ranges with empty intersection. The caller signals the
/// exclusive form via a separate try with `bumped_lower_bound` first.
fn lower_bound_could_satisfy(task_range: &str, req: &str) -> bool {
    let Ok(r) = aube_semver::parse_range(req) else {
        return true;
    };
    if let Ok(v) = node_semver::Version::parse(task_range)
        && r.satisfies_node(&v)
    {
        return true;
    }
    let trimmed = task_range.trim();
    let exclusive = trimmed.starts_with('>') && !trimmed.starts_with(">=");
    if let Some(candidate) = lower_bound_version(trimmed)
        && let Ok(mut v) = node_semver::Version::parse(&candidate)
    {
        if exclusive {
            // Probe just above the exclusive boundary: `>3.0.5` covers
            // every version above 3.0.5, so use 3.0.5 + minimum patch
            // bump as the representative point.
            v.patch += 1;
        }
        return r.satisfies_node(&v);
    }
    true
}

fn lower_bound_version(range: &str) -> Option<String> {
    let s = range
        .trim()
        .trim_start_matches(['^', '~', '=', '>', 'v', ' ']);
    let end = s.find([' ', ',', '<', '|', '>']).unwrap_or(s.len());
    let v = &s[..end];
    if v.is_empty() || !v.chars().next().is_some_and(|c| c.is_ascii_digit()) {
        return None;
    }
    Some(v.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use aube_util::overrides::{OverrideMap, compile};

    fn apply_one(pairs: &[(&str, &str)], name: &str, spec: &str) -> Option<String> {
        let raw: OverrideMap = pairs
            .iter()
            .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
            .collect();
        apply_by_lower_bound(&compile(&raw), name, spec).map(str::to_string)
    }

    #[test]
    fn bare_and_version_keyed_rules() {
        let lodash = [("lodash", "4.17.21")];
        assert_eq!(
            apply_one(&lodash, "lodash", "*").as_deref(),
            Some("4.17.21")
        );
        assert_eq!(apply_one(&lodash, "other", "^1"), None);
        let plist = [("plist@<3.0.5", ">=3.0.5")];
        assert_eq!(
            apply_one(&plist, "plist", "^3.0.4").as_deref(),
            Some(">=3.0.5")
        );
        assert_eq!(apply_one(&plist, "plist", "^4.0.0"), None);
        let scoped = [("@scope/pkg@^1", "1.5.0")];
        assert_eq!(
            apply_one(&scoped, "@scope/pkg", "^1.0.0").as_deref(),
            Some("1.5.0")
        );
    }

    #[test]
    fn keys_with_ancestors_do_not_apply() {
        let rules = [("foo>bar", "1"), ("**/bar", "1"), ("parent/bar", "1")];
        assert_eq!(apply_one(&rules, "bar", "^1"), None);
    }

    #[test]
    fn version_keyed_rule_wins_over_bare_when_both_match() {
        let rules = [("plist", "9.9.9"), ("plist@<3", "2.0.0")];
        assert_eq!(
            apply_one(&rules, "plist", "^2.0.0").as_deref(),
            Some("2.0.0")
        );
        assert_eq!(
            apply_one(&rules, "plist", "^4.0.0").as_deref(),
            Some("9.9.9")
        );
    }

    #[test]
    fn range_keyed_rule_does_not_claim_a_catalog_reference() {
        let rules = [("semver@^7", "7.7.0"), ("other@catalog:", "1.0.0")];
        assert_eq!(apply_one(&rules, "semver", "catalog:"), None);
        assert_eq!(
            apply_one(&rules, "other", "catalog:").as_deref(),
            Some("1.0.0")
        );
    }

    #[test]
    fn range_keyed_rule_matches_the_declared_lower_bound() {
        let rules = [("lodash@>=4.17.21", "4.18.0")];
        assert_eq!(
            apply_one(&rules, "lodash", "4.17.21").as_deref(),
            Some("4.18.0")
        );
        assert_eq!(apply_one(&rules, "lodash", "4.0.0"), None);
        // `>3.0.5` probes just above the boundary, so it misses `<3.0.5`.
        assert!(!lower_bound_could_satisfy(">3.0.5", "<3.0.5"));
        assert!(lower_bound_could_satisfy(">3.0.5", ">=3.0.5"));
    }
}
