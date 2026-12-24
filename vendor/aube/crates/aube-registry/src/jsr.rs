//! JSR (<https://jsr.io>) serves its packages through an npm-compatible
//! endpoint at <https://npm.jsr.io>. Packages are namespaced under the
//! `@jsr` scope with the JSR scope folded into the package name via a
//! `__` separator — so `jsr:@std/collections` is fetched as
//! `@jsr/std__collections` from the npm-compat registry.
//!
//! pnpm hides that translation from users: they write `jsr:@std/collections`
//! in package.json and pnpm rewrites internally. This module provides the
//! pure string helpers the CLI, resolver, and registry client share so the
//! translation lives in one place.

/// Default registry URL for JSR's npm-compat endpoint.
pub const JSR_DEFAULT_REGISTRY: &str = "https://npm.jsr.io/";

/// Scope that JSR packages live under on the npm-compat registry.
pub const JSR_NPM_SCOPE: &str = "@jsr";

/// Translate a JSR-style name (`@scope/name`) into the name the npm-compat
/// registry serves it under (`@jsr/scope__name`). Returns `None` if the
/// input isn't a scoped name. Pure string munging — we don't talk to JSR
/// to confirm the package exists.
pub fn jsr_to_npm_name(jsr_name: &str) -> Option<String> {
    let rest = jsr_name.strip_prefix('@')?;
    let (scope, name) = rest.split_once('/')?;
    if !valid_jsr_name_part(scope) || !valid_jsr_name_part(name) {
        return None;
    }
    Some(format!("@jsr/{scope}__{name}"))
}

fn valid_jsr_name_part(part: &str) -> bool {
    if part.is_empty() || matches!(part, "." | "..") {
        return false;
    }
    part.bytes().all(|b| {
        matches!(
            b,
            b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.'
        )
    })
}

/// A dependency's `jsr:` specifier, as the npm-compat registry knows it.
#[derive(Debug, PartialEq, Eq)]
pub struct JsrSpec<'a> {
    pub npm_name: String,
    /// A range, version or dist-tag. `None` when the specifier only names the
    /// package.
    pub range: Option<&'a str>,
}

/// Read `spec`, which is `jsr:<@scope/name>[@<range>]`, or `jsr:<range>` for the
/// package that `alias` names. `Ok(None)` for another protocol, and an error
/// when no JSR package is named.
pub fn parse_jsr_spec<'a>(alias: &str, spec: &'a str) -> Result<Option<JsrSpec<'a>>, String> {
    let Some(rest) = spec.strip_prefix("jsr:") else {
        return Ok(None);
    };
    let (name, range) = match rest.rfind('@') {
        Some(0) => (rest, None),
        Some(at) if rest.starts_with('@') => (&rest[..at], Some(&rest[at + 1..])),
        _ => (alias, Some(rest)),
    };
    match jsr_to_npm_name(name) {
        Some(npm_name) => Ok(Some(JsrSpec { npm_name, range })),
        None => Err(format!(
            "invalid jsr: spec `{spec}` — expected `jsr:@scope/name[@range]`"
        )),
    }
}

/// Inverse of [`jsr_to_npm_name`]. `@jsr/std__collections` → `@std/collections`.
/// Returns `None` if the input isn't a `@jsr/<scope>__<name>` name.
pub fn npm_to_jsr_name(npm_name: &str) -> Option<String> {
    let rest = npm_name.strip_prefix("@jsr/")?;
    let (scope, name) = rest.split_once("__")?;
    if scope.is_empty() || name.is_empty() {
        return None;
    }
    Some(format!("@{scope}/{name}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn translates_basic_scoped_name() {
        assert_eq!(
            jsr_to_npm_name("@std/collections").as_deref(),
            Some("@jsr/std__collections"),
        );
    }

    #[test]
    fn translates_hyphenated_scope_and_name() {
        assert_eq!(
            jsr_to_npm_name("@foo-bar/baz-qux").as_deref(),
            Some("@jsr/foo-bar__baz-qux"),
        );
    }

    #[test]
    fn rejects_unscoped_and_malformed_inputs() {
        assert_eq!(jsr_to_npm_name("lodash"), None);
        assert_eq!(jsr_to_npm_name("@std"), None);
        assert_eq!(jsr_to_npm_name("@/collections"), None);
        assert_eq!(jsr_to_npm_name("@std/"), None);
        assert_eq!(jsr_to_npm_name("@std/../collections"), None);
        assert_eq!(jsr_to_npm_name("@std/collections/more"), None);
        assert_eq!(jsr_to_npm_name("@std//collections"), None);
        assert_eq!(jsr_to_npm_name("@std/co llections"), None);
        assert_eq!(jsr_to_npm_name("@std/%2fcollections"), None);
        assert_eq!(jsr_to_npm_name("@Std/collections"), None);
    }

    #[test]
    fn reads_every_form_of_a_specifier() {
        let read = |alias, spec| {
            let parsed = parse_jsr_spec(alias, spec);
            parsed.map(|found| found.map(|spec| (spec.npm_name, spec.range)))
        };
        let std = |range| Ok(Some(("@jsr/std__fs".to_string(), range)));
        assert_eq!(read("@std/fs", "jsr:^1.0.0"), std(Some("^1.0.0")));
        assert_eq!(read("fs", "jsr:@std/fs@^1.0.0"), std(Some("^1.0.0")));
        assert_eq!(read("fs", "jsr:@std/fs"), std(None));
        assert_eq!(read("@std/fs", "^1.0.0"), Ok(None));
        for spec in ["jsr:^1.0.0", "jsr:fs@^1.0.0", "jsr:@std/../fs@1"] {
            assert!(read("fs", spec).is_err(), "{spec}");
        }
    }

    #[test]
    fn round_trips_via_npm_to_jsr_name() {
        let jsr = "@std/collections";
        let npm = jsr_to_npm_name(jsr).unwrap();
        assert_eq!(npm_to_jsr_name(&npm).as_deref(), Some(jsr));
    }

    #[test]
    fn rejects_non_jsr_npm_names() {
        assert_eq!(npm_to_jsr_name("@scope/pkg"), None);
        assert_eq!(npm_to_jsr_name("lodash"), None);
        assert_eq!(npm_to_jsr_name("@jsr/no-separator"), None);
    }
}
