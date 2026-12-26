//! The range a command saves in `package.json` for a version it picked.

use aube_settings::resolved::SaveWorkspaceProtocol;
use aube_util::AddConvention;
use aube_util::named_registry::is_registry_alias;
use aube_util::pkg::{NpmSpec, WorkspaceSpec, parse_npm_spec, parse_workspace_spec};

/// `<protocol>[<name>@]<range>` taken apart. The protocol is `npm:`, or in a
/// pnpm project the name of one of its `namedRegistries`.
fn parts(spec: &str) -> (&str, Option<&str>, &str) {
    let split = spec.split_once(':').filter(|(protocol, rest)| {
        *protocol == "npm"
            || (aube_util::engine_context().read_branded_pnpm_config
                && is_registry_alias(protocol)
                && !rest.starts_with(['/', '\\']))
    });
    let Some((protocol, rest)) = split else {
        return ("", None, spec);
    };
    let protocol = &spec[..=protocol.len()];
    match parse_npm_spec(spec) {
        // `npm:` says nothing here, and goes with the next range that is saved.
        Some(NpmSpec::Range(range)) => return ("", None, range),
        None if aube_semver::parse_range(rest).is_ok() => return (protocol, None, rest),
        _ => {}
    }
    let (name, range) = aube_util::pkg::split_name_spec(rest);
    (protocol, Some(name), range.unwrap_or_default())
}

/// The package a dependency declared as `key: spec` installs.
pub(crate) fn real_name<'a>(key: &'a str, spec: &'a str) -> &'a str {
    match parts(spec) {
        // `work:beta` is a tag of a scoped package.
        (protocol, Some(name), _)
            if protocol != "npm:" && key.starts_with('@') && !name.starts_with('@') =>
        {
            key
        }
        (_, name, _) => name.unwrap_or(key),
    }
}

/// The package that `key: spec` asks the configured registries for, by a name in the
/// right scope. `None` when the package comes from elsewhere.
pub(crate) fn configured_package<'a>(key: &'a str, spec: &'a str) -> Option<&'a str> {
    match spec.split_once(':') {
        Some(("jsr", _)) => Some("@jsr/"),
        Some(("npm" | "catalog", _)) | None => Some(real_name(key, spec)),
        Some(_) => None,
    }
}

/// The range `spec` declares, past any `npm:<name>@` or registry.
pub(crate) fn range_of(spec: &str) -> &str {
    parts(spec).2
}

/// The range in which `spec` asks for a project of the workspace, or would.
pub(crate) fn member_range(spec: &str) -> &str {
    match parse_workspace_spec(spec) {
        Some(WorkspaceSpec::Alias { range, .. } | WorkspaceSpec::Range(range)) => range,
        _ => range_of(spec),
    }
}

/// `spec` declaring `range` instead, for the same package of the same registry.
pub(crate) fn with_range(spec: &str, real_name: &str, range: &str) -> String {
    let (protocol, name, _) = parts(spec);
    // Behind a registry a tag alone reads as a package.
    let tag = !protocol.is_empty() && aube_semver::parse_range(range).is_err();
    if name == Some(real_name) || tag {
        format!("{protocol}{real_name}@{range}")
    } else {
        format!("{protocol}{range}")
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
    let version = version.strip_prefix('v').unwrap_or(version);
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

/// What an `add` picked its version for.
#[derive(Clone, Copy)]
pub(crate) enum Asked<'a> {
    /// A tag, which is also what a name without a version asks for.
    Tag,
    /// The version or range in the command.
    Range(&'a str),
    /// The range the other projects of the workspace declare, by pnpm 12's rule.
    Agreed(&'a str),
}

impl<'a> Asked<'a> {
    /// What the `range` that the other projects declare asks for. pnpm 10 and 11
    /// save it as if it had been typed, but read `=1.0.0` as no pin before 11.14 and
    /// as `1.0.0` before 11.19.
    pub(crate) fn agreed(range: &'a str, engine: &aube_util::EngineContext) -> Self {
        match range.strip_prefix('=') {
            _ if engine.pnpm_reaches((12, 0, 0)) => Self::Agreed(range),
            Some(_) if !engine.pnpm_reaches((11, 14, 0)) => Self::Tag,
            Some(version) if !engine.pnpm_reaches((11, 19, 0)) => Self::Range(version),
            _ => Self::Range(range),
        }
    }
}

/// The range `add` saves for the `version` it picked. `declared` is the range the
/// project had for the package, `prefix` the configured save prefix.
pub(crate) fn saved(
    convention: AddConvention,
    asked: Asked,
    declared: Option<&str>,
    version: &str,
    prefix: &str,
) -> String {
    // A prerelease saves exact, as in pnpm: `^7.1.0-beta` also admits
    // `7.1.0-dev.20261105.1`, because `dev` sorts after `beta`, so the caret
    // would let a later update install a nightly nobody asked for.
    let is_prerelease = node_semver::Version::parse(version).is_ok_and(|v| v.is_prerelease());
    let prefixed = || format!("{}{version}", if is_prerelease { "" } else { prefix });
    match (convention, asked) {
        (AddConvention::Pnpm, asked) => {
            let (asked, declared) = match asked {
                Asked::Tag => (None, declared.and_then(operator)),
                Asked::Range(range) => (operator(range), declared.and_then(operator)),
                Asked::Agreed(range) => match operator(range) {
                    None => return range.to_string(),
                    agreed => (None, agreed.filter(|operator| !pins(operator))),
                },
            };
            match asked.filter(|operator| pins(operator) || !is_prerelease) {
                Some(operator) => format!("{operator}{version}"),
                None => declared.map_or_else(prefixed, |operator| format!("{operator}{version}")),
            }
        }
        (AddConvention::Npm, Asked::Range(range)) if !is_version(range) => {
            let saved = format!("{prefix}{version}");
            let covered = aube_semver::parse_range(range)
                .ok()
                .zip(aube_semver::parse_range(&saved).ok())
                .is_some_and(|(range, saved)| range.covers(&saved));
            if covered { saved } else { range.to_string() }
        }
        (AddConvention::Bun, Asked::Range(range)) => range.to_string(),
        (AddConvention::Npm | AddConvention::Bun, _) => prefixed(),
    }
}

/// What is saved for a project of the workspace with that `version`. `name` is the project's
/// where the dependency has another.
pub(crate) fn of_member(
    protocol: SaveWorkspaceProtocol,
    name: Option<&str>,
    operator: &str,
    version: &str,
) -> String {
    let name = name.map(|name| format!("{name}@")).unwrap_or_default();
    match protocol {
        // Without a version, `*` stands for the one the project has.
        SaveWorkspaceProtocol::Rolling => {
            let operator = if pins(operator) { "*" } else { operator };
            format!("workspace:{name}{operator}")
        }
        SaveWorkspaceProtocol::True => format!("workspace:{name}{operator}{version}"),
        SaveWorkspaceProtocol::False => {
            let npm = if name.is_empty() { "" } else { "npm:" };
            format!("{npm}{name}{operator}{version}")
        }
    }
}

/// The same for one that is asked for by `workspace:<range>`. As in pnpm, only the operator
/// counts: the project is linked whatever its version. The protocol stays, since without it
/// the range may lead to the registry.
fn of_member_by_range(
    protocol: SaveWorkspaceProtocol,
    name: Option<&str>,
    range: &str,
    prefix: &str,
    version: &str,
) -> String {
    let rolls = protocol == SaveWorkspaceProtocol::Rolling;
    let (protocol, operator) = match rolls {
        true if range == "*" => (protocol, Some("")),
        true => (protocol, operator(range)),
        false => {
            let has_version = range.contains(|c: char| c.is_ascii_digit());
            let operator = operator(range).filter(|_| has_version);
            (SaveWorkspaceProtocol::True, operator)
        }
    };
    of_member(protocol, name, operator.unwrap_or(prefix), version)
}

/// What a project of the workspace is saved as where it is asked for as one. npm knows no
/// `workspace:`, and links a project whose version is in the range.
pub(crate) fn from_workspace(
    convention: AddConvention,
    protocol: SaveWorkspaceProtocol,
    name: Option<&str>,
    range: &str,
    prefix: &str,
    version: Option<&str>,
) -> String {
    let known = version.unwrap_or("0.0.0");
    if convention != AddConvention::Npm {
        return of_member_by_range(protocol, name, range, prefix, known);
    }
    let asked = match admits(range, known) {
        true => Asked::Range(range),
        false => Asked::Tag,
    };
    let saved = |version| saved(convention, asked, None, version, prefix);
    version.map_or_else(|| "*".to_string(), saved)
}

/// Whether `prefix` goes in front of a saved version. npm writes anything it is given, which
/// is taken here as far as it makes a range. pnpm knows `=` since 11.14 and saves `^` for the
/// rest.
pub(crate) fn is_save_prefix(
    convention: AddConvention,
    prefix: &str,
    engine: &aube_util::EngineContext,
) -> bool {
    match (convention, prefix) {
        (_, "^" | "~" | "") => true,
        (AddConvention::Pnpm, "=") => engine.pnpm_reaches((11, 14, 0)),
        (AddConvention::Pnpm, _) => false,
        _ => aube_semver::Range::parse(&format!("{prefix}1.0.0")).is_some(),
    }
}

/// Whether nothing but the version behind `operator` satisfies it.
fn pins(operator: &str) -> bool {
    matches!(operator, "" | "=")
}

/// Whether `range` is a version, as npm reads one: `2.1.0`, `v2.1.0`, `=2.1.0`.
fn is_version(range: &str) -> bool {
    node_semver::Version::parse(range.trim_start_matches(['=', 'v', ' '])).is_ok()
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
            ("npm:^7.0.0", "key", "^7.0.0"),
        ] {
            assert_eq!(
                (real_name("key", spec), range_of(spec)),
                (name, range),
                "{spec}"
            );
        }
    }

    /// What pnpm 10, 11, and 12 save, but for the exact version, which 10 saves with a `^`.
    #[test]
    fn a_project_of_the_workspace_is_saved_by_the_operator_that_asks_for_it() {
        use SaveWorkspaceProtocol::{False, Rolling, True};
        for (declared, rolling, with_version) in [
            ("*", "workspace:*", "workspace:^1.2.3"),
            ("workspace:*", "workspace:*", "workspace:^1.2.3"),
            ("workspace:~", "workspace:~", "workspace:^1.2.3"),
            ("latest", "workspace:^", "workspace:^1.2.3"),
            ("^2.0.0", "workspace:^", "workspace:^1.2.3"),
            (">=1.0.0", "workspace:^", "workspace:^1.2.3"),
            ("npm:tool@^1.0.0", "workspace:^", "workspace:^1.2.3"),
            ("link:../ui", "workspace:^", "workspace:^1.2.3"),
            ("~1.2.0", "workspace:~", "workspace:~1.2.3"),
            ("1.x", "workspace:~", "workspace:~1.2.3"),
            ("1.2.3", "workspace:*", "workspace:1.2.3"),
        ] {
            let range = member_range(declared);
            for (protocol, expected) in [
                (Rolling, rolling),
                (True, with_version),
                (False, with_version),
            ] {
                let pnpm = AddConvention::Pnpm;
                let saved = from_workspace(pnpm, protocol, None, range, "^", Some("1.2.3"));
                assert_eq!(saved, expected, "{declared}, {protocol:?}");
            }
        }
    }

    #[test]
    fn only_some_specs_ask_the_configured_registries() {
        for (spec, package) in [
            ("^1.0.0", Some("@acme/ui")),
            ("next", Some("@acme/ui")),
            ("catalog:", Some("@acme/ui")),
            ("npm:@octocat/ui@1", Some("@octocat/ui")),
            ("jsr:^1.0.0", Some("@jsr/")),
            ("workspace:*", None),
            ("file:../ui", None),
            ("git+ssh://git@github.com/acme/ui.git", None),
            ("work:^1.0.0", None),
        ] {
            assert_eq!(configured_package("@acme/ui", spec), package, "{spec}");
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
            ("v7.0.0", Some("")),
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

    /// Measured on npm 11.20, pnpm 10.34, 11.29 and 12.30 and Bun 1.4, with `ms`
    /// at 2.0.0 to 2.1.3.
    #[test]
    fn a_typed_range_is_saved_the_way_of_the_project_s_package_manager() {
        for (asked, version, npm, pnpm) in [
            ("^2.0.0", "2.1.3", "^2.1.3", "^2.1.3"),
            ("~2.0.0", "2.0.0", "~2.0.0", "~2.0.0"),
            ("~2", "2.1.3", "^2.1.3", "~2.1.3"),
            ("2", "2.1.3", "^2.1.3", "^2.1.3"),
            ("2.0", "2.0.0", "2.0", "~2.0.0"),
            ("2.x", "2.1.3", "^2.1.3", "~2.1.3"),
            ("2.0.x", "2.0.0", "2.0.x", "2.0.0"),
            ("*", "2.1.3", "^2.1.3", "^2.1.3"),
            (">=2.0.0", "2.1.3", "^2.1.3", "^2.1.3"),
            ("1 || 2", "2.1.3", "^2.1.3", "^2.1.3"),
            (">=2.0.0 <2.1.0", "2.0.0", ">=2.0.0 <2.1.0", "^2.0.0"),
            ("2.0.0 - 2.1.0", "2.1.0", "2.0.0 - 2.1.0", "^2.1.0"),
            ("2.1.0", "2.1.0", "^2.1.0", "2.1.0"),
            ("v2.1.0", "2.1.0", "^2.1.0", "2.1.0"),
            ("=2.1.0", "2.1.0", "^2.1.0", "=2.1.0"),
            (
                "^4.0.0-beta.1",
                "4.0.0-beta.4",
                "^4.0.0-beta.4",
                "4.0.0-beta.4",
            ),
        ] {
            let saved = |convention| saved(convention, Asked::Range(asked), None, version, "^");
            assert_eq!(saved(AddConvention::Npm), npm, "npm, {asked}");
            assert_eq!(saved(AddConvention::Pnpm), pnpm, "pnpm, {asked}");
            assert_eq!(saved(AddConvention::Bun), asked, "bun, {asked}");
        }
    }

    #[test]
    fn a_save_prefix_applies_where_the_range_has_no_operator_or_npm_saves() {
        let range = Asked::Range;
        for (asked, prefix, npm, pnpm) in [
            (Asked::Tag, "~", "~2.1.3", "~2.1.3"),
            (Asked::Tag, "", "2.1.3", "2.1.3"),
            (range("^2.0.0"), "~", "~2.1.3", "^2.1.3"),
            (range("^2.0.0"), "", "2.1.3", "^2.1.3"),
            (range(">=2.0.0"), "~", "~2.1.3", "~2.1.3"),
            (range(">=2.0.0"), "", "2.1.3", "2.1.3"),
        ] {
            let saved = |convention| saved(convention, asked, None, "2.1.3", prefix);
            assert_eq!(saved(AddConvention::Npm), npm);
            assert_eq!(saved(AddConvention::Pnpm), pnpm);
        }
    }

    #[test]
    fn pnpm_falls_back_on_the_operator_the_project_had_or_its_workspace_agrees_on() {
        let range = Asked::Range;
        for (asked, declared, version, expected) in [
            (Asked::Tag, Some("~2.0.0"), "2.1.3", "~2.1.3"),
            (Asked::Tag, Some("2.1.0"), "2.1.3", "2.1.3"),
            (Asked::Tag, Some(">=2.0.0"), "2.1.3", "^2.1.3"),
            (range(">=2.0.0"), Some("~2.0.0"), "2.1.3", "~2.1.3"),
            (range("^2.0.0"), Some("~2.0.0"), "2.0.0", "^2.0.0"),
            (range("2.1.0"), Some("^2.0.0"), "2.1.0", "2.1.0"),
            (Asked::Tag, None, "4.0.0-beta.4", "4.0.0-beta.4"),
            (Asked::Tag, Some("^3.0.0"), "4.0.0-beta.4", "^4.0.0-beta.4"),
            (Asked::Agreed("~2.0.0"), None, "2.0.0", "~2.0.0"),
            (Asked::Agreed("^2.0.0"), None, "2.1.3", "^2.1.3"),
            (Asked::Agreed("2.0.0"), None, "2.0.0", "^2.0.0"),
            (
                Asked::Agreed(">=2.0.0 <2.1.0"),
                None,
                "2.0.0",
                ">=2.0.0 <2.1.0",
            ),
        ] {
            let saved = saved(AddConvention::Pnpm, asked, declared, version, "^");
            assert_eq!(saved, expected, "{declared:?}, {version}");
        }
    }
}
