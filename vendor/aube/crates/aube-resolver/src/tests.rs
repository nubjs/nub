use super::*;
use aube_registry::{Dist, Packument, VersionMetadata};
use aube_util::overrides::{Above, Section};
use aube_workspace::Members;
use miette::Diagnostic;

/// With the rule of Nub's own limit for undated versions.
#[allow(clippy::too_many_arguments)]
fn pick_version<'a>(
    packument: &'a Packument,
    range: &str,
    locked: Option<&str>,
    pick_lowest: bool,
    cutoff: Option<&str>,
    exempt_cutoff: Option<&str>,
    strict: bool,
    is_age_exempt: impl Fn(&str, Option<&node_semver::Version>) -> bool,
) -> PickResult<'a> {
    let limit = MinimumReleaseAge {
        strict,
        ..Default::default()
    };
    semver_util::pick_version(
        packument,
        range,
        locked.as_slice(),
        pick_lowest,
        cutoff,
        exempt_cutoff,
        strict,
        limit.undated(),
        is_age_exempt,
    )
}

#[test]
fn no_match_help_renders_context() {
    let err = Error::NoMatch(Box::new(NoMatchDetails {
        name: "bisection".into(),
        range: "^9.9.9".into(),
        importer: "packages/app".into(),
        ancestors: vec![("parent-pkg".into(), "1.2.3".into())],
        original_spec: Some("catalog:evens".into()),
        available: vec!["1.0.1".into(), "1.0.0".into(), "0.1.0".into()],
        total_versions: 3,
        only_prereleases: false,
    }));
    let help = err.help().expect("help set").to_string();
    assert!(help.contains("importer: packages/app"));
    assert!(help.contains("chain: parent-pkg@1.2.3 > bisection"));
    assert!(help.contains("original spec: `catalog:evens`"));
    assert!(help.contains("available versions: 1.0.1, 1.0.0, 0.1.0"));
}

#[test]
fn no_match_help_flags_empty_packument() {
    let err = Error::NoMatch(Box::new(NoMatchDetails {
        name: "ghost".into(),
        range: "^1".into(),
        importer: ".".into(),
        ancestors: vec![],
        original_spec: None,
        available: vec![],
        total_versions: 0,
        only_prereleases: false,
    }));
    let help = err.help().expect("help set").to_string();
    assert!(help.contains("packument has no versions"));
    assert!(!help.contains("importer:"));
}

#[test]
fn no_match_help_flags_prerelease_only_packument() {
    let err = Error::NoMatch(Box::new(NoMatchDetails {
        name: "bleeding".into(),
        range: "^1".into(),
        importer: ".".into(),
        ancestors: vec![],
        original_spec: None,
        available: vec!["2.0.0-rc.3".into(), "2.0.0-rc.2".into()],
        total_versions: 2,
        only_prereleases: true,
    }));
    let help = err.help().expect("help set").to_string();
    assert!(help.contains("no stable versions published"));
    assert!(help.contains("2.0.0-rc.3"));
    assert!(help.contains("bleeding@2.0.0-rc.3"));
    assert!(help.contains("`next` dist-tag"));
}

#[test]
fn build_age_gate_resolves_dist_tag_range() {
    let mut packument = make_packument("foo", &["1.0.0", "2.0.0", "3.0.0"], "3.0.0");
    // Dated, because `gated` reports only versions the registry actually
    // dated — an undated one is the separate `ReleaseAgeMissingTime` failure.
    packument
        .time
        .insert("3.0.0".to_string(), "2026-07-01T00:00:00.000Z".to_string());
    let task = ResolveTask {
        name: "foo".into(),
        range: "latest".into(),
        declared: None,
        dep_type: DepType::Production,
        is_root: true,
        parent: None,
        importer: ".".into(),
        original_specifier: None,
        lockfile_override_specifier: None,
        real_name: None,
        ancestors: Arc::from([]),
        blocks: Blocks::default(),
        range_from_override: false,
        auto_peer: false,
        is_locked: false,
        registry: None,
        names_registry: false,
        override_decided: false,
    };
    let d = build_age_gate(&task, &packument, AgeLimit::Minutes(60));
    // `latest` → 3.0.0; the exact-version range only matches 3.0.0.
    assert_eq!(d.gated, vec!["3.0.0".to_string()]);
}

/// Pins the BUILDERS, not the formatter. The help-text tests hand-construct the
/// details structs, so they cannot observe which identity `build_age_gate` /
/// `build_release_age_missing_time` actually store — swapping
/// `task.registry_name()` back to `task.name` there would keep the whole suite
/// green while restoring exactly the inert
/// `--minimum-release-age-exclude=<alias>` advice this revision removed.
/// `real_name: Some(..)` is the only shape where the two identities differ, so
/// it is the only shape that can catch the regression.
#[test]
fn builders_store_the_registry_name_for_an_aliased_task() {
    // `"foo": "npm:real-pkg@^1"` — the human reads `foo`, the exclude matcher
    // keys on `real-pkg`.
    let task = ResolveTask {
        name: "foo".into(),
        range: "^1".into(),
        declared: None,
        dep_type: DepType::Production,
        is_root: true,
        parent: None,
        importer: ".".into(),
        original_specifier: None,
        lockfile_override_specifier: None,
        real_name: Some("real-pkg".into()),
        ancestors: Arc::from([]),
        blocks: Blocks::default(),
        range_from_override: false,
        auto_peer: false,
        is_locked: false,
        registry: None,
        names_registry: false,
        override_decided: false,
    };

    let mut dated = make_packument("real-pkg", &["1.0.0"], "1.0.0");
    dated
        .time
        .insert("1.0.0".to_string(), "2026-07-01T00:00:00.000Z".to_string());
    let d = build_age_gate(&task, &dated, AgeLimit::Minutes(60));
    assert_eq!(d.name, "foo", "the readable chain keeps the alias");
    assert_eq!(
        d.registry_name, "real-pkg",
        "exclude remedies must carry the identity minimumReleaseAgeExclude matches"
    );

    // The undated builder shares the field and the same failure mode.
    let undated_pack = make_packument("real-pkg", &["1.0.0"], "1.0.0");
    let u = build_release_age_missing_time(&task, &undated_pack, UndatedVersions::Refused);
    assert_eq!(u.name, "foo");
    assert_eq!(
        u.registry_name, "real-pkg",
        "the undated path must carry the matching identity too"
    );
}

#[test]
fn build_no_match_falls_back_to_prereleases() {
    let packument = make_packument(
        "alpha",
        &["1.0.0-alpha.1", "1.0.0-alpha.2"],
        "1.0.0-alpha.2",
    );
    let task = ResolveTask {
        name: "alpha".into(),
        range: "^2".into(),
        declared: None,
        dep_type: DepType::Production,
        is_root: true,
        parent: None,
        importer: ".".into(),
        original_specifier: None,
        lockfile_override_specifier: None,
        real_name: None,
        ancestors: Arc::from([]),
        blocks: Blocks::default(),
        range_from_override: false,
        auto_peer: false,
        is_locked: false,
        registry: None,
        names_registry: false,
        override_decided: false,
    };
    let d = build_no_match(&task, &packument);
    assert!(d.only_prereleases);
    assert_eq!(d.total_versions, 2);
    assert_eq!(
        d.available,
        vec!["1.0.0-alpha.2".to_string(), "1.0.0-alpha.1".to_string()]
    );
}

#[test]
fn classify_registry_error_is_case_insensitive() {
    assert!(matches!(
        classify_registry_error("fetch https://reg.example: HTTP 403"),
        RegistryErrorKind::Fetch
    ));
    assert!(matches!(
        classify_registry_error("fetch https://reg.example: http 403"),
        RegistryErrorKind::Fetch
    ));
    assert!(matches!(
        classify_registry_error("tarball https://x/y.tgz: Integrity mismatch"),
        RegistryErrorKind::Tarball
    ));
    assert!(matches!(
        classify_registry_error("readPackage hook: TypeError"),
        RegistryErrorKind::Hook
    ));
    assert!(matches!(
        classify_registry_error("READPACKAGE hook: error"),
        RegistryErrorKind::Hook
    ));
}

#[test]
fn classify_registry_error_prefers_hook_over_http_url() {
    // `readPackage hook:` messages can embed an HTTPS URL from the
    // hook's own error payload — must land in Hook, not Fetch.
    assert!(matches!(
        classify_registry_error(
            "readPackage hook: Error: failed to fetch https://internal.example/thing"
        ),
        RegistryErrorKind::Hook
    ));
    assert!(matches!(
        classify_registry_error("readPackage hook: TypeError: Cannot read property"),
        RegistryErrorKind::Hook
    ));
}

#[test]
fn sandbox_help_fires_only_for_a_classified_network_deny() {
    use crate::error::format_registry_help_for;
    use aube_util::agent_sandbox::AgentSandbox;

    let denied =
        "network access denied: error sending request for url (https://registry.npmjs.org/cowsay)";
    assert!(matches!(
        classify_registry_error(denied),
        RegistryErrorKind::NetworkDenied
    ));
    let help = format_registry_help_for("cowsay", denied, Some(AgentSandbox::Codex));
    assert!(help.contains("blocked by the Codex sandbox"), "{help}");
    assert!(!help.contains("npm login"), "{help}");
    // The same deny outside a sandbox still names policy, not the registry.
    let help = format_registry_help_for("cowsay", denied, None);
    assert!(help.contains("refused by policy"), "{help}");
    assert!(help.contains("--offline"), "{help}");

    // Sandbox presence alone changes nothing: an auth failure, an integrity
    // failure, and a plain transport error keep their own help.
    for (msg, expected) in [
        ("fetch https://reg.example: HTTP 401", "check auth"),
        (
            "tarball https://x/y.tgz: Integrity mismatch",
            "integrity check failed",
        ),
        (
            "HTTP error: error sending request for url (https://reg.example/x)",
            "check auth",
        ),
    ] {
        let help = format_registry_help_for("x", msg, Some(AgentSandbox::ClaudeCode));
        assert!(help.contains(expected), "{msg}: {help}");
        assert!(!help.contains("sandbox"), "{msg}: {help}");
    }
}

#[test]
fn unknown_catalog_entry_help_explains_chained_value() {
    // Chained-catalog case: the help path suggests a concrete semver
    // range instead of listing siblings (which would match the user's
    // own input and produce a bogus "did you mean `react`?").
    let err = Error::UnknownCatalogEntry(Box::new(CatalogDetails {
        name: "react".into(),
        spec: "catalog:".into(),
        catalog: "default (value catalog:other is itself a catalog: reference, catalogs \
                 cannot chain)"
            .into(),
        available: Vec::new(),
        chained_value: Some("catalog:other".into()),
    }));
    let help = err.help().expect("help set").to_string();
    assert!(!help.contains("did you mean"));
    assert!(!help.contains("is empty"));
    assert!(help.contains("catalogs cannot chain"));
    assert!(help.contains("catalog:other"));
    assert!(help.contains("concrete semver range"));
}

#[test]
fn classify_registry_error_prefers_git_over_http_url() {
    // `git resolve {range}: ...` with an https:// or git+https:// range
    // must land in Git, not Fetch — the substring `http` inside the URL
    // would otherwise steal it into the Fetch bucket.
    assert!(matches!(
        classify_registry_error("git resolve https://github.com/foo/bar.git#v1: auth failed"),
        RegistryErrorKind::Git
    ));
    assert!(matches!(
        classify_registry_error("git resolve git+https://host/x.git: ref not found"),
        RegistryErrorKind::Git
    ));
    assert!(matches!(
        classify_registry_error("git task panicked: join error"),
        RegistryErrorKind::Git
    ));
    assert!(matches!(
        classify_registry_error("git dep https://github.com/...: nested install failed"),
        RegistryErrorKind::Git
    ));
}

#[test]
fn age_gate_help_lists_gated_versions_and_bypass() {
    let err = Error::AgeGate(Box::new(AgeGateDetails {
        name: "lodash".into(),
        registry_name: "lodash".into(),
        range: "^4".into(),
        limit: AgeLimit::Minutes(60),
        importer: "packages/app".into(),
        ancestors: vec![("parent".into(), "1.0.0".into())],
        gated: vec!["4.17.21".into(), "4.17.20".into()],
    }));
    let help = err.help().expect("help set").to_string();
    assert!(help.contains("importer: packages/app"));
    assert!(help.contains("chain: parent@1.0.0 > lodash"));
    assert!(help.contains("blocked by age gate: 4.17.21, 4.17.20"));
    // The one-shot flags lead: this error usually interrupts a single command,
    // where a config edit is the wrong shape of remedy.
    // Assert the FLAG is offered and that turning it off is reachable, without
    // pinning one literal spelling of the value — the remedy legitimately moved
    // from `=0` to `=<duration>` when shortening became the leading advice.
    assert!(
        help.contains("--minimum-release-age="),
        "the one-shot window flag must be offered, got: {help}"
    );
    assert!(
        help.contains("`0` turns it off"),
        "turning the window off must stay reachable from the help, got: {help}"
    );
    assert!(
        help.contains("--minimum-release-age-exclude=lodash"),
        "the per-package one-shot exemption must be offered, got: {help}"
    );
    assert!(help.contains("minimumReleaseAgeExclude"));
    // Guard, not decoration. An earlier revision of this test asserted the
    // help DID offer `--no-minimum-release-age-strict`; when that flag was
    // removed the suite stayed green while the advice became unrunnable
    // (`error: unexpected argument`). Every remedy printed here has to be one
    // the CLI accepts, so assert the removed spelling is ABSENT.
    assert!(
        !help.contains("--no-minimum-release-age-strict"),
        "the removed strictness flag must never be advertised, got: {help}"
    );
    // Strictness is not offered as a remedy either: nub enforces the window, so
    // the way out is a shorter window or an exemption, never a window that is
    // silently ignored.
    assert!(
        !help.contains("minimumReleaseAgeStrict=false"),
        "loosening strictness must not be recommended, got: {help}"
    );
    // Shortening is the proportionate remedy and must be offered, not just the
    // all-or-nothing `0`: the flag takes a duration.
    assert!(
        help.contains("--minimum-release-age=<duration>"),
        "shortening the window must be offered, not only turning it off: {help}"
    );
}

/// An `npm:`-aliased dep is the one case where the name the human reads and the
/// name `minimumReleaseAgeExclude` matches differ. The exclude remedies must
/// print the REGISTRY name: an entry naming the alias is accepted by clap and
/// by the config parser, then silently matches nothing, so the user follows
/// nub's own advice and stays blocked with no indication why.
#[test]
fn exclude_remedies_name_the_registry_identity_not_the_alias() {
    let err = Error::AgeGate(Box::new(AgeGateDetails {
        name: "foo".into(),
        registry_name: "real-pkg".into(),
        range: "^1".into(),
        limit: AgeLimit::Minutes(60),
        importer: ".".into(),
        ancestors: vec![],
        gated: vec!["1.2.3".into()],
    }));
    let help = err.help().expect("help set").to_string();
    assert!(
        help.contains("--minimum-release-age-exclude=real-pkg"),
        "the one-shot exemption must name the matcher's identity, got: {help}"
    );
    assert!(
        !help.contains("--minimum-release-age-exclude=foo"),
        "naming the alias hands the user an entry that matches nothing: {help}"
    );

    // Same contract on the undated path, which shares the field.
    let undated = Error::ReleaseAgeMissingTime(Box::new(UndatedDetails {
        name: "foo".into(),
        registry_name: "real-pkg".into(),
        range: "^1".into(),
        importer: ".".into(),
        ancestors: vec![],
        undated: vec!["1.2.3".into()],
        by_setting: false,
    }));
    let help = undated.help().expect("help set").to_string();
    assert!(
        help.contains("`real-pkg` to `minimumReleaseAgeExclude`"),
        "the undated remedy must name the matcher's identity too, got: {help}"
    );
}

/// A registry that publishes no `time` data blocks the whole range, but for a
/// reason the ordinary age-gate wording actively misleads on: it would list a
/// years-old version as "blocked by age gate" and offer a wider window as the
/// remedy, when no window would ever have helped. Loosening strictness is
/// likewise not offered — it installs the newest match with no age evidence.
#[test]
fn release_age_missing_time_names_the_registry_as_the_cause() {
    let refused = |by_setting| {
        Error::ReleaseAgeMissingTime(Box::new(UndatedDetails {
            name: "lodash".into(),
            registry_name: "lodash".into(),
            range: "^4".into(),
            importer: ".".into(),
            ancestors: vec![],
            undated: vec!["4.17.21".into(), "4.17.20".into()],
            by_setting,
        }))
    };
    let err = refused(false);
    assert_eq!(
        err.code().expect("code set").to_string(),
        "ERR_AUBE_RELEASE_AGE_MISSING_TIME",
        "the two age failures must be branchable by code, not just by wording"
    );
    let headline = err.to_string();
    assert!(
        headline.contains("lodash") && headline.contains("served no publish time"),
        "headline must name the package and the real cause, got: {headline}"
    );
    let help = err.help().expect("help set").to_string();
    assert!(
        !help.contains("blocked by age gate"),
        "must not imply the versions were too new: {help}"
    );
    assert!(
        !help.contains("minimumReleaseAgeStrict"),
        "loosening strictness picks an undated version, so it is not a remedy: {help}"
    );
    assert!(help.contains("undated versions: 4.17.21, 4.17.20"));
    assert!(help.contains("`lodash` to `minimumReleaseAgeExclude`"));
    assert!(help.contains("minimumReleaseAge=0"));
    let setting = "minimumReleaseAgeIgnoreMissingTime";
    assert!(!help.contains(setting));
    assert!(refused(true).help().unwrap().to_string().contains(setting));
}

/// The mixed case stays an ordinary age gate: a populated `time` map with a
/// hole for one version dates the rest fine, so the missing-times wording
/// would be wrong. The gated list carries only the dated version — claiming
/// the undated one was "blocked by age gate" asserts evidence we never had.
#[test]
fn age_gate_lists_only_versions_the_registry_dated() {
    let mut packument = make_packument("lodash", &["4.17.20", "4.17.21"], "4.17.21");
    packument.time.insert(
        "4.17.20".to_string(),
        "2026-07-01T00:00:00.000Z".to_string(),
    );
    let task = ResolveTask {
        name: "lodash".into(),
        range: "^4".into(),
        declared: None,
        dep_type: DepType::Production,
        is_root: true,
        parent: None,
        importer: ".".into(),
        original_specifier: None,
        lockfile_override_specifier: None,
        real_name: None,
        ancestors: Arc::from([]),
        blocks: Blocks::default(),
        range_from_override: false,
        auto_peer: false,
        is_locked: false,
        registry: None,
        names_registry: false,
        override_decided: false,
    };
    assert_eq!(
        build_age_gate(&task, &packument, AgeLimit::Minutes(1440)).gated,
        ["4.17.20"]
    );
    assert_eq!(
        build_release_age_missing_time(&task, &packument, UndatedVersions::Refused).undated,
        ["4.17.21"]
    );

    // By pnpm 11's rule an undated version refuses the ones the range admits, too.
    let task = ResolveTask {
        range: "4.17.20".into(),
        ..task
    };
    let rule = UndatedVersions::ByPackage { pass: false };
    let refused = build_release_age_missing_time(&task, &packument, rule);
    assert_eq!(
        (refused.undated, refused.by_setting),
        (vec!["4.17.21".to_string()], true)
    );
}

#[test]
fn registry_help_classifies_common_subtypes() {
    let tarball = format_registry_help("lodash", "tarball https://x/y.tgz: eof");
    assert!(tarball.contains("aube store prune"));
    let fetch = format_registry_help("lodash", "fetch https://registry.npmjs.org: 403");
    assert!(fetch.contains("registry URL"));
    let git = format_registry_help("some-pkg", "git resolve git+ssh://...: auth");
    assert!(git.contains("git dep"));
    let local = format_registry_help("pkg", "unparseable local specifier: file:../x");
    assert!(local.contains("local specifier"));
    let hook = format_registry_help("pkg", "readPackage hook: TypeError");
    assert!(hook.contains("readPackage"));
    let bug = format_registry_help("(resolver)", "3 transitives still deferred");
    assert!(bug.contains("report at"));
}

#[test]
fn unknown_catalog_help_lists_defined() {
    let err = Error::UnknownCatalog(Box::new(CatalogDetails {
        name: "react".into(),
        spec: "catalog:missing".into(),
        catalog: "missing".into(),
        available: vec!["default".into(), "evens".into()],
        chained_value: None,
    }));
    let help = err.help().expect("help set").to_string();
    assert!(help.contains("defined catalogs: default, evens"));
}

#[test]
fn unknown_catalog_help_when_none_defined() {
    let err = Error::UnknownCatalog(Box::new(CatalogDetails {
        name: "react".into(),
        spec: "catalog:".into(),
        catalog: "default".into(),
        available: vec![],
        chained_value: None,
    }));
    let help = err.help().expect("help set").to_string();
    assert!(help.contains("no catalogs are defined"));
}

#[test]
fn unknown_catalog_entry_help_suggests_similar() {
    let err = Error::UnknownCatalogEntry(Box::new(CatalogDetails {
        name: "reactt".into(),
        spec: "catalog:".into(),
        catalog: "default".into(),
        available: vec!["react".into(), "react-dom".into()],
        chained_value: None,
    }));
    let help = err.help().expect("help set").to_string();
    assert!(help.contains("defines: react, react-dom"));
    assert!(help.contains("did you mean `react`"));
}

#[test]
fn exotic_subdep_help_shows_chain_and_fix() {
    let err = Error::BlockedExoticSubdep(Box::new(ExoticSubdepDetails {
        name: "xlsx".into(),
        spec: "https://cdn.sheetjs.com/xlsx-0.20.3.tgz".into(),
        parent: "some-pkg@1.0.0".into(),
        ancestors: vec![("some-pkg".into(), "1.0.0".into())],
        importer: ".".into(),
    }));
    let help = err.help().expect("help set").to_string();
    assert!(help.contains("chain: some-pkg@1.0.0 > xlsx"));
    assert!(help.contains("an override for `xlsx`"));
    assert!(help.contains("config set blockExoticSubdeps false`"));
}

#[test]
fn test_version_satisfies() {
    assert!(version_satisfies("4.17.21", "^4.17.0"));
    assert!(version_satisfies("4.17.21", "^4.0.0"));
    assert!(!version_satisfies("3.10.0", "^4.0.0"));
    assert!(version_satisfies("1.0.0", ">=1.0.0"));
    assert!(version_satisfies("2.0.0", ">=1.0.0 <3.0.0"));
}

#[test]
fn test_version_satisfies_exact() {
    assert!(version_satisfies("1.0.0", "1.0.0"));
    assert!(!version_satisfies("1.0.1", "1.0.0"));
}

#[test]
fn test_version_satisfies_tilde() {
    assert!(version_satisfies("1.2.3", "~1.2.0"));
    assert!(version_satisfies("1.2.9", "~1.2.0"));
    assert!(!version_satisfies("1.3.0", "~1.2.0"));
}

#[test]
fn test_version_satisfies_star() {
    assert!(version_satisfies("1.0.0", "*"));
    assert!(version_satisfies("99.99.99", "*"));
}

#[test]
fn test_version_satisfies_invalid() {
    assert!(!version_satisfies("notaversion", "^1.0.0"));
    assert!(!version_satisfies("1.0.0", "notarange"));
}

#[test]
fn test_version_satisfies_empty_range_is_any() {
    // `hashring@0.0.8` in the wild declares `"bisection": ""`.
    // npm / pnpm / yarn treat empty and whitespace-only ranges as
    // `"*"`; aube must match.
    assert!(version_satisfies("0.0.3", ""));
    assert!(version_satisfies("99.99.99", ""));
    assert!(version_satisfies("1.2.3", "   "));
}

#[test]
fn dependency_policy_default_blocks_exotic_subdeps() {
    assert!(DependencyPolicy::default().block_exotic_subdeps);
}

#[test]
fn exotic_subdeps_from_local_parents_are_allowed() {
    let task = ResolveTask {
        name: "xlsx".to_string(),
        range: "https://cdn.sheetjs.com/xlsx-0.20.3/xlsx-0.20.3.tgz".to_string(),
        declared: None,
        dep_type: DepType::Production,
        is_root: false,
        parent: Some("pi-web-ui@file+abc123".to_string()),
        importer: ".".to_string(),
        original_specifier: None,
        lockfile_override_specifier: None,
        real_name: None,
        ancestors: Arc::from([]),
        blocks: Blocks::default(),
        range_from_override: false,
        auto_peer: false,
        is_locked: false,
        registry: None,
        names_registry: false,
        override_decided: false,
    };
    let mut resolved = BTreeMap::new();
    resolved.insert(
        "pi-web-ui@file+abc123".to_string(),
        LockedPackage {
            name: "pi-web-ui".to_string(),
            version: "0.68.1".to_string(),
            dep_path: "pi-web-ui@file+abc123".to_string(),
            local_source: Some(LocalSource::Directory(PathBuf::from("packages/web-ui"))),
            ..Default::default()
        },
    );

    assert!(!should_block_exotic_subdep(&task, &resolved, true));
}

#[test]
fn exotic_subdeps_from_unknown_parents_stay_blocked() {
    let task = ResolveTask {
        name: "xlsx".to_string(),
        range: "https://cdn.sheetjs.com/xlsx-0.20.3/xlsx-0.20.3.tgz".to_string(),
        declared: None,
        dep_type: DepType::Production,
        is_root: false,
        parent: Some("pi-web-ui@file+missing".to_string()),
        importer: ".".to_string(),
        original_specifier: None,
        lockfile_override_specifier: None,
        real_name: None,
        ancestors: Arc::from([]),
        blocks: Blocks::default(),
        range_from_override: false,
        auto_peer: false,
        is_locked: false,
        registry: None,
        names_registry: false,
        override_decided: false,
    };

    assert!(should_block_exotic_subdep(&task, &BTreeMap::new(), true));
}

#[test]
fn exotic_subdeps_from_registry_parents_stay_blocked() {
    let task = ResolveTask {
        name: "xlsx".to_string(),
        range: "https://cdn.sheetjs.com/xlsx-0.20.3/xlsx-0.20.3.tgz".to_string(),
        declared: None,
        dep_type: DepType::Production,
        is_root: false,
        parent: Some("pi-web-ui@0.68.1".to_string()),
        importer: ".".to_string(),
        original_specifier: None,
        lockfile_override_specifier: None,
        real_name: None,
        ancestors: Arc::from([]),
        blocks: Blocks::default(),
        range_from_override: false,
        auto_peer: false,
        is_locked: false,
        registry: None,
        names_registry: false,
        override_decided: false,
    };
    let mut resolved = BTreeMap::new();
    resolved.insert(
        "pi-web-ui@0.68.1".to_string(),
        LockedPackage {
            name: "pi-web-ui".to_string(),
            version: "0.68.1".to_string(),
            dep_path: "pi-web-ui@0.68.1".to_string(),
            ..Default::default()
        },
    );

    assert!(should_block_exotic_subdep(&task, &resolved, true));
}

#[test]
fn strip_alias_prefix_extracts_version_tail() {
    assert_eq!(strip_alias_prefix("npm:bar@1.2.3"), "1.2.3");
    assert_eq!(
        strip_alias_prefix("npm:@descript/immer@6.0.9-patched.1"),
        "6.0.9-patched.1"
    );
    assert_eq!(strip_alias_prefix("jsr:@std/fmt@1.0.0"), "1.0.0");
    assert_eq!(strip_alias_prefix("^1.2.3"), "^1.2.3");
    // Edge cases: alias without a version tail falls through.
    assert_eq!(strip_alias_prefix("npm:bar"), "bar");
    assert_eq!(strip_alias_prefix("jsr:^1.0.0"), "^1.0.0");
}

#[test]
fn a_range_keyed_override_leaves_an_aliased_dependency_alone() {
    use override_rule::{OverrideSelection, compile};
    // The alias names a fork, whose versions the range says nothing about.
    // Regression for #174.
    let mut raw = OverrideMap::new();
    raw.insert("immer@>=7.0.0 <9.0.6".to_string(), "11.1.4".to_string());
    let rules = compile(&raw);
    let above = Above {
        parents: &[],
        blocks: &Blocks::default(),
    };
    let pick = |spec| {
        let declared = override_rule::Declared::new("immer", spec, None);
        OverrideSelection::CURRENT.pick(&rules, declared, above)
    };
    assert_eq!(pick("npm:@descript/immer@6.0.9-patched.1"), None);
    assert_eq!(pick("npm:@descript/immer@8.0.0"), None);
    assert_eq!(pick("^8.0.0"), Some("11.1.4"));
}

#[test]
fn package_extension_selector_matches_scoped_and_versioned_names() {
    assert!(package_selector_matches(
        "@scope/pkg@^1",
        "@scope/pkg",
        "1.2.3"
    ));
    assert!(package_selector_matches("plain", "plain", "9.0.0"));
    assert!(!package_selector_matches(
        "@scope/pkg@^2",
        "@scope/pkg",
        "1.2.3"
    ));
}

#[test]
fn package_extension_selector_matches_wildcard_on_unparseable_version() {
    // A `name@*` selector must match even when the version isn't valid
    // semver — git/tarball packages can carry odd version strings, and
    // `*` means "any version" regardless. Regression guard for
    // packageExtensions targeting git deps (e.g. injecting a runtime
    // connector into a github: package) being silently skipped.
    assert!(package_selector_matches("host@*", "host", "not-a-semver"));
    assert!(package_selector_matches("host@*", "host", "2.59.3"));
    assert!(package_selector_matches("host", "host", "whatever-ref"));
    assert!(!package_selector_matches("host@*", "other", "1.0.0"));
}

#[test]
fn package_extensions_merge_dependency_maps() {
    let mut pkg = make_version("host", "1.0.0");
    let extension = PackageExtension {
        selector: "host@1".to_string(),
        dependencies: [("missing".to_string(), "^2.0.0".to_string())]
            .into_iter()
            .collect(),
        optional_dependencies: BTreeMap::new(),
        peer_dependencies: [("peer".to_string(), "^3.0.0".to_string())]
            .into_iter()
            .collect(),
        peer_dependencies_meta: [(
            "peer".to_string(),
            aube_registry::PeerDepMeta { optional: true },
        )]
        .into_iter()
        .collect(),
        ..Default::default()
    };

    apply_package_extensions(&mut pkg, &[extension]);

    assert_eq!(pkg.dependencies.get("missing").unwrap(), "^2.0.0");
    assert_eq!(pkg.peer_dependencies.get("peer").unwrap(), "^3.0.0");
    assert!(pkg.peer_dependencies_meta.get("peer").unwrap().optional);
}

#[test]
fn package_extensions_do_not_overwrite_existing_dependency_maps() {
    let mut pkg = make_version("host", "1.0.0");
    pkg.dependencies
        .insert("dep".to_string(), "^1.0.0".to_string());
    pkg.optional_dependencies
        .insert("optional".to_string(), "^2.0.0".to_string());
    pkg.peer_dependencies
        .insert("peer".to_string(), "^3.0.0".to_string());
    pkg.peer_dependencies_meta.insert(
        "peer".to_string(),
        aube_registry::PeerDepMeta { optional: false },
    );

    let extension = PackageExtension {
        selector: "host".to_string(),
        dependencies: [
            ("dep".to_string(), "^9.0.0".to_string()),
            ("missing".to_string(), "^4.0.0".to_string()),
        ]
        .into_iter()
        .collect(),
        optional_dependencies: [
            ("optional".to_string(), "^9.0.0".to_string()),
            ("missing-optional".to_string(), "^5.0.0".to_string()),
        ]
        .into_iter()
        .collect(),
        peer_dependencies: [
            ("peer".to_string(), "^9.0.0".to_string()),
            ("missing-peer".to_string(), "^6.0.0".to_string()),
        ]
        .into_iter()
        .collect(),
        peer_dependencies_meta: [
            (
                "peer".to_string(),
                aube_registry::PeerDepMeta { optional: true },
            ),
            (
                "missing-peer".to_string(),
                aube_registry::PeerDepMeta { optional: true },
            ),
        ]
        .into_iter()
        .collect(),
        ..Default::default()
    };

    apply_package_extensions(&mut pkg, &[extension]);

    assert_eq!(pkg.dependencies.get("dep").unwrap(), "^1.0.0");
    assert_eq!(pkg.dependencies.get("missing").unwrap(), "^4.0.0");
    assert_eq!(pkg.optional_dependencies.get("optional").unwrap(), "^2.0.0");
    assert_eq!(
        pkg.optional_dependencies.get("missing-optional").unwrap(),
        "^5.0.0"
    );
    assert_eq!(pkg.peer_dependencies.get("peer").unwrap(), "^3.0.0");
    assert_eq!(pkg.peer_dependencies.get("missing-peer").unwrap(), "^6.0.0");
    assert!(!pkg.peer_dependencies_meta.get("peer").unwrap().optional);
    assert!(
        pkg.peer_dependencies_meta
            .get("missing-peer")
            .unwrap()
            .optional
    );
}

#[test]
fn allowed_deprecated_versions_match_package_ranges() {
    let allowed = [("old".to_string(), "<2".to_string())]
        .into_iter()
        .collect();

    assert!(is_deprecation_allowed("old", "1.9.0", &allowed));
    assert!(!is_deprecation_allowed("old", "2.0.0", &allowed));
    assert!(!is_deprecation_allowed("other", "1.0.0", &allowed));
}

#[test]
fn test_dep_path_for() {
    assert_eq!(dep_path_for("lodash", "4.17.21"), "lodash@4.17.21");
    assert_eq!(dep_path_for("@babel/core", "7.24.0"), "@babel/core@7.24.0");
}

pub(crate) fn make_version(name: &str, version: &str) -> VersionMetadata {
    VersionMetadata {
        name: name.to_string(),
        version: version.to_string(),
        dependencies: BTreeMap::new(),
        dev_dependencies: BTreeMap::new(),
        peer_dependencies: BTreeMap::new(),
        peer_dependencies_meta: BTreeMap::new(),
        optional_dependencies: BTreeMap::new(),
        bundled_dependencies: None,
        dist: Some(Dist {
            tarball: format!("https://registry.npmjs.org/{name}/-/{name}-{version}.tgz"),
            integrity: Some(format!("sha512-fake-{name}-{version}")),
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

pub(crate) fn make_packument(name: &str, versions: &[&str], latest: &str) -> Packument {
    let mut ver_map = BTreeMap::new();
    for v in versions {
        ver_map.insert(v.to_string(), make_version(name, v));
    }
    let mut dist_tags = BTreeMap::new();
    dist_tags.insert("latest".to_string(), latest.to_string());
    Packument {
        name: name.to_string(),
        modified: None,
        versions: ver_map,
        dist_tags,
        time: BTreeMap::new(),
    }
}

#[test]
fn test_pick_version_highest_match() {
    // `latest=2.0.0` does NOT satisfy `^1.0.0` (`<2.0.0`), so the
    // dist-tag preference doesn't apply and we fall through to the
    // strictly-highest version inside the range — 1.2.0.
    let packument = make_packument("foo", &["1.0.0", "1.1.0", "1.2.0", "2.0.0"], "2.0.0");
    let result = pick_version(
        &packument,
        "^1.0.0",
        None,
        false,
        None,
        None,
        false,
        |_, _| false,
    )
    .unwrap();
    assert_eq!(result.version, "1.2.0");
}

/// Ranges are read as npm reads them, so the pick is npm's and pnpm's. The
/// `node_semver` crate alone reads `<=6` as `<=6.0.0-0`, leaving out every
/// stable 6.x, and reads two comparators that cannot both hold as either.
#[test]
fn test_pick_version_reads_ranges_as_npm_does() {
    let packument = make_packument(
        "semver",
        &["5.7.3", "6.0.0", "6.1.3", "6.2.0", "6.3.2", "7.8.0"],
        "7.8.0",
    );
    let pick = |range: &str| match pick_version(
        &packument,
        range,
        None,
        false,
        None,
        None,
        false,
        |_, _| false,
    ) {
        PickResult::Found(meta) => meta.version.clone(),
        other => format!("{other:?}"),
    };
    // Every verdict is npm `semver` 7.8.6's `maxSatisfying`.
    assert_eq!(pick("<=6"), "6.3.2");
    assert_eq!(pick("<=6.2"), "6.2.0");
    assert_eq!(pick("<=6.x"), "6.3.2");
    assert_eq!(pick(">=6.3 <=6.2 || 5.7.3"), "5.7.3");
    assert_eq!(pick(">=7 <6"), "NoMatch");
    assert!(crate::semver_util::version_satisfies("6.3.2", "<=6"));
    assert!(!crate::semver_util::version_satisfies(
        "6.1.3",
        ">=6.3 <=6.2 || 5.7.3"
    ));
}

#[test]
fn test_pick_version_prefers_dist_tag_latest_when_in_range() {
    // npm/pnpm parity: when `dist-tags.latest` falls inside the
    // user's range, return the publisher's tagged build instead of
    // the highest version — the publisher used `latest` to anchor
    // the canonical install; a stray higher version inside the
    // range (hotfix on an old line, withdrawn experimental publish,
    // mid-rollback intermediary) shouldn't silently win.
    //
    // Regression for the pnpm_update.bats `add_dist_tag latest 100.0.0
    // -> aube add foo@^100.0.0` flow, which expects the lockfile to
    // pin 100.0.0 even though 100.1.0 is available.
    let packument = make_packument("foo", &["1.0.0", "1.1.0", "1.2.0"], "1.0.0");
    let result = pick_version(
        &packument,
        "^1.0.0",
        None,
        false,
        None,
        None,
        false,
        |_, _| false,
    )
    .unwrap();
    assert_eq!(result.version, "1.0.0");
}

#[test]
fn test_pick_version_falls_through_when_latest_outside_range() {
    // `latest=2.0.0` is outside the user's `^1.0.0`, so the dist-tag
    // preference is a no-op; the strictly-highest matching version
    // (1.1.0) wins.
    let packument = make_packument("foo", &["1.0.0", "1.1.0", "2.0.0"], "2.0.0");
    let result = pick_version(
        &packument,
        "^1.0.0",
        None,
        false,
        None,
        None,
        false,
        |_, _| false,
    )
    .unwrap();
    assert_eq!(result.version, "1.1.0");
}

/// As in npm, pnpm, and Bun 1.5.
#[test]
fn a_star_takes_the_prerelease_that_latest_names() {
    let releases = ["0.9.0", "1.0.0-rc.1"];
    let pick = |range, versions: &[&str], latest, locked, lowest| {
        let packument = make_packument("foo", versions, latest);
        let exempt = |_: &str, _: Option<&node_semver::Version>| false;
        let result = pick_version(&packument, range, locked, lowest, None, None, false, exempt);
        match result {
            PickResult::Found(it) => it.version.clone(),
            other => format!("{other:?}"),
        }
    };
    for range in ["*", ""] {
        let pick = |versions, latest, locked| pick(range, versions, latest, locked, false);
        assert_eq!(pick(&releases[1..], "1.0.0-rc.1", None), "1.0.0-rc.1");
        assert_eq!(pick(&releases, "1.0.0-rc.1", None), "1.0.0-rc.1");
        assert_eq!(pick(&releases, "0.9.0", None), "0.9.0");
        // A tag that is left from a version that is gone.
        assert_eq!(pick(&releases, "1.0.0-rc.2", None), "0.9.0");
        // The locked one still fits.
        assert_eq!(pick(&releases, "1.0.0-rc.1", Some("0.9.0")), "0.9.0");
    }
    assert_eq!(pick("*", &releases, "1.0.0-rc.1", None, true), "0.9.0");
    assert_eq!(pick(">=0", &releases, "1.0.0-rc.1", None, false), "0.9.0");

    for (versions, version) in [(&releases[..], "0.9.0"), (&releases[1..], "1.0.0-rc.1")] {
        let mut packument = make_packument("foo", versions, "1.0.0-rc.1");
        deprecate(&mut packument, "1.0.0-rc.1", "Gone");
        let exempt = |_: &str, _: Option<&node_semver::Version>| false;
        let result = pick_version(&packument, "*", None, false, None, None, false, exempt);
        assert_eq!(result.unwrap().version, version);
    }

    // The release age counts for it as it does for the tag. A release goes by the range.
    let fresh = make_timed_packument("foo", &["1.0.0-rc.1"], &["1.0.0-rc.2"], "1.0.0-rc.2");
    assert_eq!(pick_gated(&fresh, "*", true).unwrap().version, "1.0.0-rc.1");
    let fresh = make_timed_packument("foo", &[], &["1.0.0", "1.1.0"], "1.1.0");
    assert_eq!(pick_gated(&fresh, "*", false).unwrap().version, "1.0.0");
}

/// Mark `version` deprecated in an already-built test packument.
fn deprecate(packument: &mut Packument, version: &str, reason: &str) {
    packument
        .versions
        .get_mut(version)
        .expect("version present in test packument")
        .deprecated = Some(reason.to_string());
}

#[test]
fn test_pick_version_skips_deprecated_when_range_admits_another() {
    // Real case: `codemirror@6.65.7` is an accidentally mis-tagged
    // republish of `5.65.7`, so it sorts above every genuine 6.x.
    // A plain highest-satisfying scan hands it to anyone whose range
    // reaches past `dist-tags.latest`; pnpm re-picks among the
    // non-deprecated versions instead.
    let mut packument = make_packument("foo", &["1.0.0", "1.1.0", "1.99.0", "2.0.0"], "2.0.0");
    deprecate(&mut packument, "1.99.0", "mis-tagged instance of 0.99.0");
    let result = pick_version(
        &packument,
        "^1.0.0",
        None,
        false,
        None,
        None,
        false,
        |_, _| false,
    )
    .unwrap();
    assert_eq!(result.version, "1.1.0");
}

#[test]
fn test_pick_version_keeps_deprecated_when_nothing_else_matches() {
    // The deprecation preference is a tiebreak, not a filter: a range
    // that only reaches deprecated versions still resolves.
    let mut packument = make_packument("foo", &["1.0.0", "1.1.0", "2.0.0"], "2.0.0");
    deprecate(&mut packument, "1.0.0", "unsupported");
    deprecate(&mut packument, "1.1.0", "unsupported");
    let result = pick_version(
        &packument,
        "^1.0.0",
        None,
        false,
        None,
        None,
        false,
        |_, _| false,
    )
    .unwrap();
    assert_eq!(result.version, "1.1.0");
}

#[test]
fn test_pick_version_passes_a_deprecated_latest_while_the_range_admits_another() {
    let mut packument = make_packument("foo", &["1.0.0", "1.1.0", "1.2.0"], "1.1.0");
    deprecate(&mut packument, "1.1.0", "use bar");
    deprecate(&mut packument, "1.2.0", "use bar");
    let pick = |packument: &Packument, range: &str| {
        let never_exempt = |_: &str, _: Option<&node_semver::Version>| false;
        let picked = pick_version(
            packument,
            range,
            None,
            false,
            None,
            None,
            false,
            never_exempt,
        );
        picked.unwrap().version.clone()
    };
    assert_eq!(pick(&packument, "^1.0.0"), "1.0.0");
    assert_eq!(pick(&packument, "latest"), "1.1.0");
    // Where every version is deprecated, the tag decides again.
    deprecate(&mut packument, "1.0.0", "use bar");
    assert_eq!(pick(&packument, "^1.0.0"), "1.1.0");
}

#[test]
fn test_pick_version_lowest_skips_deprecated_floor() {
    // TimeBased mode picks the floor of the range, but a deprecated
    // floor is no safer than a live one — take the lowest version the
    // publisher hasn't withdrawn.
    let mut packument = make_packument("foo", &["1.0.0", "1.1.0", "1.2.0"], "1.2.0");
    deprecate(&mut packument, "1.0.0", "critical bug, upgrade");
    let result = pick_version(
        &packument,
        "^1.0.0",
        None,
        true,
        None,
        None,
        false,
        |_, _| false,
    )
    .unwrap();
    assert_eq!(result.version, "1.1.0");
}

#[test]
fn test_pick_version_lowest_ignores_dist_tag_preference() {
    // TimeBased mode (`pick_lowest=true`) wants the floor of the
    // range, not whatever the publisher tagged latest. Confirm the
    // dist-tag preference is suppressed when pick_lowest is set.
    let packument = make_packument("foo", &["1.0.0", "1.1.0", "1.2.0"], "1.2.0");
    let result = pick_version(
        &packument,
        "^1.0.0",
        None,
        true,
        None,
        None,
        false,
        |_, _| false,
    )
    .unwrap();
    assert_eq!(result.version, "1.0.0");
}

#[test]
fn test_pick_version_exact() {
    let packument = make_packument("foo", &["1.0.0", "1.1.0"], "1.1.0");
    let result = pick_version(
        &packument,
        "1.0.0",
        None,
        false,
        None,
        None,
        false,
        |_, _| false,
    )
    .unwrap();
    assert_eq!(result.version, "1.0.0");
}

#[test]
fn test_pick_version_no_match() {
    let packument = make_packument("foo", &["1.0.0", "1.1.0"], "1.1.0");
    let result = pick_version(
        &packument,
        "^2.0.0",
        None,
        false,
        None,
        None,
        false,
        |_, _| false,
    );
    assert!(matches!(result, PickResult::NoMatch));
}

#[test]
fn test_pick_version_strict_distinguishes_age_gate_from_no_match() {
    // A version satisfies the range but is filtered by the cutoff.
    // Strict mode should report `AgeGated`, not `NoMatch`, so the
    // caller can surface a meaningful error message.
    let mut packument = make_packument("foo", &["1.0.0", "1.1.0"], "1.1.0");
    packument
        .time
        .insert("1.0.0".into(), "2024-01-01T00:00:00.000Z".into());
    packument
        .time
        .insert("1.1.0".into(), "2024-06-01T00:00:00.000Z".into());
    let cutoff = "2020-01-01T00:00:00.000Z";
    let result = pick_version(
        &packument,
        "^1.0.0",
        None,
        false,
        Some(cutoff),
        None,
        true,
        |_, _| false,
    );
    assert!(matches!(result, PickResult::AgeGated(AgeGateCause::TooNew)));

    // No version satisfies the range at all → still NoMatch even
    // in strict mode.
    let result = pick_version(
        &packument,
        "^9.0.0",
        None,
        false,
        Some(cutoff),
        None,
        true,
        |_, _| false,
    );
    assert!(matches!(result, PickResult::NoMatch));
}

#[test]
fn test_pick_version_prefers_locked() {
    let packument = make_packument("foo", &["1.0.0", "1.1.0", "1.2.0"], "1.2.0");
    let result = pick_version(
        &packument,
        "^1.0.0",
        Some("1.1.0"),
        false,
        None,
        None,
        false,
        |_, _| false,
    )
    .unwrap();
    assert_eq!(result.version, "1.1.0");
}

#[test]
fn classify_regime_hard_frozen_when_higher_minor_in_same_major() {
    // Picking 1.0.0 while 1.1.0 / 1.2.0 exist: the same-major line has
    // moved on, so history below is settled — a refetch can't surface a
    // newer satisfying answer for `~1.0`.
    use crate::semver_util::{Regime, classify_regime};
    let packument = make_packument("foo", &["1.0.0", "1.1.0", "1.2.0", "2.0.0"], "2.0.0");
    assert_eq!(classify_regime(&packument, "1.0.0"), Regime::HardFrozen);
}

#[test]
fn classify_regime_soft_frozen_when_only_higher_major_exists() {
    // Picking the top of the 1.x line while a 2.x exists: no higher
    // minor in-major, but a whole newer major — maintenance line.
    use crate::semver_util::{Regime, classify_regime};
    let packument = make_packument("foo", &["1.0.0", "1.2.0", "2.0.0", "2.1.0"], "2.1.0");
    assert_eq!(classify_regime(&packument, "1.2.0"), Regime::SoftFrozen);
}

#[test]
fn classify_regime_current_at_the_frontier() {
    // Picking the highest stable version: nothing newer is visible, so
    // a newer upstream publish the offline seed can't see is possible.
    use crate::semver_util::{Regime, classify_regime};
    let packument = make_packument("foo", &["1.0.0", "1.1.0", "1.2.0"], "1.2.0");
    assert_eq!(classify_regime(&packument, "1.2.0"), Regime::Current);
}

#[test]
fn classify_regime_ignores_prereleases() {
    // A dangling `2.0.0-rc.1` must not make a stable 1.x pick look
    // soft-frozen, nor should it count as a higher major: the frontier
    // for regime purposes is the highest *stable* release.
    use crate::semver_util::{Regime, classify_regime};
    let packument = make_packument("foo", &["1.0.0", "1.1.0", "2.0.0-rc.1"], "1.1.0");
    assert_eq!(classify_regime(&packument, "1.1.0"), Regime::Current);
}

#[test]
fn classify_regime_unparseable_pick_is_current() {
    // Total + conservative: an unparseable pick can't be proven frozen,
    // so it defaults to Current (keeps the freshness gate).
    use crate::semver_util::{Regime, classify_regime};
    let packument = make_packument("foo", &["1.0.0"], "1.0.0");
    assert_eq!(
        classify_regime(&packument, "not-a-version"),
        Regime::Current
    );
}

#[test]
fn range_resolves_via_dist_tag_detection() {
    use crate::semver_util::range_resolves_via_dist_tag;
    let mut packument = make_packument("foo", &["1.0.0", "2.0.0"], "2.0.0");
    packument
        .dist_tags
        .insert("next".to_string(), "2.0.0".to_string());

    // Dist-tags: `latest` (always, even absent the tag) + any tag the
    // packument carries.
    assert!(range_resolves_via_dist_tag(&packument, "latest"));
    assert!(range_resolves_via_dist_tag(&packument, "next"));
    // Semver ranges are never dist-tags.
    assert!(!range_resolves_via_dist_tag(&packument, "^1.0.0"));
    assert!(!range_resolves_via_dist_tag(&packument, "1.2.3"));
    assert!(!range_resolves_via_dist_tag(&packument, "*"));
    // An unknown bareword that isn't a published tag is not a dist-tag
    // (pick_version returns NoMatch for it; it must not force a refetch).
    assert!(!range_resolves_via_dist_tag(&packument, "beta"));
    // Protocol-shaped specs are never tags (dependency-confusion guard).
    assert!(!range_resolves_via_dist_tag(&packument, "workspace:*"));
    assert!(!range_resolves_via_dist_tag(&packument, "evil:steal"));
}

#[test]
fn test_pick_version_locked_out_of_range() {
    let packument = make_packument("foo", &["1.0.0", "2.0.0"], "2.0.0");
    // Locked version doesn't satisfy range, should pick highest match
    let result = pick_version(
        &packument,
        "^2.0.0",
        Some("1.0.0"),
        false,
        None,
        None,
        false,
        |_, _| false,
    )
    .unwrap();
    assert_eq!(result.version, "2.0.0");
}

#[test]
fn test_pick_version_dist_tag() {
    let packument = make_packument("foo", &["1.0.0", "2.0.0-beta.1"], "1.0.0");
    let result = pick_version(
        &packument,
        "latest",
        None,
        false,
        None,
        None,
        false,
        |_, _| false,
    )
    .unwrap();
    assert_eq!(result.version, "1.0.0");
}

#[test]
fn test_pick_version_lowest_picks_smallest_satisfying() {
    let packument = make_packument("foo", &["1.0.0", "1.1.0", "1.2.0", "2.0.0"], "2.0.0");
    let result = pick_version(
        &packument,
        "^1.0.0",
        None,
        true,
        None,
        None,
        false,
        |_, _| false,
    )
    .unwrap();
    assert_eq!(result.version, "1.0.0");
}

#[test]
fn test_pick_version_cutoff_filters_future_versions() {
    let mut packument = make_packument("foo", &["1.0.0", "1.1.0", "1.2.0"], "1.2.0");
    packument
        .time
        .insert("1.0.0".into(), "2020-01-01T00:00:00.000Z".into());
    packument
        .time
        .insert("1.1.0".into(), "2021-01-01T00:00:00.000Z".into());
    packument
        .time
        .insert("1.2.0".into(), "2023-01-01T00:00:00.000Z".into());
    // Highest pick, but cutoff forbids 1.2.0 → fall back to 1.1.0.
    let cutoff = "2022-06-01T00:00:00.000Z";
    let result = pick_version(
        &packument,
        "^1.0.0",
        None,
        false,
        Some(cutoff),
        None,
        false,
        |_, _| false,
    )
    .unwrap();
    assert_eq!(result.version, "1.1.0");
}

#[test]
fn test_pick_version_lenient_falls_back_to_lowest_when_cutoff_excludes_all() {
    // Mirrors pnpm's lenient `pickPackageFromMetaUsingTime`: when
    // every satisfying version is younger than the cutoff, fall
    // back to the lowest satisfying version (ignoring the cutoff).
    let mut packument = make_packument("foo", &["1.0.0", "1.1.0", "1.2.0"], "1.2.0");
    packument
        .time
        .insert("1.0.0".into(), "2024-01-01T00:00:00.000Z".into());
    packument
        .time
        .insert("1.1.0".into(), "2024-06-01T00:00:00.000Z".into());
    packument
        .time
        .insert("1.2.0".into(), "2025-01-01T00:00:00.000Z".into());
    let cutoff = "2020-01-01T00:00:00.000Z";
    let result = pick_version(
        &packument,
        "^1.0.0",
        None,
        false,
        Some(cutoff),
        None,
        false,
        |_, _| false,
    )
    .unwrap();
    assert_eq!(result.version, "1.0.0");
}

#[test]
fn test_pick_version_strict_returns_age_gated_when_cutoff_excludes_all() {
    let mut packument = make_packument("foo", &["1.0.0", "1.1.0"], "1.1.0");
    packument
        .time
        .insert("1.0.0".into(), "2024-01-01T00:00:00.000Z".into());
    packument
        .time
        .insert("1.1.0".into(), "2024-06-01T00:00:00.000Z".into());
    let cutoff = "2020-01-01T00:00:00.000Z";
    let result = pick_version(
        &packument,
        "^1.0.0",
        None,
        false,
        Some(cutoff),
        None,
        true,
        |_, _| false,
    );
    assert!(matches!(result, PickResult::AgeGated(AgeGateCause::TooNew)));
}

#[test]
fn test_pick_version_age_exempt_waves_version_past_cutoff() {
    let mut packument = make_packument("foo", &["1.0.0", "1.1.0"], "1.1.0");
    packument
        .time
        .insert("1.0.0".into(), "2024-01-01T00:00:00.000Z".into());
    packument
        .time
        .insert("1.1.0".into(), "2024-06-01T00:00:00.000Z".into());
    let cutoff = "2020-01-01T00:00:00.000Z";
    // Exempting every version (as a name-only / glob rule does) lets the
    // otherwise age-gated highest version through instead of failing.
    let result = pick_version(
        &packument,
        "^1.0.0",
        None,
        false,
        Some(cutoff),
        None,
        true,
        |_, _| true,
    );
    assert_eq!(result.unwrap().version, "1.1.0");
}

#[test]
fn test_pick_version_age_exempt_still_blocked_by_time_cutoff() {
    // `minimumReleaseAgeExclude` relaxes only the minimumReleaseAge
    // age-gate, never the time-based resolution wall. Even with every
    // version exempt, the time-based `exempt_cutoff` still forbids
    // versions published after it — 1.1.0 (2024-06) is past the wall,
    // so the pick falls back to 1.0.0 (2024-01).
    let mut packument = make_packument("foo", &["1.0.0", "1.1.0"], "1.1.0");
    packument
        .time
        .insert("1.0.0".into(), "2024-01-01T00:00:00.000Z".into());
    packument
        .time
        .insert("1.1.0".into(), "2024-06-01T00:00:00.000Z".into());
    // `cutoff` is the merged min(minimumReleaseAge, time-based); the
    // exclude relaxes the minimumReleaseAge leg, but the time-based wall
    // (`exempt_cutoff`) stays in force for exempt versions.
    let cutoff = "2020-01-01T00:00:00.000Z";
    let exempt_cutoff = "2024-03-01T00:00:00.000Z";
    let result = pick_version(
        &packument,
        "^1.0.0",
        None,
        false,
        Some(cutoff),
        Some(exempt_cutoff),
        false,
        |_, _| true,
    );
    assert_eq!(result.unwrap().version, "1.0.0");
}

#[test]
fn test_pick_version_age_exempt_time_cutoff_age_gates_in_strict_mode() {
    // When the time-based wall excludes every satisfying version, even a
    // fully-exempt package hard-fails in strict mode — the exclude
    // cannot punch through the time-based wall.
    let mut packument = make_packument("foo", &["1.0.0", "1.1.0"], "1.1.0");
    packument
        .time
        .insert("1.0.0".into(), "2024-01-01T00:00:00.000Z".into());
    packument
        .time
        .insert("1.1.0".into(), "2024-06-01T00:00:00.000Z".into());
    let cutoff = "2020-01-01T00:00:00.000Z";
    let exempt_cutoff = "2023-01-01T00:00:00.000Z";
    let result = pick_version(
        &packument,
        "^1.0.0",
        None,
        false,
        Some(cutoff),
        Some(exempt_cutoff),
        true,
        |_, _| true,
    );
    assert!(matches!(result, PickResult::AgeGated(AgeGateCause::TooNew)));
}

#[test]
fn test_pick_version_lenient_fallback_respects_time_cutoff() {
    // The lenient (non-strict) fallback bypasses the minimumReleaseAge
    // gate but must NOT bypass the time-based wall. With every
    // satisfying version past `exempt_cutoff`, even non-strict mode
    // age-gates instead of silently returning a walled-off version
    // through the fallback path.
    let mut packument = make_packument("foo", &["1.0.0", "1.1.0"], "1.1.0");
    packument
        .time
        .insert("1.0.0".into(), "2024-01-01T00:00:00.000Z".into());
    packument
        .time
        .insert("1.1.0".into(), "2024-06-01T00:00:00.000Z".into());
    let cutoff = "2020-01-01T00:00:00.000Z";
    let exempt_cutoff = "2023-01-01T00:00:00.000Z";
    let result = pick_version(
        &packument,
        "^1.0.0",
        None,
        false,
        Some(cutoff),
        Some(exempt_cutoff),
        false,
        |_, _| true,
    );
    assert!(matches!(result, PickResult::AgeGated(AgeGateCause::TooNew)));
}

#[test]
fn test_pick_version_minimum_release_age_exclude_version_union() {
    // pnpm supports `name@v1 || v2` in minimumReleaseAgeExclude: only
    // the listed exact versions skip the age gate, not the whole
    // package. Regression for the bug where a version-pinned entry was
    // stored as a literal string and compared against the bare package
    // name, so it never matched and was silently dropped.
    let mut packument = make_packument("axios", &["0.18.1", "0.21.1", "1.0.0"], "1.0.0");
    packument
        .time
        .insert("0.18.1".into(), "2024-01-01T00:00:00.000Z".into());
    packument
        .time
        .insert("0.21.1".into(), "2024-06-01T00:00:00.000Z".into());
    packument
        .time
        .insert("1.0.0".into(), "2025-01-01T00:00:00.000Z".into());
    // Cutoff is BEFORE every version, so absent an exclude the strict
    // gate rejects them all.
    let cutoff = "2020-01-01T00:00:00.000Z";
    let (rules, errs) = crate::trust::PackageVersionPolicy::parse_lossy(["axios@0.18.1 || 0.21.1"]);
    assert!(errs.is_empty(), "union pattern parses cleanly");
    let is_age_exempt = |ver: &str, parsed: Option<&node_semver::Version>| match parsed {
        Some(v) => rules.matches("axios", v),
        None => node_semver::Version::parse(ver)
            .map(|v| rules.matches("axios", &v))
            .unwrap_or_else(|_| rules.matches_name_only("axios")),
    };

    // 0.21.1 is excluded → it clears the gate and, being the highest
    // excluded version, is picked even in strict mode.
    let result = pick_version(
        &packument,
        ">=0.18.0",
        None,
        false,
        Some(cutoff),
        None,
        true,
        is_age_exempt,
    )
    .unwrap();
    assert_eq!(
        result.version, "0.21.1",
        "an excluded version bypasses the age gate"
    );

    // 1.0.0 is NOT on the exclude list, so restricting the range to it
    // alone leaves every candidate age-gated → strict mode rejects.
    let result = pick_version(
        &packument,
        "^1.0.0",
        None,
        false,
        Some(cutoff),
        None,
        true,
        is_age_exempt,
    );
    assert!(
        matches!(result, PickResult::AgeGated(AgeGateCause::TooNew)),
        "a version not on the exclude list stays age-gated"
    );
}

#[test]
fn test_pick_version_minimum_release_age_exclude_name_only() {
    // A name-only exclude entry (`lodash`) exempts every version of the
    // package — the original behavior. (In the resolver the whole-package
    // exemption is applied by disabling the cutoff upstream; here we
    // verify the matcher itself treats every version as excluded.)
    let mut packument = make_packument("lodash", &["4.17.20", "4.17.21"], "4.17.21");
    packument
        .time
        .insert("4.17.20".into(), "2024-01-01T00:00:00.000Z".into());
    packument
        .time
        .insert("4.17.21".into(), "2024-06-01T00:00:00.000Z".into());
    let cutoff = "2020-01-01T00:00:00.000Z";
    let (rules, _) = crate::trust::PackageVersionPolicy::parse_lossy(["lodash"]);
    assert!(rules.matches_name_only("lodash"));
    let is_age_exempt = |ver: &str, parsed: Option<&node_semver::Version>| match parsed {
        Some(v) => rules.matches("lodash", v),
        None => node_semver::Version::parse(ver)
            .map(|v| rules.matches("lodash", &v))
            .unwrap_or_else(|_| rules.matches_name_only("lodash")),
    };
    // Highest pick clears the gate because the name-only rule matches it.
    let result = pick_version(
        &packument,
        "^4.0.0",
        None,
        false,
        Some(cutoff),
        None,
        true,
        is_age_exempt,
    )
    .unwrap();
    assert_eq!(result.version, "4.17.21");
}

#[test]
fn test_minimum_release_age_cutoff_format() {
    let mra = MinimumReleaseAge {
        limit: AgeLimit::Minutes(60),
        ..Default::default()
    };
    let cutoff = mra.cutoff().expect("non-zero minutes produces a cutoff");
    // Sanity-check the shape; the actual instant depends on now().
    assert_eq!(cutoff.len(), 24, "ISO-8601 with millis is 24 chars");
    assert!(cutoff.ends_with("Z"));
    assert_eq!(&cutoff[4..5], "-");
    assert_eq!(&cutoff[10..11], "T");
}

#[test]
fn test_minimum_release_age_zero_disables() {
    let mra = MinimumReleaseAge::default();
    assert!(mra.cutoff().is_none());
}

#[tokio::test]
async fn minimum_release_age_fetches_full_packument_directly() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let mut packument = make_packument("foo", &["1.0.0"], "1.0.0");
    packument.modified = Some("2024-01-01T00:00:00.000Z".to_string());
    let body = serde_json::to_vec(&packument).unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let registry = format!("http://{}/", listener.local_addr().unwrap());
    let requests = Arc::new(AtomicUsize::new(0));
    let request_count = requests.clone();
    let server = tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                break;
            };
            request_count.fetch_add(1, Ordering::Relaxed);
            let body = body.clone();
            tokio::spawn(async move {
                let mut buf = [0_u8; 2048];
                let _ = socket.read(&mut buf).await;
                let response = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                    body.len()
                );
                socket.write_all(response.as_bytes()).await.unwrap();
                socket.write_all(&body).await.unwrap();
            });
        }
    });

    let base = std::env::temp_dir().join(format!(
        "aube-resolver-mra-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let cache_dir = base.join("packuments");
    let full_cache_dir = base.join("packuments-full");
    std::fs::create_dir_all(&cache_dir).unwrap();
    std::fs::create_dir_all(&full_cache_dir).unwrap();

    let client = Arc::new(aube_registry::client::RegistryClient::new(&registry));
    let mut resolver = Resolver::new(client)
        .with_packument_cache(cache_dir)
        .with_packument_full_cache(full_cache_dir)
        .with_minimum_release_age(Some(MinimumReleaseAge {
            limit: AgeLimit::Minutes(60),
            ..Default::default()
        }));
    let mut manifest = PackageJson::default();
    manifest
        .dependencies
        .insert("foo".to_string(), "1.0.0".to_string());

    let graph = resolver.resolve(&manifest, None).await.unwrap();

    assert!(graph_has_package(&graph, "foo", "1.0.0"));
    assert_eq!(requests.load(Ordering::Relaxed), 1);
    server.abort();
    let _ = std::fs::remove_dir_all(base);
}

/// Regression guard for the upstream #892 merge-sync hazard: under the
/// DEFAULT `resolution-mode=highest` with `minimumReleaseAge` active,
/// the resolver must still keep the picked versions' publish times in
/// the in-memory `graph.times`. #892 narrowed the in-memory recording
/// gate to time-based mode only, which left `graph.times` empty on the
/// default install — failing the embedder's `defaultTrust` cooling-window
/// floor closed (allowlisted native packages got denied). The fix
/// decoupled in-memory recording (kept wide: time-based OR
/// `minimumReleaseAge` OR `trustPolicy=no-downgrade`) from lockfile
/// `time:` PERSISTENCE (still time-based-only, gated at the write site).
/// A future `git merge upstream/main` that re-narrows
/// `should_keep_in_memory_times` would re-break the floor; this test
/// catches it. Uses a direct mock registry (no primer path) so it
/// exercises the normal pick-site recording, not the primer-refetch
/// heal the sibling test covers.
#[tokio::test]
async fn highest_mode_with_minimum_release_age_keeps_in_memory_times() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let mut packument = make_packument("foo", &["1.0.0"], "1.0.0");
    packument.modified = Some("2024-01-01T00:00:00.000Z".to_string());
    packument
        .time
        .insert("1.0.0".to_string(), "2024-01-01T00:00:00.000Z".to_string());
    let body = serde_json::to_vec(&packument).unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let registry = format!("http://{}/", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                break;
            };
            let body = body.clone();
            tokio::spawn(async move {
                let mut buf = [0_u8; 2048];
                let _ = socket.read(&mut buf).await;
                let response = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                    body.len()
                );
                socket.write_all(response.as_bytes()).await.unwrap();
                socket.write_all(&body).await.unwrap();
            });
        }
    });

    let base = std::env::temp_dir().join(format!(
        "aube-resolver-mra-times-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let cache_dir = base.join("packuments");
    let full_cache_dir = base.join("packuments-full");
    std::fs::create_dir_all(&cache_dir).unwrap();
    std::fs::create_dir_all(&full_cache_dir).unwrap();

    let client = Arc::new(aube_registry::client::RegistryClient::new(&registry));
    // Default resolution mode is Highest — intentionally NOT time-based.
    // `minimumReleaseAge` is the only policy active, so the in-memory
    // recording must come from `should_keep_in_memory_times`'s
    // `minimum_release_age.is_some()` branch.
    let mut resolver = Resolver::new(client)
        .with_packument_cache(cache_dir)
        .with_packument_full_cache(full_cache_dir)
        .with_minimum_release_age(Some(MinimumReleaseAge {
            limit: AgeLimit::Minutes(60),
            ..Default::default()
        }));
    assert_eq!(
        resolver.resolution_mode,
        ResolutionMode::Highest,
        "test must run in the default Highest mode to guard the regression"
    );
    let mut manifest = PackageJson::default();
    manifest
        .dependencies
        .insert("foo".to_string(), "1.0.0".to_string());

    let graph = resolver.resolve(&manifest, None).await.unwrap();

    assert!(graph_has_package(&graph, "foo", "1.0.0"));
    assert_eq!(
        graph.times.get("foo@1.0.0").map(String::as_str),
        Some("2024-01-01T00:00:00.000Z"),
        "Highest mode + minimumReleaseAge must keep the publish time in \
         graph.times for the defaultTrust floor; got {:?}",
        graph.times
    );
    server.abort();
    let _ = std::fs::remove_dir_all(base);
}

/// Regression: `minimumReleaseAge` must hold when the resolver runs
/// WITHOUT the full-packument disk cache — the `aube update` / `add` /
/// `dedupe` / `audit` configuration (`cache_full_packuments: false`,
/// their dist-tag freshness rule). Against a registry whose abbreviated
/// (corgi) document omits the `time` map — npmjs does — the uncached
/// `needs_time` fallback used to fetch that corgi document, and a
/// version with no publish time bypasses the age cutoff at the pick
/// site: `aube update` crossed the gate onto a fresh publish that
/// `aube install` (full cache on) had just refused, then rewrote
/// `package.json` onto it. The fix fetches the full document (time
/// included) when the full cache dir is absent. This test mocks
/// npmjs's Accept-dependent shape and pins the gated pick.
#[tokio::test]
async fn minimum_release_age_holds_without_full_packument_cache() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    // 1.0.0 is years old; 1.1.0 was "published" moments ago.
    let now_iso = crate::types::format_iso8601_utc(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs(),
    );
    let mut full = make_packument("foo", &["1.0.0", "1.1.0"], "1.1.0");
    full.modified = Some(now_iso.clone());
    full.time
        .insert("1.0.0".to_string(), "2024-01-01T00:00:00.000Z".to_string());
    full.time.insert("1.1.0".to_string(), now_iso);
    // npmjs's corgi document: same versions, NO time map. It does carry
    // `modified` — verified against registry.npmjs.org — and for an actively
    // published package that timestamp is recent, so it cannot stand in as
    // the maturity proof a time-less document otherwise gets. Keeping it here
    // is what stops the fixture passing for the wrong reason.
    let mut corgi = full.clone();
    corgi.time.clear();
    let full_body = serde_json::to_vec(&full).unwrap();
    let corgi_body = serde_json::to_vec(&corgi).unwrap();

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let registry = format!("http://{}/", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                break;
            };
            let full_body = full_body.clone();
            let corgi_body = corgi_body.clone();
            tokio::spawn(async move {
                let mut buf = [0_u8; 4096];
                let n = socket.read(&mut buf).await.unwrap_or(0);
                // npmjs serves the abbreviated (time-less) document when
                // the request prefers `application/vnd.npm.install-v1+json`.
                let request = String::from_utf8_lossy(&buf[..n]);
                let body = if request.contains("install-v1") {
                    corgi_body
                } else {
                    full_body
                };
                let response = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                    body.len()
                );
                socket.write_all(response.as_bytes()).await.unwrap();
                socket.write_all(&body).await.unwrap();
            });
        }
    });

    let base = std::env::temp_dir().join(format!(
        "aube-resolver-mra-nofullcache-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let cache_dir = base.join("packuments");
    std::fs::create_dir_all(&cache_dir).unwrap();

    let client = Arc::new(aube_registry::client::RegistryClient::new(&registry));
    // Abbreviated cache only — deliberately NO `with_packument_full_cache`,
    // matching `build_resolver`'s `cache_full_packuments: false` posture.
    let mut resolver = Resolver::new(client)
        .with_packument_cache(cache_dir)
        .with_minimum_release_age(Some(MinimumReleaseAge {
            limit: AgeLimit::Minutes(1440),
            strict: true,
            ..Default::default()
        }));
    let mut manifest = PackageJson::default();
    manifest
        .dependencies
        .insert("foo".to_string(), "^1.0.0".to_string());

    let graph = resolver.resolve(&manifest, None).await.unwrap();

    assert!(
        graph_has_package(&graph, "foo", "1.0.0"),
        "the mature 1.0.0 must be picked; graph: {:?}",
        graph.packages.keys().collect::<Vec<_>>()
    );
    assert!(
        !graph_has_package(&graph, "foo", "1.1.0"),
        "the fresh 1.1.0 must stay behind the minimumReleaseAge cutoff \
         even without the full-packument cache"
    );
    server.abort();
    let _ = std::fs::remove_dir_all(base);
}

/// Regression: a primer-seeded pick that satisfies the range must still
/// record the package's publish time when `minimumReleaseAge` is active.
/// The bundled primer's `time` data is sparse, so a primer hit could
/// leave `graph.times` empty for an aged stable package — silently
/// disabling every `time:` consumer (the `defaultTrust` build floor, the
/// lockfile round-trip). The resolver must refetch the full packument to
/// recover the time. Found via the brand-sweep gate (esbuild floored on
/// the warm install only, ignored on the fresh one) 2026-06-10.
#[tokio::test]
async fn primer_seeded_pick_records_publish_time_for_the_age_floor() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    // Pick a real primer entry whose seed carries NO publish time for
    // its latest version AND has no runtime deps for it — exactly the
    // shape that strands the floor, while staying resolvable against a
    // single-package mock registry. An empty primer or an
    // all-times-present primer leaves nothing to regress, so skip
    // honestly (matching `bundled_primer_loads`).
    let Some((name, version)) = crate::primer::names().find_map(|name| {
        let pkt = crate::primer::get(name)?.packument();
        let latest = pkt.dist_tags.get("latest")?;
        let meta = pkt.versions.get(latest)?;
        (!pkt.time.contains_key(latest)
            && meta.dependencies.is_empty()
            && meta.optional_dependencies.is_empty()
            && meta.peer_dependencies.is_empty())
        .then(|| (name.to_string(), latest.clone()))
    }) else {
        return;
    };

    // The mock registry serves a full packument for that exact
    // (name, version) WITH a time entry — the data the resolver must
    // recover by refetching past the time-less primer seed.
    let mut full = make_packument(&name, &[&version], &version);
    full.modified = Some("2024-01-01T00:00:00.000Z".to_string());
    full.time
        .insert(version.clone(), "2024-01-01T00:00:00.000Z".to_string());
    let full_body = serde_json::to_vec(&full).unwrap();

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let registry = format!("http://{}/", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                break;
            };
            let full_body = full_body.clone();
            tokio::spawn(async move {
                let mut buf = vec![0_u8; 4096];
                let _ = socket.read(&mut buf).await;
                let response = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                    full_body.len()
                );
                socket.write_all(response.as_bytes()).await.unwrap();
                socket.write_all(&full_body).await.unwrap();
            });
        }
    });

    let base = std::env::temp_dir().join(format!(
        "aube-resolver-primer-time-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(base.join("packuments")).unwrap();
    std::fs::create_dir_all(base.join("packuments-full")).unwrap();

    let client = Arc::new(aube_registry::client::RegistryClient::new(&registry));
    // `force_metadata_primer` routes the non-default mock registry
    // through the primer; a long window keeps the cutoff old enough
    // that the primer is eligible (covers_cutoff) so the primer seeds
    // the pick — the exact path that strands the time.
    let mut resolver = Resolver::new(client)
        .with_packument_cache(base.join("packuments"))
        .with_packument_full_cache(base.join("packuments-full"))
        .with_force_metadata_primer(true)
        .with_minimum_release_age(Some(MinimumReleaseAge {
            limit: AgeLimit::Minutes(10 * 365 * 24 * 60),
            ..Default::default()
        }));
    let mut manifest = PackageJson::default();
    manifest.dependencies.insert(name.clone(), version.clone());

    let graph = resolver.resolve(&manifest, None).await.expect("resolve");

    assert!(
        graph
            .times
            .values()
            .any(|t| t.as_str() == "2024-01-01T00:00:00.000Z"),
        "primer-seeded pick of {name}@{version} dropped its publish time \
         from graph.times (the defaultTrust floor would fail closed): {:?}",
        graph.times
    );

    server.abort();
    let _ = std::fs::remove_dir_all(base);
}

/// Empirical proof that the cold-install "24h self-disable" regression is
/// fixed by the always-on pick-site gate + default-unlimited primer TTL,
/// observed via *registry hit count* against a request-counting mock
/// registry. The bundled primer's `AUBE_PRIMER_GENERATED_AT` is baked at
/// build time (the primer data file's mtime). The active `minimumReleaseAge`
/// cutoff is `now - minutes`, so:
///
///   - a LARGE window (cutoff far in the past) → simulates a freshly-built
///     binary (cutoff predates the build);
///   - a 24h window (cutoff = now - 1 day) → once the binary is older than
///     ~24h, `now - 1day` lands AFTER `generated_at` → simulates the aged
///     binary, the case the legacy fetch-site gate used to self-disable on.
///
/// Both cases must now serve a FROZEN pick from the primer with NO registry
/// hit: the pick-site gate is the always-on correctness layer, and the
/// default primer TTL is unlimited, so an aged binary's frozen picks stay
/// offline (evergreen) — the cold-install fix.
#[tokio::test]
async fn primer_serves_frozen_pick_offline_even_on_an_aged_binary() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    // Pick a real primer entry that is FROZEN (a newer version exists past
    // the version a `^picked` range would resolve to) and resolves
    // standalone (latest has no runtime/peer/optional deps). Frozen is
    // what the pick-gate serves offline; standalone keeps the mock
    // single-package. Skip honestly on an empty primer.
    let Some((name, range, picked)) = crate::primer::names().find_map(|name| {
        let pkt = crate::primer::get(name)?.packument();
        // Collect parseable stable versions, ascending.
        let mut stable: Vec<node_semver::Version> = pkt
            .versions
            .keys()
            .filter_map(|v| node_semver::Version::parse(v).ok())
            .filter(|v| v.pre_release.is_empty())
            .collect();
        stable.sort();
        // Need a version in the SAME major with a strictly-higher minor
        // *present in the primer's slice* — so `classify_regime` (which
        // runs against the primer packument under the gate) sees the
        // pick as HardFrozen. Pin the range to that exact lower version
        // (`=lower`) so the pick is deterministic and leaves the higher
        // minor sitting above it.
        let lower = stable.iter().find(|low| {
            stable
                .iter()
                .any(|hi| hi.major == low.major && hi.minor > low.minor)
        })?;
        let picked_str = lower.to_string();
        let meta = pkt.versions.get(&picked_str)?;
        (meta.dependencies.is_empty()
            && meta.optional_dependencies.is_empty()
            && meta.peer_dependencies.is_empty())
        .then(|| (name.to_string(), format!("={picked_str}"), picked_str))
    }) else {
        return;
    };

    // A request-counting registry. Any request that reaches it means the
    // primer did NOT serve the pick. The body is a full packument the
    // resolver could resolve `range` against, so the test never errors —
    // it only measures whether the network was touched.
    fn spawn_counting_registry(
        full_body: Vec<u8>,
    ) -> (String, Arc<AtomicUsize>, tokio::task::JoinHandle<()>) {
        let hits = Arc::new(AtomicUsize::new(0));
        let seen = hits.clone();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let addr = listener.local_addr().unwrap();
        let listener = tokio::net::TcpListener::from_std(listener).unwrap();
        let registry = format!("http://{addr}/");
        let server = tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                seen.fetch_add(1, Ordering::Relaxed);
                let full_body = full_body.clone();
                tokio::spawn(async move {
                    let mut buf = vec![0_u8; 8192];
                    let _ = socket.read(&mut buf).await;
                    let response = format!(
                        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                        full_body.len()
                    );
                    let _ = socket.write_all(response.as_bytes()).await;
                    let _ = socket.write_all(&full_body).await;
                });
            }
        });
        (registry, hits, server)
    }

    // Build a full packument that carries both the picked version and a
    // strictly-higher one (so the range resolves regardless of which path
    // is taken) plus a `time` entry for the pick (so the needs_time floor
    // doesn't force a refetch and contaminate the measurement).
    let make_full = || {
        let higher = {
            let p = node_semver::Version::parse(&picked).unwrap();
            format!("{}.{}.0", p.major, p.minor + 1)
        };
        let mut full = make_packument(&name, &[&picked, &higher], &higher);
        full.modified = Some("2024-01-01T00:00:00.000Z".to_string());
        full.time
            .insert(picked.clone(), "2024-01-01T00:00:00.000Z".to_string());
        full.time
            .insert(higher.clone(), "2024-01-02T00:00:00.000Z".to_string());
        serde_json::to_vec(&full).unwrap()
    };

    let temp_base = |tag: &str| {
        let base = std::env::temp_dir().join(format!(
            "aube-resolver-primer-disable-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(base.join("packuments")).unwrap();
        std::fs::create_dir_all(base.join("packuments-full")).unwrap();
        base
    };

    let run = |minutes: u64, base: std::path::PathBuf, registry: String| {
        let name = name.clone();
        let range = range.clone();
        async move {
            let client = Arc::new(aube_registry::client::RegistryClient::new(&registry));
            let mut resolver = Resolver::new(client)
                .with_packument_cache(base.join("packuments"))
                .with_packument_full_cache(base.join("packuments-full"))
                .with_force_metadata_primer(true)
                // Time field on: keeps `needs_time` false so the only
                // reason to touch the registry is the primer being
                // *skipped* — isolating the covers_cutoff gate from the
                // unrelated sparse-time refetch heal. Cooling is still
                // fully applied (cutoff computed + filtered in pick_version
                // against the primer's own time map).
                .with_registry_supports_time_field(true)
                .with_minimum_release_age(Some(MinimumReleaseAge {
                    limit: AgeLimit::Minutes(minutes),
                    ..Default::default()
                }));
            let mut manifest = PackageJson::default();
            manifest.dependencies.insert(name.clone(), range);
            let graph = resolver.resolve(&manifest, None).await.expect("resolve");
            (graph, base)
        }
    };

    // Sanity: the bundled `generated_at` must be in the past relative to a
    // 24h-ago cutoff (i.e. the binary is "older than a day"). If a brand
    // new build is under test (generated_at within the last day), the
    // legacy gate wouldn't fire yet — skip honestly rather than assert a
    // false negative.
    let day_ago = MinimumReleaseAge {
        limit: AgeLimit::Minutes(1440),
        ..Default::default()
    }
    .cutoff()
    .unwrap();
    if crate::primer::covers_cutoff(&day_ago) {
        // Binary built within the last 24h — self-disable not yet active.
        return;
    }

    // (A) Fresh-binary simulation: 10-year window → cutoff far in the past
    // → covers_cutoff TRUE → primer serves → ZERO registry hits.
    // The pick-path determines which version is chosen (primer slice vs
    // mock registry), so we measure *only* the hit count, not the version.
    let (reg_a, hits_a, srv_a) = spawn_counting_registry(make_full());
    let (graph_a, base_a) = run(10 * 365 * 24 * 60, temp_base("fresh"), reg_a).await;
    srv_a.abort();
    assert!(
        graph_has_package_named(&graph_a, &name),
        "fresh-window resolve did not resolve {name} at all"
    );
    let fresh_hits = hits_a.load(Ordering::Relaxed);

    // (B) Aged-binary simulation: 24h window → cutoff is AFTER generated_at.
    // Under the old legacy fetch-site gate this would self-disable the primer
    // and hit the registry; under the always-on pick-site gate with the
    // default unlimited TTL, a FROZEN pick is served from the primer offline
    // even on an aged binary — no registry hit.
    let (reg_b, hits_b, srv_b) = spawn_counting_registry(make_full());
    let (graph_b, base_b) = run(1440, temp_base("aged"), reg_b).await;
    srv_b.abort();
    assert!(
        graph_has_package_named(&graph_b, &name),
        "aged-window resolve did not resolve {name} at all"
    );
    let aged_hits = hits_b.load(Ordering::Relaxed);

    let _ = std::fs::remove_dir_all(base_a);
    let _ = std::fs::remove_dir_all(base_b);

    // Evergreen-by-default: the pick-site gate is always on and the default
    // primer TTL is unlimited, so a FROZEN pick is served from the primer in
    // BOTH the fresh and aged cases — no registry hit either way. This is the
    // cold-install fix; the old "aged binary self-disables to the network"
    // regression is gone.
    assert_eq!(
        fresh_hits, 0,
        "fresh window should serve the frozen pick from the primer"
    );
    assert_eq!(
        aged_hits, 0,
        "evergreen default: aged binary must STILL serve the frozen pick \
         offline (unlimited TTL + always-on pick-gate), but the registry was hit"
    );
}

/// Regression for issue #135: a `latest` (dist-tag) spec must be
/// re-read LIVE when the pick was served from the bundled primer — the
/// primer bakes the tag's value at build time, and a dist-tag is a
/// mutable pointer the publisher can repoint afterwards. The reported
/// symptom: a binary built when `vite@latest` = 8.0.16 kept resolving
/// `"vite": "latest"` to 8.0.16 long after the registry repointed
/// `latest` to 8.1.0 (`aube update` served the stale primer pick while
/// `aube install`'s fresh-resolve refetched — so the two diverged and
/// `update` silently DOWNGRADED a correctly-installed 8.1.0).
///
/// Setup: pick a real primer entry, stand up a registry whose `latest`
/// points to a version STRICTLY NEWER than the primer's baked latest,
/// request `"latest"`, and assert the resolver picks the live newer
/// version. Before the dist-tag arm in `primer_pick_needs_refetch` this
/// resolved to the primer's stale latest with zero registry hits.
#[tokio::test]
async fn primer_dist_tag_pick_refetches_when_registry_repointed_latest() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    // A real primer entry whose baked `latest` parses as semver AND
    // resolves standalone (no runtime/peer/optional deps on the latest
    // version), so the single-package mock registry is sufficient and the
    // only failure mode is the version assertion below. Skip honestly on
    // an empty primer.
    let Some((name, primer_latest)) = crate::primer::names().find_map(|name| {
        let pkt = crate::primer::get(name)?.packument();
        let latest = pkt.dist_tags.get("latest")?.clone();
        node_semver::Version::parse(&latest).ok()?;
        let meta = pkt.versions.get(&latest)?;
        (meta.dependencies.is_empty()
            && meta.optional_dependencies.is_empty()
            && meta.peer_dependencies.is_empty())
        .then(|| (name.to_string(), latest))
    }) else {
        return;
    };
    let live_latest = {
        let p = node_semver::Version::parse(&primer_latest).unwrap();
        // A strictly-higher version the primer's slice does NOT carry, so
        // the only way to resolve it is reading the live registry.
        format!("{}.{}.{}", p.major, p.minor, p.patch + 1)
    };

    // Live registry: serves a full packument whose `latest` = the newer
    // version. Any request reaching it means the dist-tag was re-read
    // live (the fix); zero requests means the stale primer pick was
    // served (the bug).
    let mut full = make_packument(&name, &[&primer_latest, &live_latest], &live_latest);
    full.modified = Some("2024-01-01T00:00:00.000Z".to_string());
    full.time.insert(
        primer_latest.clone(),
        "2024-01-01T00:00:00.000Z".to_string(),
    );
    full.time
        .insert(live_latest.clone(), "2024-01-02T00:00:00.000Z".to_string());
    let full_body = serde_json::to_vec(&full).unwrap();

    let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let seen = hits.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let registry = format!("http://{}/", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                break;
            };
            seen.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let full_body = full_body.clone();
            tokio::spawn(async move {
                let mut buf = vec![0_u8; 8192];
                let _ = socket.read(&mut buf).await;
                let response = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                    full_body.len()
                );
                let _ = socket.write_all(response.as_bytes()).await;
                let _ = socket.write_all(&full_body).await;
            });
        }
    });

    let base = std::env::temp_dir().join(format!(
        "aube-resolver-disttag-refetch-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(base.join("packuments")).unwrap();

    let client = Arc::new(aube_registry::client::RegistryClient::new(&registry));
    // `force_metadata_primer` routes the mock registry through the primer
    // seed so the offline `latest` is the baked value; no cutoff, so only
    // the dist-tag arm can force the refetch.
    let mut resolver = Resolver::new(client)
        .with_packument_cache(base.join("packuments"))
        .with_force_metadata_primer(true);
    let mut manifest = PackageJson::default();
    manifest
        .dependencies
        .insert(name.clone(), "latest".to_string());

    let graph = resolver
        .resolve(&manifest, None)
        .await
        .unwrap_or_else(|e| panic!("resolve of {name}@latest failed: {e}"));
    server.abort();
    let _ = std::fs::remove_dir_all(base);

    assert!(
        graph_has_package(&graph, &name, &live_latest),
        "`{name}@latest` resolved to the primer's stale baked latest \
         ({primer_latest}) instead of the registry's repointed latest \
         ({live_latest}); the dist-tag pick was not re-read live \
         ({} registry requests seen)",
        hits.load(std::sync::atomic::Ordering::Relaxed)
    );
    assert!(
        hits.load(std::sync::atomic::Ordering::Relaxed) > 0,
        "a primer-seeded `latest` pick must touch the registry to \
         re-validate the dist-tag pointer; zero requests means the stale \
         primer value was served"
    );
}

/// Measurement (not a regression — `#[ignore]` so CI skips it): of the
/// bundled primer's entries, what fraction of `latest`-tag picks are
/// FROZEN — i.e. a strictly-newer stable version already exists past the
/// pick, so the resolution is immutable and stays correct no matter how
/// old the binary is. Run with `cargo test -p aube-resolver
/// primer_frozen_fraction -- --ignored --nocapture` to print the split.
///
/// Note: `latest`-tag picks under-report the frozen fraction, because the
/// latest tag is by definition near the live frontier. A realistic cold
/// install resolves *caret ranges that pin older lines*, which the
/// pick-gate classifies as frozen far more often. This number is a
/// conservative floor on how much permanently-valid data the 24h cutoff
/// throws away.
#[test]
#[ignore = "measurement, not a regression"]
fn primer_frozen_fraction() {
    use crate::semver_util::{Regime, classify_regime};

    // (1) `latest`-tag proxy — the live-frontier pick. A FLOOR on the
    // frozen fraction: latest is by definition near `Current`, so this
    // badly under-counts what a real install (resolving caret ranges that
    // pin older lines) classifies as frozen.
    let (mut lh, mut ls, mut lc, mut lt) = (0u32, 0u32, 0u32, 0u32);
    // (2) Every stable version in every primer slice, classified against
    // its own packument. This is the population a cold install draws from
    // when its lockfile / caret ranges pin historical lines — the realistic
    // shape. Each version is one would-be primer pick.
    let (mut ah, mut as_, mut ac, mut at) = (0u32, 0u32, 0u32, 0u32);
    for name in crate::primer::names() {
        let Some(pkt) = crate::primer::get(name).map(|s| s.packument()) else {
            continue;
        };
        if let Some(latest) = pkt.dist_tags.get("latest") {
            lt += 1;
            match classify_regime(&pkt, latest) {
                Regime::HardFrozen => lh += 1,
                Regime::SoftFrozen => ls += 1,
                Regime::Current => lc += 1,
            }
        }
        for ver in pkt.versions.keys() {
            // Skip prereleases: caret ranges don't resolve to them.
            if node_semver::Version::parse(ver).is_ok_and(|v| !v.pre_release.is_empty()) {
                continue;
            }
            at += 1;
            match classify_regime(&pkt, ver) {
                Regime::HardFrozen => ah += 1,
                Regime::SoftFrozen => as_ += 1,
                Regime::Current => ac += 1,
            }
        }
    }
    let lfrozen = lh + ls;
    let afrozen = ah + as_;
    eprintln!(
        "[latest-tag, FLOOR] {lt} pkgs: HardFrozen={lh} SoftFrozen={ls} \
         Current={lc} => frozen={lfrozen} ({:.1}%)",
        100.0 * f64::from(lfrozen) / f64::from(lt.max(1)),
    );
    eprintln!(
        "[all-stable-versions, realistic] {at} versions: HardFrozen={ah} \
         SoftFrozen={as_} Current={ac} => frozen(immutable)={afrozen} \
         ({:.1}%), current(live)={ac} ({:.1}%)",
        100.0 * f64::from(afrozen) / f64::from(at.max(1)),
        100.0 * f64::from(ac) / f64::from(at.max(1)),
    );
}

/// Regression: a primer hit must not poison the full-packument cache with
/// the registry's validators. The bundled primer is a *truncated* slice
/// (newest `version_cap` versions) but carries the full document's real
/// ETag/Last-Modified. If the primer seeds those into the full-packument
/// cache, the driver's range-miss heal (a satisfying version lives outside
/// the primer window) sends `If-None-Match`, the registry answers
/// `304 Not Modified`, and the *truncated* body is resurrected as
/// authoritative — so a range the registry can plainly satisfy fails with
/// `ERR_AUBE_NO_MATCHING_VERSION`. Surfaced by the time-bearing primer,
/// which sorts the kept window by publish time and so drops older stable
/// lines for high-churn packages (e.g. `eslint-plugin-react-hooks`, whose
/// `^5` stable sits 700+ publishes behind a flood of experimental builds).
/// The seed must drop the validators so the heal is an unconditional GET.
#[tokio::test]
async fn primer_range_miss_heals_past_a_304_on_the_seeded_full_cache() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    // Any real primer entry will do — we ask for a version the primer
    // never carries (`99999.0.0`) so the pick is always a range miss that
    // must heal against the registry. Skip honestly on an empty primer.
    let Some(name) = crate::primer::names().next().map(str::to_string) else {
        return;
    };
    let healed_version = "99999.0.0";
    let mut full = make_packument(&name, &[healed_version], healed_version);
    full.modified = Some("2024-01-01T00:00:00.000Z".to_string());
    full.time.insert(
        healed_version.to_string(),
        "2024-01-01T00:00:00.000Z".to_string(),
    );
    let full_body = serde_json::to_vec(&full).unwrap();

    // The registry 304s any *conditional* request (`If-None-Match` /
    // `If-Modified-Since`) — i.e. it claims "unchanged since the primer
    // built" — and serves the full body only to an unconditional GET.
    // A heal that wrongly carries the primer's validators gets the 304
    // and never sees `99999.0.0`.
    let conditional_hits = Arc::new(AtomicUsize::new(0));
    let conditional_seen = conditional_hits.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let registry = format!("http://{}/", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                break;
            };
            let full_body = full_body.clone();
            let conditional_seen = conditional_seen.clone();
            tokio::spawn(async move {
                let mut buf = vec![0_u8; 8192];
                let n = socket.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]).to_lowercase();
                let conditional =
                    req.contains("if-none-match:") || req.contains("if-modified-since:");
                if conditional {
                    conditional_seen.fetch_add(1, Ordering::Relaxed);
                    let response = "HTTP/1.1 304 Not Modified\r\netag: \"primer\"\r\nconnection: close\r\n\r\n";
                    let _ = socket.write_all(response.as_bytes()).await;
                } else {
                    let response = format!(
                        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\netag: \"live\"\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                        full_body.len()
                    );
                    let _ = socket.write_all(response.as_bytes()).await;
                    let _ = socket.write_all(&full_body).await;
                }
            });
        }
    });

    let base = std::env::temp_dir().join(format!(
        "aube-resolver-primer-304-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(base.join("packuments")).unwrap();
    std::fs::create_dir_all(base.join("packuments-full")).unwrap();

    let client = Arc::new(aube_registry::client::RegistryClient::new(&registry));
    // `force_metadata_primer` routes the mock registry through the primer
    // seed; a long window keeps the cutoff old enough that the primer is
    // eligible, so the primer seeds the (truncated) full cache — the exact
    // setup that strands the heal behind a 304.
    let mut resolver = Resolver::new(client)
        .with_packument_cache(base.join("packuments"))
        .with_packument_full_cache(base.join("packuments-full"))
        .with_force_metadata_primer(true)
        .with_minimum_release_age(Some(MinimumReleaseAge {
            limit: AgeLimit::Minutes(10 * 365 * 24 * 60),
            ..Default::default()
        }));
    let mut manifest = PackageJson::default();
    manifest
        .dependencies
        .insert(name.clone(), format!("={healed_version}"));

    let graph = resolver
        .resolve(&manifest, None)
        .await
        .unwrap_or_else(|e| panic!("range-miss heal failed for {name}@{healed_version}: {e}"));

    assert!(
        graph_has_package(&graph, &name, healed_version),
        "heal did not resolve {name}@{healed_version}; the seeded full cache \
         was resurrected behind a 304 ({} conditional requests seen)",
        conditional_hits.load(Ordering::Relaxed)
    );

    server.abort();
    let _ = std::fs::remove_dir_all(base);
}

/// The ABBREVIATED tier needs the same validator-dropping as the full tier
/// above. It is the tier in play whenever `needs_time` is false — no
/// `minimumReleaseAge`, no `NoDowngrade`, or `registry-supports-time-field`
/// set — and it was seeded WITH the primer's ETag until this was fixed.
///
/// The seed writes `fresh: false`, so the entry is stale immediately and the
/// NEXT resolve revalidates it. Carrying the primer's validators makes that
/// revalidation conditional, the registry answers `304`, and the *truncated*
/// primer body is resurrected as authoritative — and because a disk-cache hit
/// is not flagged primer-seeded, the driver's range-miss heal never fires, so
/// a version the registry plainly has fails with `ERR_AUBE_NO_MATCHING_VERSION`.
/// Two resolves against one cache dir is what reproduces it.
#[tokio::test]
async fn primer_seeded_abbreviated_cache_does_not_strand_a_range_miss_behind_a_304() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    // A primer entry with a DEPENDENCY-FREE version: the mock registry below
    // serves one synthetic body, so any transitive edge would resolve against
    // a packument that cannot satisfy it and fail pass 1 for unrelated reasons.
    let Some((name, primer_version)) = crate::primer::names().find_map(|n| {
        let packument = crate::primer::get(n)?.packument();
        let (version, _) = packument.versions.iter().find(|(_, meta)| {
            meta.dependencies.is_empty()
                && meta.optional_dependencies.is_empty()
                && meta.peer_dependencies.is_empty()
        })?;
        Some((n.to_string(), version.clone()))
    }) else {
        return;
    };
    let healed_version = "99999.0.0";
    let live = make_packument(&name, &[healed_version], healed_version);
    let live_body = serde_json::to_vec(&live).unwrap();

    let conditional_hits = Arc::new(AtomicUsize::new(0));
    let conditional_seen = conditional_hits.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let registry = format!("http://{}/", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                break;
            };
            let live_body = live_body.clone();
            let conditional_seen = conditional_seen.clone();
            tokio::spawn(async move {
                let mut buf = vec![0_u8; 8192];
                let n = socket.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]).to_lowercase();
                if req.contains("if-none-match:") || req.contains("if-modified-since:") {
                    conditional_seen.fetch_add(1, Ordering::Relaxed);
                    let response = "HTTP/1.1 304 Not Modified\r\netag: \"primer\"\r\nconnection: close\r\n\r\n";
                    let _ = socket.write_all(response.as_bytes()).await;
                } else {
                    let response = format!(
                        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\netag: \"live\"\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                        live_body.len()
                    );
                    let _ = socket.write_all(response.as_bytes()).await;
                    let _ = socket.write_all(&live_body).await;
                }
            });
        }
    });

    let base = std::env::temp_dir().join(format!(
        "aube-resolver-primer-abbrev-304-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let cache_dir = base.join("packuments");
    std::fs::create_dir_all(&cache_dir).unwrap();

    // Pass 1 must be SATISFIED BY THE PRIMER: a range miss or a live-edge
    // freshness refetch both heal by REPLACING the cache with the live body,
    // which would repair the very state pass 2 needs to exercise.
    //
    // Pass 1: served from the primer, which seeds the abbreviated cache.
    {
        let client = Arc::new(aube_registry::client::RegistryClient::new(&registry));
        let mut resolver = Resolver::new(client)
            .with_packument_cache(cache_dir.clone())
            .with_registry_supports_time_field(true)
            .with_force_metadata_primer(true);
        let mut manifest = PackageJson::default();
        manifest
            .dependencies
            .insert(name.clone(), format!("={primer_version}"));
        resolver
            .resolve(&manifest, None)
            .await
            .expect("pass 1 should resolve straight from the primer");
    }

    // Pass 2: the seeded entry is stale (`fresh: false`), so it revalidates.
    // With the primer's validators attached that revalidation is conditional,
    // the registry 304s, and the truncated body comes back as authoritative —
    // and a disk hit is not primer-seeded, so no heal rescues it.
    let client = Arc::new(aube_registry::client::RegistryClient::new(&registry));
    let mut resolver = Resolver::new(client)
        .with_packument_cache(cache_dir.clone())
        .with_registry_supports_time_field(true)
        .with_force_metadata_primer(true);
    let mut manifest = PackageJson::default();
    manifest
        .dependencies
        .insert(name.clone(), format!("={healed_version}"));
    let graph = resolver.resolve(&manifest, None).await.unwrap_or_else(|e| {
        panic!(
            "pass 2 failed to resolve {name}@{healed_version}: {e} — the seeded \
             abbreviated cache was resurrected behind a 304 ({} conditional \
             request(s) seen)",
            conditional_hits.load(Ordering::Relaxed)
        )
    });
    assert!(
        graph_has_package(&graph, &name, healed_version),
        "pass 2 did not resolve {name}@{healed_version}"
    );

    server.abort();
    let _ = std::fs::remove_dir_all(base);
}

#[tokio::test]
async fn minimum_release_age_compacts_exact_optional_platform_history() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let mut packument = make_packument("darwin-only", &["1.0.0"], "1.0.0");
    packument
        .time
        .insert("1.0.0".to_string(), "2024-01-01T00:00:00.000Z".to_string());
    let mut exact = packument.versions["1.0.0"].clone();
    let unsupported_os = if cfg!(target_os = "macos") {
        "linux"
    } else {
        "darwin"
    };
    exact.os = vec![unsupported_os.to_string()].into();
    packument.versions.insert("1.0.0".to_string(), exact);
    let full_body = serde_json::to_vec(&packument).unwrap();

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let registry = format!("http://{}/", listener.local_addr().unwrap());
    let exact_requests = Arc::new(AtomicUsize::new(0));
    let full_requests = Arc::new(AtomicUsize::new(0));
    let server = {
        let exact_requests = exact_requests.clone();
        let full_requests = full_requests.clone();
        tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                let full_body = full_body.clone();
                let exact_requests = exact_requests.clone();
                let full_requests = full_requests.clone();
                tokio::spawn(async move {
                    let mut buf = [0_u8; 2048];
                    let n = socket.read(&mut buf).await.unwrap_or(0);
                    let path = std::str::from_utf8(&buf[..n])
                        .ok()
                        .and_then(|request| request.split_whitespace().nth(1))
                        .unwrap_or("/");
                    let body = if path.ends_with("/1.0.0") {
                        exact_requests.fetch_add(1, Ordering::Relaxed);
                        full_body.clone()
                    } else {
                        full_requests.fetch_add(1, Ordering::Relaxed);
                        full_body
                    };
                    let response = format!(
                        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                        body.len()
                    );
                    socket.write_all(response.as_bytes()).await.unwrap();
                    socket.write_all(&body).await.unwrap();
                });
            }
        })
    };

    let base = std::env::temp_dir().join(format!(
        "aube-resolver-exact-optional-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(base.join("packuments")).unwrap();
    std::fs::create_dir_all(base.join("packuments-full")).unwrap();

    let client = Arc::new(aube_registry::client::RegistryClient::new(&registry));
    let mut resolver = Resolver::new(client)
        .with_packument_cache(base.join("packuments"))
        .with_packument_full_cache(base.join("packuments-full"))
        .with_minimum_release_age(Some(MinimumReleaseAge {
            limit: AgeLimit::Minutes(60),
            ..Default::default()
        }));
    let mut manifest = PackageJson::default();
    manifest
        .optional_dependencies
        .insert("darwin-only".to_string(), "1.0.0".to_string());

    let graph = resolver.resolve(&manifest, None).await.unwrap();

    assert!(!graph_has_package(&graph, "darwin-only", "1.0.0"));
    assert_eq!(
        exact_requests.load(Ordering::Relaxed),
        0,
        "the compact path must not make a second exact-version request"
    );
    assert_eq!(full_requests.load(Ordering::Relaxed), 1);
    assert_eq!(
        resolver.cache[&RegistryPackage::configured("darwin-only")]
            .versions
            .len(),
        1,
        "the full history must not be retained in the resolver cache"
    );
    assert_eq!(
        graph.skipped_optional_dependencies["."]["darwin-only"],
        "1.0.0"
    );

    server.abort();
    let _ = std::fs::remove_dir_all(base);
}

#[tokio::test]
async fn compact_fetch_augments_stale_full_cache_with_exact_optional_version() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let mut stale = make_packument("fresh-optional", &["1.0.0"], "1.0.0");
    stale
        .time
        .insert("1.0.0".to_string(), "2024-01-01T00:00:00.000Z".to_string());
    let mut fresh = make_packument("fresh-optional", &["1.0.0", "2.0.0"], "2.0.0");
    for version in fresh.versions.keys() {
        fresh
            .time
            .insert(version.clone(), "2024-01-01T00:00:00.000Z".to_string());
    }
    let body = serde_json::to_vec(&fresh).unwrap();

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let registry = format!("http://{}/", listener.local_addr().unwrap());
    let requests = Arc::new(AtomicUsize::new(0));
    let server = {
        let requests = requests.clone();
        tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                let body = body.clone();
                requests.fetch_add(1, Ordering::Relaxed);
                tokio::spawn(async move {
                    let mut buf = [0_u8; 2048];
                    let _ = socket.read(&mut buf).await;
                    let response = format!(
                        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                        body.len()
                    );
                    socket.write_all(response.as_bytes()).await.unwrap();
                    socket.write_all(&body).await.unwrap();
                });
            }
        })
    };

    let client = Arc::new(aube_registry::client::RegistryClient::new(&registry));
    let mut resolver = Resolver::new(client).with_minimum_release_age(Some(MinimumReleaseAge {
        limit: AgeLimit::Minutes(60),
        ..Default::default()
    }));
    resolver
        .cache
        .insert(RegistryPackage::configured("fresh-optional"), stale);
    let mut manifest = PackageJson::default();
    manifest
        .optional_dependencies
        .insert("fresh-optional".to_string(), "2.0.0".to_string());

    let graph = resolver.resolve(&manifest, None).await.unwrap();

    assert!(graph_has_package(&graph, "fresh-optional", "2.0.0"));
    assert_eq!(requests.load(Ordering::Relaxed), 1);
    server.abort();
}

async fn resolve_compact_same_name_collision(
    second_is_optional_exact: bool,
) -> (LockfileGraph, usize) {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let mut compact_parent = make_packument("compact-parent", &["1.0.0"], "1.0.0");
    compact_parent
        .versions
        .get_mut("1.0.0")
        .unwrap()
        .optional_dependencies
        .insert("shared-child".to_string(), "1.0.0".to_string());

    let mut other_parent = make_packument("other-parent", &["1.0.0"], "1.0.0");
    let other = other_parent.versions.get_mut("1.0.0").unwrap();
    if second_is_optional_exact {
        other
            .optional_dependencies
            .insert("shared-child".to_string(), "2.0.0".to_string());
    } else {
        other
            .dependencies
            .insert("shared-child".to_string(), "^2.0.0".to_string());
    }

    let mut shared = make_packument("shared-child", &["1.0.0", "2.0.0"], "2.0.0");
    for packument in [&mut compact_parent, &mut other_parent, &mut shared] {
        for version in packument.versions.keys() {
            packument
                .time
                .insert(version.clone(), "2024-01-01T00:00:00.000Z".to_string());
        }
    }

    let bodies = Arc::new(std::collections::HashMap::from([
        (
            "compact-parent".to_string(),
            serde_json::to_vec(&compact_parent).unwrap(),
        ),
        (
            "other-parent".to_string(),
            serde_json::to_vec(&other_parent).unwrap(),
        ),
        (
            "shared-child".to_string(),
            serde_json::to_vec(&shared).unwrap(),
        ),
    ]));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let registry = format!("http://{}/", listener.local_addr().unwrap());
    let shared_requests = Arc::new(AtomicUsize::new(0));
    let server = {
        let shared_requests = shared_requests.clone();
        tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                let bodies = bodies.clone();
                let shared_requests = shared_requests.clone();
                tokio::spawn(async move {
                    let mut buf = [0_u8; 4096];
                    let n = socket.read(&mut buf).await.unwrap_or(0);
                    let path = std::str::from_utf8(&buf[..n])
                        .ok()
                        .and_then(|request| request.split_whitespace().nth(1))
                        .unwrap_or("/");
                    let name = path.trim_start_matches('/').split('/').next().unwrap_or("");
                    let Some(body) = bodies.get(name) else {
                        socket
                            .write_all(b"HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\n\r\n")
                            .await
                            .unwrap();
                        return;
                    };
                    if name == "shared-child" {
                        shared_requests.fetch_add(1, Ordering::Relaxed);
                    }
                    let response = format!(
                        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                        body.len()
                    );
                    socket.write_all(response.as_bytes()).await.unwrap();
                    socket.write_all(body).await.unwrap();
                });
            }
        })
    };

    let client = Arc::new(aube_registry::client::RegistryClient::new(&registry));
    let mut resolver = Resolver::new(client).with_minimum_release_age(Some(MinimumReleaseAge {
        limit: AgeLimit::Minutes(60),
        ..Default::default()
    }));
    let mut manifest = PackageJson::default();
    manifest
        .dependencies
        .insert("compact-parent".to_string(), "1.0.0".to_string());
    manifest
        .dependencies
        .insert("other-parent".to_string(), "1.0.0".to_string());

    let graph = resolver.resolve(&manifest, None).await.unwrap();
    let request_count = shared_requests.load(Ordering::Relaxed);
    server.abort();
    (graph, request_count)
}

#[tokio::test]
async fn compact_fetch_keeps_two_exact_optional_versions_for_one_name() {
    let (graph, requests) = resolve_compact_same_name_collision(true).await;

    assert!(graph_has_package(&graph, "shared-child", "1.0.0"));
    assert!(graph_has_package(&graph, "shared-child", "2.0.0"));
    assert_eq!(requests, 2, "each exact version needs one compact fetch");
}

#[tokio::test]
async fn compact_fetch_does_not_suppress_same_name_range_fetch() {
    let (graph, requests) = resolve_compact_same_name_collision(false).await;

    assert!(graph_has_package(&graph, "shared-child", "1.0.0"));
    assert!(graph_has_package(&graph, "shared-child", "2.0.0"));
    assert_eq!(requests, 2, "the exact and full fetches must both run");
}

#[tokio::test]
async fn failed_exact_optional_version_does_not_suppress_sibling_version() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let mut first_parent = make_packument("first-parent", &["1.0.0"], "1.0.0");
    first_parent
        .versions
        .get_mut("1.0.0")
        .unwrap()
        .optional_dependencies
        .insert("shared-child".to_string(), "1.0.0".to_string());
    let mut second_parent = make_packument("second-parent", &["1.0.0"], "1.0.0");
    second_parent
        .versions
        .get_mut("1.0.0")
        .unwrap()
        .optional_dependencies
        .insert("shared-child".to_string(), "2.0.0".to_string());
    let mut shared = make_packument("shared-child", &["1.0.0", "2.0.0"], "2.0.0");
    for packument in [&mut first_parent, &mut second_parent, &mut shared] {
        for version in packument.versions.keys() {
            packument
                .time
                .insert(version.clone(), "2024-01-01T00:00:00.000Z".to_string());
        }
    }

    let bodies = Arc::new(std::collections::HashMap::from([
        (
            "first-parent".to_string(),
            serde_json::to_vec(&first_parent).unwrap(),
        ),
        (
            "second-parent".to_string(),
            serde_json::to_vec(&second_parent).unwrap(),
        ),
    ]));
    let shared_body = serde_json::to_vec(&shared).unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let registry = format!("http://{}/", listener.local_addr().unwrap());
    let shared_requests = Arc::new(AtomicUsize::new(0));
    let server = {
        let shared_requests = Arc::clone(&shared_requests);
        tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                let bodies = Arc::clone(&bodies);
                let shared_body = shared_body.clone();
                let shared_requests = Arc::clone(&shared_requests);
                tokio::spawn(async move {
                    let mut buf = [0_u8; 4096];
                    let n = socket.read(&mut buf).await.unwrap_or(0);
                    let path = std::str::from_utf8(&buf[..n])
                        .ok()
                        .and_then(|request| request.split_whitespace().nth(1))
                        .unwrap_or("/");
                    let name = path.trim_start_matches('/').split('/').next().unwrap_or("");
                    if name == "shared-child" {
                        let request = shared_requests.fetch_add(1, Ordering::Relaxed) + 1;
                        if request <= 2 {
                            socket
                                .write_all(
                                    b"HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\nconnection: close\r\n\r\n",
                                )
                                .await
                                .unwrap();
                            return;
                        }
                        let response = format!(
                            "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                            shared_body.len()
                        );
                        socket.write_all(response.as_bytes()).await.unwrap();
                        socket.write_all(&shared_body).await.unwrap();
                        return;
                    }
                    let Some(body) = bodies.get(name) else {
                        socket
                            .write_all(b"HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\n\r\n")
                            .await
                            .unwrap();
                        return;
                    };
                    if name == "second-parent" {
                        let _ = tokio::time::timeout(std::time::Duration::from_secs(2), async {
                            while shared_requests.load(Ordering::Relaxed) < 2 {
                                tokio::time::sleep(std::time::Duration::from_millis(1)).await;
                            }
                        })
                        .await;
                    }
                    let response = format!(
                        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                        body.len()
                    );
                    socket.write_all(response.as_bytes()).await.unwrap();
                    socket.write_all(body).await.unwrap();
                });
            }
        })
    };

    let client = Arc::new(aube_registry::client::RegistryClient::new(&registry));
    let mut resolver = Resolver::new(client).with_minimum_release_age(Some(MinimumReleaseAge {
        limit: AgeLimit::Minutes(60),
        ..Default::default()
    }));
    let mut manifest = PackageJson::default();
    manifest
        .dependencies
        .insert("first-parent".to_string(), "1.0.0".to_string());
    manifest
        .dependencies
        .insert("second-parent".to_string(), "1.0.0".to_string());

    let graph = resolver.resolve(&manifest, None).await.unwrap();

    assert!(
        !graph_has_package(&graph, "shared-child", "1.0.0"),
        "unexpected packages after {} shared requests: {:?}",
        shared_requests.load(Ordering::Relaxed),
        graph.packages.keys().collect::<Vec<_>>()
    );
    assert!(graph_has_package(&graph, "shared-child", "2.0.0"));
    assert_eq!(shared_requests.load(Ordering::Relaxed), 3);
    server.abort();
}

/// Regression: when both `minimumReleaseAge` and `trustPolicy=NoDowngrade`
/// are active, the resolver must use a full packument with `time`;
/// using an abbreviated corgi packument would make the trust check fail
/// with a spurious `TrustCheckMissingTime` for every version. Reported
/// by Cursor Bugbot on PR #333.
#[tokio::test]
async fn trust_policy_disables_minimum_release_age_short_circuit() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    // Two packument bodies sharing one name. The corgi body (served to
    // requests carrying the corgi Accept header) has an empty `time`
    // map — exactly what a real npmjs.org corgi response looks like.
    // The full body has the same versions but a populated `time` map.
    // The resolver should go straight to the full fetch, the trust
    // check should see a populated `time`, find no prior versions to
    // compare against, and resolve cleanly.
    let mut corgi = make_packument("foo", &["1.0.0"], "1.0.0");
    corgi.modified = Some("2024-01-01T00:00:00.000Z".to_string());
    let corgi_body = serde_json::to_vec(&corgi).unwrap();

    let mut full = make_packument("foo", &["1.0.0"], "1.0.0");
    full.modified = Some("2024-01-01T00:00:00.000Z".to_string());
    full.time
        .insert("1.0.0".to_string(), "2024-01-01T00:00:00.000Z".to_string());
    let full_body = serde_json::to_vec(&full).unwrap();

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let registry = format!("http://{}/", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                break;
            };
            let corgi_body = corgi_body.clone();
            let full_body = full_body.clone();
            tokio::spawn(async move {
                let mut buf = vec![0_u8; 4096];
                let n = socket.read(&mut buf).await.unwrap_or(0);
                let request = String::from_utf8_lossy(&buf[..n]);
                let body = if request.contains("application/vnd.npm.install-v1+json") {
                    corgi_body
                } else {
                    full_body
                };
                let response = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                    body.len()
                );
                socket.write_all(response.as_bytes()).await.unwrap();
                socket.write_all(&body).await.unwrap();
            });
        }
    });

    let base = std::env::temp_dir().join(format!(
        "aube-resolver-trust-mra-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(base.join("packuments")).unwrap();
    std::fs::create_dir_all(base.join("packuments-full")).unwrap();

    let client = Arc::new(aube_registry::client::RegistryClient::new(&registry));
    let policy = crate::DependencyPolicy::default();
    let mut resolver = Resolver::new(client)
        .with_packument_cache(base.join("packuments"))
        .with_packument_full_cache(base.join("packuments-full"))
        .with_minimum_release_age(Some(MinimumReleaseAge {
            limit: AgeLimit::Minutes(60),
            ..Default::default()
        }))
        .with_dependency_policy(policy);
    let mut manifest = PackageJson::default();
    manifest
        .dependencies
        .insert("foo".to_string(), "1.0.0".to_string());

    let result = resolver.resolve(&manifest, None).await;
    assert!(
        !matches!(result, Err(Error::TrustCheckMissingTime(_))),
        "shortcircuit must be suppressed when trustPolicy=NoDowngrade — got {result:?}"
    );
    let graph = result.expect("clean resolve");
    assert!(graph_has_package(&graph, "foo", "1.0.0"));

    server.abort();
    let _ = std::fs::remove_dir_all(base);
}

/// npm's lockfile records `license` and the `NpmOnly` keys, which only the
/// full packument carries. A resolve with no use for `time:` reads the
/// abbreviated document unless [`Resolver::with_full_metadata`] asks for
/// the full one, as npm does. The full document has the lifecycle scripts
/// rather than the abbreviated one's `hasInstallScript` (`esbuild@0.25.12`),
/// and the flag survives either way.
#[tokio::test]
async fn full_metadata_reads_the_full_packument_when_no_time_is_needed() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let mut corgi = serde_json::to_value(make_packument("foo", &["1.0.0"], "1.0.0")).unwrap();
    corgi["versions"]["1.0.0"]["hasInstallScript"] = serde_json::json!(true);
    let corgi_body = serde_json::to_vec(&corgi).unwrap();
    let mut full = serde_json::to_value(make_packument("foo", &["1.0.0"], "1.0.0")).unwrap();
    let version = full["versions"]["1.0.0"].as_object_mut().unwrap();
    version.shift_remove("hasInstallScript");
    let license = serde_json::json!([{"type": "BSD", "url": "https://example.com/BSD"}, "MIT"]);
    version.insert("license".into(), license.clone());
    for key in aube_registry::NpmOnly::KEYS {
        version.insert(key.into(), serde_json::json!([key]));
    }
    version.insert(
        "scripts".into(),
        serde_json::json!({"postinstall": "node install.js"}),
    );
    let full_body = serde_json::to_vec(&full).unwrap();

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let registry = format!("http://{}/", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                break;
            };
            let corgi_body = corgi_body.clone();
            let full_body = full_body.clone();
            tokio::spawn(async move {
                let mut buf = vec![0_u8; 4096];
                let n = socket.read(&mut buf).await.unwrap_or(0);
                let request = String::from_utf8_lossy(&buf[..n]);
                let body = if request.contains("application/vnd.npm.install-v1+json") {
                    corgi_body
                } else {
                    full_body
                };
                let response = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                    body.len()
                );
                socket.write_all(response.as_bytes()).await.unwrap();
                socket.write_all(&body).await.unwrap();
            });
        }
    });

    let mut manifest = PackageJson::default();
    manifest
        .dependencies
        .insert("foo".to_string(), "1.0.0".to_string());
    let mut metadata = Vec::new();
    for full_metadata in [false, true] {
        let base = std::env::temp_dir().join(format!(
            "aube-resolver-full-metadata-{full_metadata}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let client = Arc::new(aube_registry::client::RegistryClient::new(&registry));
        let mut resolver = Resolver::new(client)
            .with_packument_cache(base.join("packuments"))
            .with_packument_full_cache(base.join("packuments-full"))
            .with_dependency_policy(crate::DependencyPolicy {
                trust_check: None,
                ..crate::DependencyPolicy::default()
            })
            .with_full_metadata(full_metadata);
        let graph = resolver
            .resolve(&manifest, None)
            .await
            .expect("clean resolve");
        let foo = graph.packages.values().find(|pkg| pkg.name == "foo");
        let foo = foo.expect("foo resolved");
        let npm_only: Vec<_> = aube_registry::NpmOnly::KEYS
            .iter()
            .map(|key| foo.npm_only.get(key).cloned())
            .collect();
        metadata.push((
            foo.license.declared().cloned(),
            npm_only,
            foo.has_install_script,
        ));
        let _ = std::fs::remove_dir_all(base);
    }
    server.abort();
    let declared = aube_registry::NpmOnly::KEYS
        .iter()
        .map(|key| Some(serde_json::json!([key])))
        .collect();
    assert_eq!(
        metadata,
        [
            (None, vec![None; aube_registry::NpmOnly::KEYS.len()], true),
            (Some(license), declared, true)
        ],
        "(license, NpmOnly keys, hasInstallScript) from the abbreviated, then the full packument"
    );
}

/// A registry serving `foo@1.0.0` as an abbreviated document (no license, no
/// `time`) or a full one (`license: MIT`, `time`), with an ETag, answering a
/// conditional request with 304, and every request with `status` while that
/// is non-zero. Counts requests.
async fn serve_both_packument_documents(
    status: Arc<std::sync::atomic::AtomicU16>,
) -> (
    String,
    Arc<std::sync::atomic::AtomicUsize>,
    tokio::task::JoinHandle<()>,
) {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let corgi_body = serde_json::to_vec(&make_packument("foo", &["1.0.0"], "1.0.0")).unwrap();
    let mut full = serde_json::to_value(make_packument("foo", &["1.0.0"], "1.0.0")).unwrap();
    full["versions"]["1.0.0"]["license"] = serde_json::json!("MIT");
    full["time"] = serde_json::json!({"1.0.0": "2020-01-01T00:00:00.000Z"});
    let full_body = serde_json::to_vec(&full).unwrap();

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let registry = format!("http://{}/", listener.local_addr().unwrap());
    let requests = Arc::new(AtomicUsize::new(0));
    let server = {
        let requests = requests.clone();
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                requests.fetch_add(1, Ordering::SeqCst);
                let corgi_body = corgi_body.clone();
                let full_body = full_body.clone();
                let status = status.load(Ordering::SeqCst);
                tokio::spawn(async move {
                    let mut buf = vec![0_u8; 4096];
                    let n = socket.read(&mut buf).await.unwrap_or(0);
                    let request = String::from_utf8_lossy(&buf[..n]).to_ascii_lowercase();
                    if status != 0 {
                        let head = format!(
                            "HTTP/1.1 {status} Error\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"
                        );
                        socket.write_all(head.as_bytes()).await.unwrap();
                        return;
                    }
                    if request.contains("if-none-match") {
                        let head = "HTTP/1.1 304 Not Modified\r\netag: \"v1\"\r\ncontent-length: 0\r\nconnection: close\r\n\r\n";
                        socket.write_all(head.as_bytes()).await.unwrap();
                        return;
                    }
                    let body = if request.contains("application/vnd.npm.install-v1+json") {
                        corgi_body
                    } else {
                        full_body
                    };
                    let head = format!(
                        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\netag: \"v1\"\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                        body.len()
                    );
                    socket.write_all(head.as_bytes()).await.unwrap();
                    socket.write_all(&body).await.unwrap();
                });
            }
        })
    };
    (registry, requests, server)
}

/// What a resolve reads from `foo`'s packument.
#[derive(Debug, Clone, Copy, PartialEq)]
enum PackumentRead {
    Abbreviated,
    /// npm's lockfile records `license`.
    License,
    /// `trustPolicy=no-downgrade` reads `time`.
    Time,
}

/// The license `foo` resolves with against `registry`, caching under
/// `cache`, or the resolve's error. The client makes one attempt per request,
/// so a registry out of reach fails at once rather than after the backoff.
async fn resolve_foo_license(
    registry: &str,
    cache: &std::path::Path,
    read: PackumentRead,
    mode: aube_registry::NetworkMode,
) -> Result<Option<String>, String> {
    use aube_registry::config::{FetchPolicy, NpmConfig, normalize_registry_url_pub};
    let client = Arc::new(
        aube_registry::client::RegistryClient::from_config_with_policy(
            NpmConfig {
                registry: normalize_registry_url_pub(registry),
                ..Default::default()
            },
            FetchPolicy {
                retries: 0,
                ..Default::default()
            },
        )
        .with_network_mode(mode),
    );
    let trust_check = (read == PackumentRead::Time).then(crate::TrustCheck::default);
    let mut resolver = Resolver::new(client)
        .with_packument_cache(cache.join("packuments"))
        .with_packument_full_cache(cache.join("packuments-full"))
        .with_dependency_policy(crate::DependencyPolicy {
            trust_check,
            ..crate::DependencyPolicy::default()
        })
        .with_full_metadata(read == PackumentRead::License);
    let mut manifest = PackageJson::default();
    manifest
        .dependencies
        .insert("foo".to_string(), "1.0.0".to_string());
    match resolver.resolve(&manifest, None).await {
        Ok(graph) => Ok(graph.packages["foo@1.0.0"]
            .license
            .summary()
            .map(str::to_string)),
        Err(err) => Err(err.to_string()),
    }
}

/// A cache-trusting mode answers a packument miss with the other cache
/// tier's document where that one carries what the resolve reads: the full
/// document for an abbreviated read under `--prefer-offline` and
/// `--offline`; the abbreviated one for npm's `license` read only under
/// `--offline`, leaving the license unknown; nothing for a read of `time`.
#[tokio::test]
async fn a_packument_miss_reads_the_other_cache_tier_only_where_it_suffices() {
    use PackumentRead::{Abbreviated, License, Time};
    use aube_registry::NetworkMode::{Offline, Online, PreferOffline};
    use std::sync::atomic::Ordering;

    let (registry, requests, server) = serve_both_packument_documents(Default::default()).await;
    let resolve = |cache: &tempfile::TempDir, read, mode| {
        let (registry, cache) = (registry.clone(), cache.path().to_path_buf());
        async move { resolve_foo_license(&registry, &cache, read, mode).await }
    };

    let abbreviated_only = tempfile::tempdir().unwrap();
    let full_only = tempfile::tempdir().unwrap();
    assert_eq!(
        resolve(&abbreviated_only, Abbreviated, Online).await,
        Ok(None)
    );
    assert_eq!(
        resolve(&full_only, License, Online).await,
        Ok(Some("MIT".to_string()))
    );
    let online_requests = requests.load(Ordering::SeqCst);

    let mut answers = Vec::new();
    for (cache, read, mode) in [
        (&abbreviated_only, License, Offline),
        (&full_only, Abbreviated, Offline),
        (&full_only, Abbreviated, PreferOffline),
    ] {
        answers.push((read, mode, resolve(cache, read, mode).await));
    }
    assert_eq!(
        answers,
        [
            (License, Offline, Ok(None)),
            (Abbreviated, Offline, Ok(Some("MIT".to_string()))),
            (Abbreviated, PreferOffline, Ok(Some("MIT".to_string()))),
        ],
        "(read, mode, license) answered by the other tier"
    );
    let time = resolve(&abbreviated_only, Time, Offline).await;
    assert!(
        time.as_ref().is_err_and(|err| err.contains("offline")),
        "an offline resolve that needs `time` must not read the abbreviated document: {time:?}"
    );
    assert_eq!(
        requests.load(Ordering::SeqCst),
        online_requests,
        "the cache-trusting resolves asked the registry"
    );
    // `--prefer-offline` asks the registry for the license rather than
    // leaving it unknown.
    assert_eq!(
        resolve(&abbreviated_only, License, PreferOffline).await,
        Ok(Some("MIT".to_string()))
    );
    server.abort();
}

/// A request that gets no answer at all leaves the cache to answer as
/// `--offline` does: npm's `license` read takes the abbreviated document and
/// leaves the license unknown, an abbreviated read takes the full one, and a
/// read of `time` takes neither. A registry that answers, with a 500 too, is
/// not out of reach.
#[tokio::test]
async fn an_unreachable_registry_leaves_the_other_cache_tier_to_answer() {
    use PackumentRead::{Abbreviated, License, Time};
    use aube_registry::NetworkMode::{Online, PreferOffline};
    use std::sync::atomic::{AtomicU16, Ordering};

    let status = Arc::new(AtomicU16::new(0));
    let (registry, _, server) = serve_both_packument_documents(status.clone()).await;
    let resolve = |cache: &tempfile::TempDir, read, mode| {
        let (registry, cache) = (registry.clone(), cache.path().to_path_buf());
        async move { resolve_foo_license(&registry, &cache, read, mode).await }
    };
    let abbreviated_only = tempfile::tempdir().unwrap();
    let full_only = tempfile::tempdir().unwrap();
    assert_eq!(
        resolve(&abbreviated_only, Abbreviated, Online).await,
        Ok(None)
    );
    assert_eq!(
        resolve(&full_only, License, Online).await,
        Ok(Some("MIT".to_string()))
    );

    status.store(500, Ordering::SeqCst);
    let answered = resolve(&abbreviated_only, License, PreferOffline).await;
    assert!(
        answered.as_ref().is_err_and(|err| err.contains("500")),
        "a registry that answers 500 is not out of reach: {answered:?}"
    );

    server.abort();
    let _ = server.await;
    let mut answers = Vec::new();
    for (cache, read, mode) in [
        (&abbreviated_only, License, PreferOffline),
        (&abbreviated_only, License, Online),
        (&full_only, Abbreviated, Online),
    ] {
        answers.push((read, mode, resolve(cache, read, mode).await));
    }
    assert_eq!(
        answers,
        [
            (License, PreferOffline, Ok(None)),
            (License, Online, Ok(None)),
            (Abbreviated, Online, Ok(Some("MIT".to_string()))),
        ],
        "(read, mode, license) with nothing listening on the registry's port"
    );
    let time = resolve(&abbreviated_only, Time, Online).await;
    assert!(
        time.is_err(),
        "a resolve that needs `time` must not read the abbreviated document: {time:?}"
    );
}

/// An abbreviated-tier entry an older Nub wrote holds that version's parse.
/// `--offline` reads it only when nothing current is cached, and every other
/// mode refetches it in full rather than revalidating it.
#[tokio::test]
async fn an_entry_an_older_parse_wrote_answers_only_offline_and_last() {
    use PackumentRead::{Abbreviated, License, Time};
    use aube_registry::NetworkMode::{Offline, Online, PreferOffline};
    use std::sync::atomic::Ordering;

    let (registry, requests, server) = serve_both_packument_documents(Default::default()).await;
    let resolve = |cache: &tempfile::TempDir, read, mode| {
        let (registry, cache) = (registry.clone(), cache.path().to_path_buf());
        async move { resolve_foo_license(&registry, &cache, read, mode).await }
    };
    // The one abbreviated-tier entry under `cache`, as JSON.
    let entry = |cache: &tempfile::TempDir| {
        let mut dirs = vec![cache.path().join("packuments")];
        while let Some(dir) = dirs.pop() {
            for item in std::fs::read_dir(dir).unwrap().flatten() {
                let path = item.path();
                if path.is_dir() {
                    dirs.push(path);
                } else if path.extension().is_some_and(|ext| ext == "json") {
                    return path;
                }
            }
        }
        panic!("no abbreviated-tier entry cached");
    };
    let format = |cache: &tempfile::TempDir| {
        let json: serde_json::Value =
            serde_json::from_slice(&std::fs::read(entry(cache)).unwrap()).unwrap();
        json.get("format").cloned()
    };
    let write_as_an_older_parse = |cache: &tempfile::TempDir| {
        let path = entry(cache);
        let mut json: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        json.as_object_mut().unwrap().shift_remove("format");
        std::fs::write(&path, json.to_string()).unwrap();
    };

    let older_only = tempfile::tempdir().unwrap();
    let older_and_full = tempfile::tempdir().unwrap();
    for cache in [&older_only, &older_and_full] {
        assert_eq!(resolve(cache, Abbreviated, Online).await, Ok(None));
        write_as_an_older_parse(cache);
    }
    assert_eq!(
        resolve(&older_and_full, License, Online).await,
        Ok(Some("MIT".to_string()))
    );
    let online_requests = requests.load(Ordering::SeqCst);

    let mut answers = Vec::new();
    for (cache, read, mode) in [
        (&older_and_full, Abbreviated, Offline),
        (&older_only, Abbreviated, Offline),
        (&older_only, License, Offline),
    ] {
        answers.push((read, mode, resolve(cache, read, mode).await));
    }
    assert_eq!(
        answers,
        [
            (Abbreviated, Offline, Ok(Some("MIT".to_string()))),
            (Abbreviated, Offline, Ok(None)),
            (License, Offline, Ok(None)),
        ],
        "(read, mode, license): the full tier answers ahead of the older entry, which answers last"
    );
    let time = resolve(&older_only, Time, Offline).await;
    assert!(
        time.as_ref().is_err_and(|err| err.contains("offline")),
        "an offline resolve that needs `time` must not read the older entry: {time:?}"
    );
    assert_eq!(
        requests.load(Ordering::SeqCst),
        online_requests,
        "the offline resolves asked the registry"
    );

    // The registry answers a conditional request with 304, which would keep
    // the older parse.
    for (cache, mode) in [(&older_only, PreferOffline), (&older_and_full, Online)] {
        let before = requests.load(Ordering::SeqCst);
        assert_eq!(resolve(cache, Abbreviated, mode).await, Ok(None));
        assert_eq!(
            (requests.load(Ordering::SeqCst) - before, format(cache)),
            (
                1,
                Some(serde_json::json!(
                    aube_registry::client::PACKUMENT_CACHE_FORMAT
                ))
            ),
            "{mode:?}: (requests, rewritten entry's format)"
        );
    }
    server.abort();
}

#[tokio::test]
async fn trust_policy_no_downgrade_blocks_downgraded_install() {
    use aube_registry::Attestations;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    // Three versions of `foo`. 2.0.0 has provenance attestation;
    // 3.0.0 lost it (the supply-chain incident shape pnpm's check is
    // designed for). With trustPolicy=no-downgrade, picking 3.0.0
    // must fail with Error::TrustDowngrade.
    let mut packument = make_packument("foo", &["1.0.0", "2.0.0", "3.0.0"], "3.0.0");
    packument
        .time
        .insert("1.0.0".to_string(), "2025-01-01T00:00:00.000Z".to_string());
    packument
        .time
        .insert("2.0.0".to_string(), "2025-02-01T00:00:00.000Z".to_string());
    packument
        .time
        .insert("3.0.0".to_string(), "2025-03-01T00:00:00.000Z".to_string());
    let v2 = packument.versions.get_mut("2.0.0").unwrap();
    v2.dist.as_mut().unwrap().attestations = Some(Attestations {
        provenance: Some(serde_json::json!({
            "predicateType": "https://slsa.dev/provenance/v1"
        })),
    });
    let body = serde_json::to_vec(&packument).unwrap();

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let registry = format!("http://{}/", listener.local_addr().unwrap());
    let requests = Arc::new(AtomicUsize::new(0));
    let request_count = requests.clone();
    let server = tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                break;
            };
            request_count.fetch_add(1, Ordering::Relaxed);
            let body = body.clone();
            tokio::spawn(async move {
                let mut buf = [0_u8; 2048];
                let _ = socket.read(&mut buf).await;
                let response = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                    body.len()
                );
                socket.write_all(response.as_bytes()).await.unwrap();
                socket.write_all(&body).await.unwrap();
            });
        }
    });

    let base = std::env::temp_dir().join(format!(
        "aube-resolver-trust-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(base.join("packuments")).unwrap();
    std::fs::create_dir_all(base.join("packuments-full")).unwrap();

    let client = Arc::new(aube_registry::client::RegistryClient::new(&registry));
    let policy = crate::DependencyPolicy::default();
    let mut resolver = Resolver::new(client)
        .with_packument_cache(base.join("packuments"))
        .with_packument_full_cache(base.join("packuments-full"))
        .with_dependency_policy(policy);
    let mut manifest = PackageJson::default();
    manifest
        .dependencies
        .insert("foo".to_string(), "3.0.0".to_string());

    let err = resolver
        .resolve(&manifest, None)
        .await
        .expect_err("3.0.0 must be rejected as a trust downgrade");
    match err {
        Error::TrustDowngrade(d) => {
            assert_eq!(d.name, "foo");
            assert_eq!(d.picked_version, "3.0.0");
            assert_eq!(d.prior_version, "2.0.0");
            assert!(matches!(
                d.prior_evidence,
                crate::trust::TrustEvidence::Provenance
            ));
            assert!(d.current_evidence.is_none());
        }
        other => panic!("expected TrustDowngrade, got {other:?}"),
    }

    // Verify the suggested fix path actually unblocks the install.
    let excluded_policy = crate::DependencyPolicy {
        trust_check: Some(crate::TrustCheck {
            exclude: crate::TrustExcludeRules::parse(["foo@3.0.0"]).unwrap(),
            ..Default::default()
        }),
        ..Default::default()
    };
    let mut resolver = Resolver::new(Arc::new(aube_registry::client::RegistryClient::new(
        &registry,
    )))
    .with_packument_cache(base.join("packuments"))
    .with_packument_full_cache(base.join("packuments-full"))
    .with_dependency_policy(excluded_policy);
    let graph = resolver
        .resolve(&manifest, None)
        .await
        .expect("excluded version installs cleanly");
    assert!(graph_has_package(&graph, "foo", "3.0.0"));

    server.abort();
    let _ = std::fs::remove_dir_all(base);
}

/// The gate deadlock this backtracking exists to break, end to end through the
/// driver. `foo` mirrors `fastq`: two attested releases, then a hand-published
/// 2.0.2 that npm tagged `latest`. `^2.0.0` resolves to that head, the trust
/// gate refuses it, and before the fix the whole install aborted with a signed
/// 2.0.1 sitting inside the range. Now the resolver keeps walking down.
///
/// The second half is the invariant: `>=2.0.2` admits nothing but the refused
/// version, so the refusal still stands. Backtracking changes which version is
/// installed, never whether an untrusted one can be.
#[tokio::test]
async fn trust_policy_no_downgrade_backtracks_to_a_still_trusted_version() {
    use aube_registry::Attestations;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let mut packument = make_packument("foo", &["1.0.0", "2.0.0", "2.0.1", "2.0.2"], "2.0.2");
    for (ver, time) in [
        ("1.0.0", "2025-01-01T00:00:00.000Z"),
        ("2.0.0", "2025-02-01T00:00:00.000Z"),
        ("2.0.1", "2025-02-02T00:00:00.000Z"),
        ("2.0.2", "2025-03-01T00:00:00.000Z"),
    ] {
        packument.time.insert(ver.to_string(), time.to_string());
    }
    for ver in ["2.0.0", "2.0.1"] {
        packument
            .versions
            .get_mut(ver)
            .unwrap()
            .dist
            .as_mut()
            .unwrap()
            .attestations = Some(Attestations {
            provenance: Some(serde_json::json!({
                "predicateType": "https://slsa.dev/provenance/v1"
            })),
        });
    }
    let body = serde_json::to_vec(&packument).unwrap();

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let registry = format!("http://{}/", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                break;
            };
            let body = body.clone();
            tokio::spawn(async move {
                let mut buf = [0_u8; 2048];
                let _ = socket.read(&mut buf).await;
                let response = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                    body.len()
                );
                socket.write_all(response.as_bytes()).await.unwrap();
                socket.write_all(&body).await.unwrap();
            });
        }
    });

    let base = std::env::temp_dir().join(format!(
        "aube-resolver-trust-backtrack-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(base.join("packuments")).unwrap();
    std::fs::create_dir_all(base.join("packuments-full")).unwrap();

    let resolve_range = |range: &str| {
        let registry = registry.clone();
        let base = base.clone();
        let range = range.to_string();
        async move {
            let policy = crate::DependencyPolicy::default();
            let mut resolver = Resolver::new(Arc::new(aube_registry::client::RegistryClient::new(
                &registry,
            )))
            .with_packument_cache(base.join("packuments"))
            .with_packument_full_cache(base.join("packuments-full"))
            .with_dependency_policy(policy);
            let mut manifest = PackageJson::default();
            manifest.dependencies.insert("foo".to_string(), range);
            resolver.resolve(&manifest, None).await
        }
    };

    let graph = resolve_range("^2.0.0")
        .await
        .expect("the range still admits a signed 2.0.1");
    assert!(
        graph_has_package(&graph, "foo", "2.0.1"),
        "must fall back to the newest release that kept its provenance"
    );
    assert!(!graph_has_package(&graph, "foo", "2.0.2"));

    match resolve_range(">=2.0.2")
        .await
        .expect_err("nothing in this range keeps its evidence")
    {
        Error::TrustDowngrade(d) => assert_eq!(d.picked_version, "2.0.2"),
        other => panic!("expected TrustDowngrade, got {other:?}"),
    }

    server.abort();
    let _ = std::fs::remove_dir_all(base);
}

/// The `latest`-was-steered notice names the release-age limit, so a
/// pick the TRUST gate moved must not be reported under it. `bar@1.1.0` is
/// mature and tagged `latest`; only its missing attestation pushes the resolve
/// down to 1.0.0, and dlx — the only consumer of this notice — would otherwise
/// tell the user their tool is older because it was published too recently.
#[tokio::test]
async fn a_trust_repick_is_not_reported_as_an_age_gate_fallback() {
    use aube_registry::Attestations;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    const NAME: &str = "trust-repick-notice";
    let mut packument = make_packument(NAME, &["1.0.0", "1.1.0"], "1.1.0");
    packument
        .time
        .insert("1.0.0".to_string(), "2025-01-01T00:00:00.000Z".to_string());
    packument
        .time
        .insert("1.1.0".to_string(), "2025-02-01T00:00:00.000Z".to_string());
    packument
        .versions
        .get_mut("1.0.0")
        .unwrap()
        .dist
        .as_mut()
        .unwrap()
        .attestations = Some(Attestations {
        provenance: Some(serde_json::json!({
            "predicateType": "https://slsa.dev/provenance/v1"
        })),
    });
    let body = serde_json::to_vec(&packument).unwrap();

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let registry = format!("http://{}/", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                break;
            };
            let body = body.clone();
            tokio::spawn(async move {
                let mut buf = [0_u8; 2048];
                let _ = socket.read(&mut buf).await;
                let response = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                    body.len()
                );
                let _ = socket.write_all(response.as_bytes()).await;
                let _ = socket.write_all(&body).await;
            });
        }
    });

    let base = std::env::temp_dir().join(format!(
        "aube-resolver-trust-notice-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(base.join("packuments")).unwrap();
    std::fs::create_dir_all(base.join("packuments-full")).unwrap();

    let policy = crate::DependencyPolicy::default();
    let mut resolver = Resolver::new(Arc::new(aube_registry::client::RegistryClient::new(
        &registry,
    )))
    .with_packument_cache(base.join("packuments"))
    .with_packument_full_cache(base.join("packuments-full"))
    .with_dependency_policy(policy)
    .with_minimum_release_age(Some(MinimumReleaseAge {
        limit: AgeLimit::Minutes(60),
        strict: true,
        ..Default::default()
    }));
    let mut manifest = PackageJson::default();
    manifest
        .dependencies
        .insert(NAME.to_string(), "latest".to_string());

    aube_util::arm_age_gate_downgrade_collection();
    let resolved = resolver.resolve(&manifest, None).await;
    let downgrades = aube_util::take_age_gate_downgrades();
    server.abort();
    let _ = std::fs::remove_dir_all(base);

    let graph = resolved.expect("the signed 1.0.0 is still installable");
    assert!(graph_has_package(&graph, NAME, "1.0.0"));
    assert!(
        !downgrades.iter().any(|d| d.name == NAME),
        "the age gate admitted `latest`; only trust moved the pick: {downgrades:?}"
    );
}

#[test]
fn test_format_iso8601_known_epoch() {
    // 2024-01-01T00:00:00Z = 1704067200
    assert_eq!(
        format_iso8601_utc(1_704_067_200),
        "2024-01-01T00:00:00.000Z"
    );
    // 1970-01-01T00:00:00Z = 0
    assert_eq!(format_iso8601_utc(0), "1970-01-01T00:00:00.000Z");
}

/// Missing publish time under STRICT mode (#581): an undeterminable age never
/// silently clears the gate, but a packument whose `modified` predates the
/// cutoff still resolves offline from abbreviated metadata — the property that
/// keeps corgi registries usable. Lenient mode is pinned separately, below.
#[test]
fn pick_version_missing_time_fails_closed_unless_modified_proves_maturity() {
    const CUTOFF: &str = "2020-01-01T00:00:00.000Z";
    fn pick(p: &Packument) -> PickResult<'_> {
        pick_version(
            p,
            "^1.0.0",
            None,
            false,
            Some(CUTOFF),
            None,
            true,
            |_, _| false,
        )
    }

    // No per-version times and no `modified`: nothing proves either version is
    // old enough, so both are gated rather than waved through.
    let bare = make_packument("foo", &["1.0.0", "1.1.0"], "1.1.0");
    assert!(
        matches!(
            pick(&bare),
            PickResult::AgeGated(AgeGateCause::Undeterminable)
        ),
        "a packument with no time data at all must not clear the cutoff"
    );

    // `modified` is an upper bound on every version's publish time, so a
    // document last touched before the cutoff has no immature versions in it.
    let mut dormant = make_packument("foo", &["1.0.0", "1.1.0"], "1.1.0");
    dormant.modified = Some("2019-06-01T00:00:00.000Z".to_string());
    assert_eq!(
        pick(&dormant).unwrap().version,
        "1.1.0",
        "modified <= cutoff proves the whole document is mature"
    );

    // Same shape, but the document was touched after the cutoff — some version
    // in it is too new and we cannot tell which, so nothing is admitted.
    let mut churning = make_packument("foo", &["1.0.0", "1.1.0"], "1.1.0");
    churning.modified = Some("2026-06-01T00:00:00.000Z".to_string());
    assert!(
        matches!(
            pick(&churning),
            PickResult::AgeGated(AgeGateCause::Undeterminable)
        ),
        "modified > cutoff leaves each version's age undeterminable"
    );

    // A hole in an otherwise-populated map is anomalous, not a corgi payload:
    // 1.0.0 is dated and mature, 1.1.0 is undated and must be excluded even
    // though `modified` would have vouched for the document as a whole.
    let mut holed = make_packument("foo", &["1.0.0", "1.1.0"], "1.1.0");
    holed.modified = Some("2019-06-01T00:00:00.000Z".to_string());
    holed
        .time
        .insert("1.0.0".to_string(), "2019-01-01T00:00:00.000Z".to_string());
    assert_eq!(
        pick(&holed).unwrap().version,
        "1.0.0",
        "an undated version in a dated map is excluded, not admitted"
    );
}

/// When both refusals are in play, the provably-too-new one is what gets
/// reported: waiting or widening the window is a real remedy for it, and the
/// undateable wording would hide that. Only an all-undated range reports as
/// undeterminable.
#[test]
fn pick_version_reports_a_dated_too_new_candidate_over_an_undated_one() {
    const CUTOFF: &str = "2020-01-01T00:00:00.000Z";
    let mut mixed = make_packument("foo", &["1.0.0", "1.1.0"], "1.1.0");
    mixed.modified = Some("2026-06-01T00:00:00.000Z".to_string());
    // 1.0.0 is dated and too new; 1.1.0 is undated in a map the `created` /
    // `modified` bookkeeping keys do not populate, so its age is unprovable.
    mixed
        .time
        .insert("1.0.0".to_string(), "2024-01-01T00:00:00.000Z".to_string());
    assert!(matches!(
        pick_version(
            &mixed,
            "^1.0.0",
            None,
            false,
            Some(CUTOFF),
            None,
            true,
            |_, _| false,
        ),
        PickResult::AgeGated(AgeGateCause::TooNew)
    ));
}

/// Lenient mode keeps upstream aube's default: an undeterminable publish age
/// stays eligible rather than blocking. Only the embedder's strict posture
/// (which nub pins on) turns it into a wall, so this change is default-
/// preserving for standalone aube.
#[test]
fn pick_version_lenient_mode_keeps_undated_versions_eligible() {
    let bare = make_packument("foo", &["1.0.0", "1.1.0"], "1.1.0");
    let picked = pick_version(
        &bare,
        "^1.0.0",
        None,
        false,
        Some("2020-01-01T00:00:00.000Z"),
        None,
        false,
        |_, _| false,
    );
    assert_eq!(picked.unwrap().version, "1.1.0");
}

/// Measured with pnpm 10.34, 11.29 and 12.30, npm 11.20 and 12.2, and Bun 1.4.
#[test]
fn each_package_manager_has_its_own_rule_for_an_undated_version() {
    use UndatedVersions::{ByPackage, Passed, Refused};
    const OLD: &str = "2019-01-01T00:00:00.000Z";
    const YOUNG: &str = "2999-01-01T00:00:00.000Z";
    let times = [("1.0.0", OLD), ("1.1.0", OLD), ("1.2.0", YOUNG)];
    for (undated, expected) in [
        // pnpm 10, and Nub's own limit.
        (Refused, ["1.1.0", "unknown", "1.1.0", "1.1.0"]),
        // npm and Bun.
        (Passed, ["1.1.0", "1.2.0", "1.2.0", "1.1.0"]),
        // pnpm 11 and 12, and with `minimumReleaseAgeIgnoreMissingTime: false`.
        (
            ByPackage { pass: true },
            ["1.1.0", "1.2.0", "1.2.0", "1.2.0"],
        ),
        (
            ByPackage { pass: false },
            ["1.1.0", "unknown", "unknown", "unknown"],
        ),
    ] {
        let without = [
            &[][..],
            &["1.0.0", "1.1.0", "1.2.0"],
            &["1.2.0"],
            &["1.0.0"],
        ];
        for (left_out, expected) in without.into_iter().zip(expected) {
            for strict in [true, false] {
                let mut packument = make_packument("foo", &["1.0.0", "1.1.0", "1.2.0"], "1.2.0");
                let dated = times.iter().filter(|(it, _)| !left_out.contains(it));
                packument.time =
                    (dated.map(|(it, time)| (it.to_string(), time.to_string()))).collect();
                let limit = MinimumReleaseAge {
                    limit: AgeLimit::Minutes(24 * 60),
                    strict,
                    undated,
                    ..Default::default()
                };
                let pick =
                    pick_direct_version(&packument, "foo", "^1.0.0", Some(&limit), None, false);
                let picked = match &pick {
                    PickResult::Found(meta) => &meta.version,
                    PickResult::AgeGated(AgeGateCause::Undeterminable) => "unknown",
                    other => panic!("{other:?}"),
                };
                // A lenient limit of Nub's or pnpm 10's takes them as npm does.
                let expected = match (undated, left_out) {
                    (Refused, [_, ..]) if !strict && left_out != ["1.0.0"] => "1.2.0",
                    _ => expected,
                };
                assert_eq!(
                    picked, expected,
                    "{undated:?} without {left_out:?}, {strict}"
                );
            }
        }
    }
}

/// npm's full `time` map always carries `created`/`modified` bookkeeping keys
/// beside the version keys. A mirror that serves ONLY those must still read as
/// "no per-version times" and take the `modified` path, not as a fully-holed
/// map that gates everything.
#[test]
fn pick_version_treats_bookkeeping_only_time_map_as_timeless() {
    let cutoff = "2020-01-01T00:00:00.000Z";
    let mut p = make_packument("foo", &["1.0.0", "1.1.0"], "1.1.0");
    p.modified = Some("2019-06-01T00:00:00.000Z".to_string());
    p.time.insert(
        "created".to_string(),
        "2018-01-01T00:00:00.000Z".to_string(),
    );
    p.time.insert(
        "modified".to_string(),
        "2019-06-01T00:00:00.000Z".to_string(),
    );
    assert_eq!(
        pick_version(
            &p,
            "^1.0.0",
            None,
            false,
            Some(cutoff),
            None,
            true,
            |_, _| false
        )
        .unwrap()
        .version,
        "1.1.0"
    );
}

#[test]
fn test_pick_version_with_deps() {
    let mut packument = make_packument("foo", &["1.0.0"], "1.0.0");
    packument
        .versions
        .get_mut("1.0.0")
        .unwrap()
        .dependencies
        .insert("bar".to_string(), "^2.0.0".to_string());

    let result = pick_version(
        &packument,
        "^1.0.0",
        None,
        false,
        None,
        None,
        false,
        |_, _| false,
    )
    .unwrap();
    assert_eq!(result.dependencies.get("bar").unwrap(), "^2.0.0");
}

fn mk_locked(
    name: &str,
    version: &str,
    deps: &[(&str, &str)],
    peer_deps: &[(&str, &str)],
) -> LockedPackage {
    let mut dependencies = BTreeMap::new();
    for (n, v) in deps {
        dependencies.insert((*n).to_string(), (*v).to_string());
    }
    let mut peer_dependencies = BTreeMap::new();
    for (n, r) in peer_deps {
        peer_dependencies.insert((*n).to_string(), (*r).to_string());
    }
    LockedPackage {
        name: name.to_string(),
        version: version.to_string(),
        integrity: None,
        dependencies,
        peer_dependencies,
        peer_dependencies_meta: BTreeMap::new(),
        dep_path: format!("{name}@{version}"),
        ..Default::default()
    }
}

fn graph_has_package(graph: &LockfileGraph, name: &str, version: &str) -> bool {
    graph
        .packages
        .values()
        .any(|pkg| pkg.name == name && pkg.version == version)
}

fn graph_has_package_named(graph: &LockfileGraph, name: &str) -> bool {
    graph.packages.values().any(|pkg| pkg.name == name)
}

// Two packages peer-depend on each other:
//
//     a@1.0.0 -> dep=b@1.0.0, peer=b@^1
//     b@1.0.0 -> dep=a@1.0.0, peer=a@^1
//
// Every dep_path a `dependencies` tail names must be a package of the graph.
#[test]
fn apply_peer_contexts_handles_mutual_peer_cycle() {
    let a = mk_locked("a", "1.0.0", &[("b", "1.0.0")], &[("b", "^1")]);
    let b = mk_locked("b", "1.0.0", &[("a", "1.0.0")], &[("a", "^1")]);

    let mut packages = BTreeMap::new();
    packages.insert("a@1.0.0".to_string(), a);
    packages.insert("b@1.0.0".to_string(), b);

    let mut importers = BTreeMap::new();
    importers.insert(
        ".".to_string(),
        vec![DirectDep {
            name: "a".to_string(),
            dep_path: "a@1.0.0".to_string(),
            dep_type: DepType::Production,
            specifier: Some("^1".to_string()),
        }],
    );

    let canonical = LockfileGraph {
        importers,
        packages,
        ..Default::default()
    };
    let out = apply_peer_contexts(canonical, &PeerContextOptions::default());

    // Both packages got contextualized dep_paths with each other's
    // resolved version baked in.
    let a_key = "a@1.0.0(b@1.0.0)";
    let b_key = "b@1.0.0(a@1.0.0)";
    assert!(
        out.packages.contains_key(a_key),
        "expected {a_key} in {:?}",
        out.packages.keys().collect::<Vec<_>>()
    );
    assert!(
        out.packages.contains_key(b_key),
        "expected {b_key} in {:?}",
        out.packages.keys().collect::<Vec<_>>()
    );

    // Every referenced dependency tail resolves to a real entry in
    // out_packages — the cycle-break branch didn't leak a dangling
    // reference.
    for pkg in out.packages.values() {
        for (child_name, child_tail) in &pkg.dependencies {
            let child_key = format!("{child_name}@{child_tail}");
            assert!(
                out.packages.contains_key(&child_key),
                "dangling dep_path {child_key} referenced from {}",
                pkg.dep_path
            );
        }
    }

    // Importer's direct dep now points at the contextualized `a`.
    let root = out.importers.get(".").unwrap();
    assert_eq!(root.len(), 1);
    assert_eq!(root[0].dep_path, a_key);
}

// When a declared peer has its own resolved peers, the outer
// package's suffix must carry the *nested* form — this is what
// pnpm writes for React ecosystem projects where
// `@testing-library/react` peers on both `react` and `react-dom`,
// and `react-dom` itself peers on `react`. The expected snapshot
// key is `@testing-library/react@14(react-dom@18(react@18))(react@18)`.
//
// This test uses a simplified three-package fixture
// (consumer → adapter → core) where `core` is only a peer and
// `adapter` peers on `core`. The `consumer` peers on both and
// should serialize the `adapter` entry in its suffix with the
// nested `(core@...)` tail.
#[test]
fn apply_peer_contexts_produces_nested_peer_suffixes() {
    // consumer declares peers [adapter, core]. adapter declares
    // peer [core]. core has no deps or peers.
    let mut consumer = mk_locked(
        "consumer",
        "1.0.0",
        &[("adapter", "1.0.0"), ("core", "1.0.0")],
        &[("adapter", "^1"), ("core", "^1")],
    );
    consumer.dep_path = "consumer@1.0.0".to_string();

    let mut adapter = mk_locked("adapter", "1.0.0", &[("core", "1.0.0")], &[("core", "^1")]);
    adapter.dep_path = "adapter@1.0.0".to_string();

    let core = mk_locked("core", "1.0.0", &[], &[]);

    let mut packages = BTreeMap::new();
    packages.insert("consumer@1.0.0".to_string(), consumer);
    packages.insert("adapter@1.0.0".to_string(), adapter);
    packages.insert("core@1.0.0".to_string(), core);

    let mut importers = BTreeMap::new();
    importers.insert(
        ".".to_string(),
        vec![DirectDep {
            name: "consumer".to_string(),
            dep_path: "consumer@1.0.0".to_string(),
            dep_type: DepType::Production,
            specifier: Some("^1".to_string()),
        }],
    );

    let graph = LockfileGraph {
        importers,
        packages,
        ..Default::default()
    };
    let out = apply_peer_contexts(graph, &PeerContextOptions::default());

    // adapter's standalone key should have just its own peer (core).
    assert!(
        out.packages.contains_key("adapter@1.0.0(core@1.0.0)"),
        "expected nested adapter variant: {:?}",
        out.packages.keys().collect::<Vec<_>>()
    );

    // consumer's key should reference adapter's NESTED tail, i.e.
    // `(adapter@1.0.0(core@1.0.0))(core@1.0.0)` — that's the pnpm
    // byte-identical shape.
    let consumer_key = "consumer@1.0.0(adapter@1.0.0(core@1.0.0))(core@1.0.0)";
    assert!(
        out.packages.contains_key(consumer_key),
        "expected nested consumer key {consumer_key} in {:?}",
        out.packages.keys().collect::<Vec<_>>()
    );

    // Every referenced dependency tail must resolve to a real entry.
    for pkg in out.packages.values() {
        for (child_name, child_tail) in &pkg.dependencies {
            let child_key = format!("{child_name}@{child_tail}");
            assert!(
                out.packages.contains_key(&child_key),
                "dangling dep_path {child_key} referenced from {}",
                pkg.dep_path
            );
        }
    }
}

#[test]
fn a_long_chain_of_peers_is_named_in_full() {
    const PACKAGE_COUNT: usize = 18;
    let mut packages = BTreeMap::new();
    for index in 0..PACKAGE_COUNT {
        let name = format!("peer-{index:02}");
        let package = if index + 1 == PACKAGE_COUNT {
            mk_locked(&name, "1.0.0", &[], &[])
        } else {
            let child = format!("peer-{:02}", index + 1);
            mk_locked(&name, "1.0.0", &[(&child, "1.0.0")], &[(&child, "^1")])
        };
        packages.insert(package.dep_path.clone(), package);
    }

    let mut importers = BTreeMap::new();
    importers.insert(
        ".".to_string(),
        vec![DirectDep {
            name: "peer-00".to_string(),
            dep_path: "peer-00@1.0.0".to_string(),
            dep_type: DepType::Production,
            specifier: Some("^1".to_string()),
        }],
    );

    let graph = LockfileGraph {
        importers,
        packages,
        ..Default::default()
    };
    let out = apply_peer_contexts(graph, &PeerContextOptions::default());

    let expected = (0..PACKAGE_COUNT - 1).rev().fold(
        format!("peer-{:02}@1.0.0", PACKAGE_COUNT - 1),
        |nested, index| format!("peer-{index:02}@1.0.0({nested})"),
    );
    assert_eq!(out.importers["."][0].dep_path, expected);
    assert!(out.packages.contains_key(&expected));
}

// Repro for the johnpyp/aube-vite-peer-variant case: a workspace
// importer pins a peer version that DOESN'T satisfy a sibling's
// declared peer range, while the workspace ROOT pins a satisfying
// one. The peer context must follow node_modules-resolution order
// — closest-ancestor-wins, even when its version misses the range
// — and emit an unmet-peer warning rather than reaching past the
// importer to grab a more-distant matching version. Matches what
// pnpm and bun produce for the same shape.
#[test]
fn apply_peer_contexts_prefers_incompatible_ancestor_over_root() {
    // consumer peers on dep@^5. Workspace `app` directly depends on
    // BOTH consumer and dep@8 (out of range). Root pins dep@5 (in
    // range). The expected pick is the closest provider — `app`'s
    // dep@8 — not root's dep@5.
    let mut consumer = mk_locked("consumer", "1.0.0", &[], &[("dep", "^5")]);
    consumer.dep_path = "consumer@1.0.0".to_string();
    let dep5 = mk_locked("dep", "5.0.0", &[], &[]);
    let dep8 = mk_locked("dep", "8.0.0", &[], &[]);

    let mut packages = BTreeMap::new();
    packages.insert("consumer@1.0.0".to_string(), consumer);
    packages.insert("dep@5.0.0".to_string(), dep5);
    packages.insert("dep@8.0.0".to_string(), dep8);

    let mut importers = BTreeMap::new();
    importers.insert(
        ".".to_string(),
        vec![DirectDep {
            name: "dep".to_string(),
            dep_path: "dep@5.0.0".to_string(),
            dep_type: DepType::Production,
            specifier: Some("5.0.0".to_string()),
        }],
    );
    importers.insert(
        "packages/app".to_string(),
        vec![
            DirectDep {
                name: "consumer".to_string(),
                dep_path: "consumer@1.0.0".to_string(),
                dep_type: DepType::Production,
                specifier: Some("^1".to_string()),
            },
            DirectDep {
                name: "dep".to_string(),
                dep_path: "dep@8.0.0".to_string(),
                dep_type: DepType::Production,
                specifier: Some("8.0.0".to_string()),
            },
        ],
    );

    let graph = LockfileGraph {
        importers,
        packages,
        ..Default::default()
    };
    let out = apply_peer_contexts(graph, &PeerContextOptions::default());

    // consumer must follow `app`'s dep@8 (its actual node_modules
    // sibling), even though dep@8 doesn't satisfy `^5`.
    assert!(
        out.packages.contains_key("consumer@1.0.0(dep@8.0.0)"),
        "consumer must pick app's incompatible dep@8 over root's compatible dep@5: {:?}",
        out.packages.keys().collect::<Vec<_>>()
    );
    assert!(
        !out.packages.contains_key("consumer@1.0.0(dep@5.0.0)"),
        "consumer was incorrectly pinned to root's dep@5: {:?}",
        out.packages.keys().collect::<Vec<_>>()
    );

    // detect_unmet_peers should flag the mismatch so the CLI prints
    // a warning, matching pnpm/bun behavior.
    let unmet = detect_unmet_peers(&out);
    assert!(
        unmet
            .iter()
            .any(|u| u.peer_name == "dep" && u.found.as_deref() == Some("8.0.0")),
        "expected unmet-peer warning for consumer's dep peer: {unmet:?}"
    );
}

// Per-peer-range cross-subtree satisfaction: two sibling packages
// that declare peer react with INCOMPATIBLE ranges, in a project
// that depends on no react, should each end up pinned to the
// version satisfying their own range. The hoist can put only one
// of the two into the importer's scope, and pnpm installs neither.
#[test]
fn apply_peer_contexts_per_range_satisfaction() {
    // consumer17 wants react@^17. consumer18 wants react@^18.
    // Both peer on react. The graph has BOTH versions in play
    // (the BFS resolver already emits both when the ranges
    // conflict — see `resolved_versions` dedupe logic).
    let mut consumer17 = mk_locked(
        "consumer17",
        "1.0.0",
        &[("react", "17.0.2")],
        &[("react", "^17")],
    );
    consumer17.dep_path = "consumer17@1.0.0".to_string();

    let mut consumer18 = mk_locked(
        "consumer18",
        "1.0.0",
        &[("react", "18.2.0")],
        &[("react", "^18")],
    );
    consumer18.dep_path = "consumer18@1.0.0".to_string();

    let react17 = mk_locked("react", "17.0.2", &[], &[]);
    let react18 = mk_locked("react", "18.2.0", &[], &[]);

    let mut packages = BTreeMap::new();
    packages.insert("consumer17@1.0.0".to_string(), consumer17);
    packages.insert("consumer18@1.0.0".to_string(), consumer18);
    packages.insert("react@17.0.2".to_string(), react17);
    packages.insert("react@18.2.0".to_string(), react18);

    // Importer has BOTH consumers plus react@17 hoisted (the hoist
    // pass picks the first-encountered version).
    let mut importers = BTreeMap::new();
    importers.insert(
        ".".to_string(),
        vec![
            DirectDep {
                name: "consumer17".to_string(),
                dep_path: "consumer17@1.0.0".to_string(),
                dep_type: DepType::Production,
                specifier: Some("^1".to_string()),
            },
            DirectDep {
                name: "consumer18".to_string(),
                dep_path: "consumer18@1.0.0".to_string(),
                dep_type: DepType::Production,
                specifier: Some("^1".to_string()),
            },
            DirectDep {
                name: "react".to_string(),
                dep_path: "react@17.0.2".to_string(),
                dep_type: DepType::Production,
                specifier: Some("^17".to_string()),
            },
        ],
    );

    let graph = LockfileGraph {
        importers,
        packages,
        ..Default::default()
    };
    let hoisted = [(".".to_string(), BTreeSet::from(["react".to_string()]))];
    let options = PeerContextOptions::default();
    let out = apply_hoisted_peer_contexts(graph, &hoisted.into(), None, &options, None);

    // consumer17 should be suffixed with react@17 (satisfies ^17).
    assert!(
        out.packages.contains_key("consumer17@1.0.0(react@17.0.2)"),
        "consumer17 must pick react@17: {:?}",
        out.packages.keys().collect::<Vec<_>>()
    );
    // consumer18 must NOT reuse the hoisted react@17.0.2 — its own
    // declared range `^18` rejects it, so the peer-context pass
    // should fall back to the BFS-resolved react@18.2.0.
    assert!(
        out.packages.contains_key("consumer18@1.0.0(react@18.2.0)"),
        "consumer18 must fall back to react@18: {:?}",
        out.packages.keys().collect::<Vec<_>>()
    );
    // And specifically must NOT have been glued to react@17 just
    // because the ancestor scope happened to have it.
    assert!(
        !out.packages.contains_key("consumer18@1.0.0(react@17.0.2)"),
        "consumer18 was incorrectly pinned to react@17: {:?}",
        out.packages.keys().collect::<Vec<_>>()
    );
}

// A required peer that nothing on the package's path provides takes a version from
// elsewhere in the graph, and is named with that version's own peers.
#[test]
fn a_peer_found_elsewhere_in_the_graph_is_named_with_its_own_peers() {
    // helper@1.0.0 has its own peer `core`. `consumer` peers on
    // helper but has no entry for it in its `pkg.dependencies`,
    // so the scan is the only resolution source.
    let mut consumer = mk_locked("consumer", "1.0.0", &[], &[("helper", "^1")]);
    consumer.dep_path = "consumer@1.0.0".to_string();

    let helper = mk_locked("helper", "1.0.0", &[("core", "1.0.0")], &[("core", "^1")]);

    let mut core = mk_locked("core", "1.0.0", &[], &[]);
    core.dep_path = "core@1.0.0".to_string();

    let mut packages = BTreeMap::new();
    packages.insert("consumer@1.0.0".to_string(), consumer);
    packages.insert("helper@1.0.0".to_string(), helper);
    packages.insert("core@1.0.0".to_string(), core);

    let mut importers = BTreeMap::new();
    importers.insert(
        ".".to_string(),
        vec![DirectDep {
            name: "consumer".to_string(),
            dep_path: "consumer@1.0.0".to_string(),
            dep_type: DepType::Production,
            specifier: Some("^1".to_string()),
        }],
    );

    let graph = LockfileGraph {
        importers,
        packages,
        ..Default::default()
    };
    let out = apply_peer_contexts(graph, &PeerContextOptions::default());

    assert!(
        out.packages
            .contains_key("consumer@1.0.0(helper@1.0.0(core@1.0.0))"),
        "consumer must reference helper's contextualized tail: {:?}",
        out.packages.keys().collect::<Vec<_>>()
    );

    let consumer_out = out
        .packages
        .get("consumer@1.0.0(helper@1.0.0(core@1.0.0))")
        .unwrap();
    let helper_tail = consumer_out
        .dependencies
        .get("helper")
        .expect("consumer must wire helper as a dep");
    assert_eq!(helper_tail, "1.0.0(core@1.0.0)");
    let helper_key = format!("helper@{helper_tail}");
    assert!(
        out.packages.contains_key(&helper_key),
        "consumer.dependencies[helper] must resolve to an existing package key"
    );
}

/// `consumer` peers on `react-dom` and `react`, and `react-dom` on `react`.
fn peer_of_a_peer() -> LockfileGraph {
    let peers = [("react", "*"), ("react-dom", "*")];
    root_graph(
        vec![
            mk_locked("consumer", "1.0.0", &[], &peers),
            mk_locked("react-dom", "18.2.0", &[], &peers[..1]),
            mk_locked("react", "18.2.0", &[], &[]),
        ],
        &[
            ("consumer", "1.0.0"),
            ("react", "18.2.0"),
            ("react-dom", "18.2.0"),
        ],
    )
}

// pnpm 10, 11 and 12 write these keys, and refuse a frozen install from a
// lockfile written the other way.
#[test]
fn dedupe_peers_leaves_out_the_peers_of_a_peer() {
    for (dedupe_peers, key) in [
        (
            false,
            "consumer@1.0.0(react-dom@18.2.0(react@18.2.0))(react@18.2.0)",
        ),
        (true, "consumer@1.0.0(react-dom@18.2.0)(react@18.2.0)"),
    ] {
        let options = PeerContextOptions {
            dedupe_peers,
            ..PeerContextOptions::default()
        };
        let out = apply_peer_contexts(peer_of_a_peer(), &options);
        assert!(out.packages.contains_key(key), "{:?}", out.packages.keys());
        assert_edges_resolve(&out);
    }
}

// The cap applies to the suffix as it is written, so one that was hashed in its
// nested form comes back when the short form fits.
#[test]
fn dedupe_peers_measures_the_short_suffix() {
    let options = PeerContextOptions {
        dedupe_peers: true,
        peers_suffix_max_length: "(react-dom@18.2.0)(react@18.2.0)".len(),
        ..PeerContextOptions::default()
    };
    let out = apply_peer_contexts(peer_of_a_peer(), &options);
    let key = "consumer@1.0.0(react-dom@18.2.0)(react@18.2.0)";
    assert!(out.packages.contains_key(key), "{:?}", out.packages.keys());
    assert_edges_resolve(&out);
}

// Two projects give `react-dom` another `react`. The keys of `consumer` differ
// only in what `react-dom` resolved, so one copy is left: the one nearest to a
// project, as pnpm picks it. Nothing keeps the packages only the other one had.
#[test]
fn dedupe_peers_keeps_the_copy_nearest_to_a_project() {
    let dep = |name: &str, version: &str| DirectDep {
        name: name.to_string(),
        dep_path: format!("{name}@{version}"),
        dep_type: DepType::Production,
        specifier: Some(version.to_string()),
    };
    let react_dom = [("react-dom", "*")];
    let graph = LockfileGraph {
        importers: BTreeMap::from([
            (
                "packages/a".to_string(),
                vec![
                    dep("wrapper", "1.0.0"),
                    dep("react", "17.0.0"),
                    dep("react-dom", "18.2.0"),
                ],
            ),
            (
                "packages/b".to_string(),
                vec![
                    dep("consumer", "1.0.0"),
                    dep("react", "18.0.0"),
                    dep("react-dom", "18.2.0"),
                ],
            ),
        ]),
        packages: [
            mk_locked("wrapper", "1.0.0", &[("consumer", "1.0.0")], &[]),
            mk_locked("consumer", "1.0.0", &[], &react_dom),
            mk_locked("react-dom", "18.2.0", &[], &[("react", "*")]),
            mk_locked("react", "17.0.0", &[], &[]),
            mk_locked("react", "18.0.0", &[], &[]),
        ]
        .into_iter()
        .map(|pkg| (pkg.dep_path.clone(), pkg))
        .collect(),
        ..Default::default()
    };
    let options = PeerContextOptions {
        dedupe_peers: true,
        ..PeerContextOptions::default()
    };
    let out = apply_peer_contexts(graph.clone(), &options);
    let consumer = &out.packages["consumer@1.0.0(react-dom@18.2.0)"];
    assert_eq!(consumer.dependencies["react-dom"], "18.2.0(react@18.0.0)");
    assert_edges_resolve(&out);

    // With a lockfile of its own each project keeps its copy.
    let out = graph.map_projects(|project| apply_peer_contexts(project, &options));
    assert_edges_resolve(&out);
    let below = |key: &str, name: &str| {
        let tail = &out.packages[key].dependencies[name];
        format!("{name}@{tail}")
    };
    let direct = |project: &str| out.importers[project][0].dep_path.clone();
    let in_a = below(&direct("packages/a"), "consumer");
    for (consumer, react) in [
        (in_a, "react@17.0.0"),
        (direct("packages/b"), "react@18.0.0"),
    ] {
        let react_dom = below(&consumer, "react-dom");
        assert_eq!(below(&react_dom, "react"), react, "{consumer}");
    }
}

// Projects that each have a lockfile are resolved alone, and two of them can bind
// different peers of one version. Each keeps its own.
#[test]
fn dedupe_peers_tells_the_variants_of_separate_projects_apart() {
    let peers = [("foo", "^1"), ("bar", "^1")];
    let packages = [
        mk_locked("consumer", "1.0.0", &[], &peers),
        mk_locked("foo", "1.0.0", &[], &[]),
        mk_locked("bar", "1.0.0", &[], &[]),
    ];
    let project = |peer: &str| {
        let deps = ["consumer", peer].map(|name| DirectDep {
            name: name.to_string(),
            dep_path: format!("{name}@1.0.0"),
            dep_type: DepType::Production,
            specifier: Some("^1".to_string()),
        });
        (peer.to_string(), deps.to_vec())
    };
    let graph = LockfileGraph {
        importers: [project("foo"), project("bar")].into(),
        packages: packages.map(|it| (it.dep_path.clone(), it)).into(),
        ..Default::default()
    };
    let options = PeerContextOptions {
        dedupe_peers: true,
        ..PeerContextOptions::default()
    };
    let out = graph.map_projects(|project| apply_peer_contexts(project, &options));
    for peer in ["foo", "bar"] {
        let consumer = &out.packages[&out.importers[peer][0].dep_path];
        let bound: Vec<_> = consumer.dependencies.keys().collect();
        assert_eq!(bound, [peer], "project {peer}: {}", consumer.dep_path);
    }
}

fn assert_edges_resolve(graph: &LockfileGraph) {
    for (key, pkg) in &graph.packages {
        assert_eq!(key, &pkg.dep_path);
        for (name, tail) in &pkg.dependencies {
            let target = format!("{name}@{tail}");
            assert!(
                graph.packages.contains_key(&target),
                "{key} -> {target} is missing from {:?}",
                graph.packages.keys()
            );
        }
    }
}

// `resolve-peers-from-workspace-root=true` should satisfy an
// unresolved peer from the root importer's direct deps BEFORE the
// graph-wide scan tier. Fixture: workspace importer `packages/app`
// directly depends on `consumer`, which peers on react@>=17.
// `packages/app` itself has no react in its deps. Root importer
// pins `react@17.0.2`; the graph also contains `react@18.2.0`
// reachable via some other path. Because ancestor_scope for
// consumer is built from `packages/app`'s direct deps (NOT root's),
// react is missing from the ancestor chain — so only the
// root-tier and graph-scan tiers can satisfy it, and they resolve
// to different versions. Paired on/off assertions distinguish
// which tier ran.
#[test]
fn resolve_peers_from_workspace_root_prefers_root() {
    let build_graph = || {
        let mut consumer = mk_locked("consumer", "1.0.0", &[], &[("react", ">=17")]);
        consumer.dep_path = "consumer@1.0.0".to_string();
        let react17 = mk_locked("react", "17.0.2", &[], &[]);
        let react18 = mk_locked("react", "18.2.0", &[], &[]);

        let mut packages = BTreeMap::new();
        packages.insert("consumer@1.0.0".to_string(), consumer);
        packages.insert("react@17.0.2".to_string(), react17);
        packages.insert("react@18.2.0".to_string(), react18);

        let mut importers = BTreeMap::new();
        // Root importer: pins react@17.0.2. Feeds root_scope.
        importers.insert(
            ".".to_string(),
            vec![DirectDep {
                name: "react".to_string(),
                dep_path: "react@17.0.2".to_string(),
                dep_type: DepType::Production,
                specifier: Some("^17".to_string()),
            }],
        );
        // Workspace importer: depends on consumer, but does NOT
        // have react in its own direct deps. Consumer's
        // ancestor_scope therefore does not include react, forcing
        // peer resolution down to the root-or-scan tiers.
        importers.insert(
            "packages/app".to_string(),
            vec![DirectDep {
                name: "consumer".to_string(),
                dep_path: "consumer@1.0.0".to_string(),
                dep_type: DepType::Production,
                specifier: Some("^1".to_string()),
            }],
        );

        LockfileGraph {
            importers,
            packages,
            ..Default::default()
        }
    };

    let options_on = PeerContextOptions {
        resolve_from_workspace_root: true,
        ..PeerContextOptions::default()
    };
    let out_on = apply_peer_contexts(build_graph(), &options_on);
    assert!(
        out_on.packages.contains_key("consumer@1.0.0(react@17.0.2)"),
        "with flag on, consumer should resolve peer from workspace root (17.0.2): {:?}",
        out_on.packages.keys().collect::<Vec<_>>()
    );

    let options_off = PeerContextOptions {
        resolve_from_workspace_root: false,
        ..PeerContextOptions::default()
    };
    let out_off = apply_peer_contexts(build_graph(), &options_off);
    assert!(
        out_off
            .packages
            .contains_key("consumer@1.0.0(react@18.2.0)"),
        "with flag off, consumer should fall through to graph-wide scan (18.2.0): {:?}",
        out_off.packages.keys().collect::<Vec<_>>()
    );
}

#[test]
fn dedupe_peers_names_both_members_of_a_cycle() {
    let a = mk_locked("a", "1.0.0", &[("b", "1.0.0")], &[("b", "^1")]);
    let b = mk_locked("b", "1.0.0", &[("a", "1.0.0")], &[("a", "^1")]);
    let options = PeerContextOptions {
        dedupe_peers: true,
        ..PeerContextOptions::default()
    };
    let out = apply_peer_contexts(root_graph(vec![a, b], &[("a", "1.0.0")]), &options);
    let keys: Vec<&str> = out.packages.keys().map(String::as_str).collect();
    assert_eq!(keys, ["a@1.0.0(b@1.0.0)", "b@1.0.0(a@1.0.0)"]);
    assert_edges_resolve(&out);
}

// `typescript` declared as `npm:@typescript/typescript6@6.0.2`: pnpm names the peer
// by the package it is.
#[test]
fn a_peer_installed_under_an_alias_is_named_by_its_own_name() {
    let plugin = mk_locked("plugin", "1.0.0", &[], &[("lang", "*"), ("zed", "*")]);
    let mut lang = mk_locked("lang", "6.0.2", &[], &[("host", "*")]);
    lang.alias_of = Some("@scope/lang6".to_string());
    let graph = root_graph(
        vec![
            plugin,
            lang,
            mk_locked("host", "1.0.0", &[], &[]),
            mk_locked("zed", "1.0.0", &[], &[]),
        ],
        &[
            ("host", "1.0.0"),
            ("lang", "6.0.2"),
            ("plugin", "1.0.0"),
            ("zed", "1.0.0"),
        ],
    );
    let out = apply_peer_contexts(graph, &PeerContextOptions::default());
    let key = "plugin@1.0.0(@scope/lang6@6.0.2(host@1.0.0))(zed@1.0.0)";
    let plugin = out
        .packages
        .get(key)
        .unwrap_or_else(|| panic!("{key} missing from {:#?}", out.packages.keys()));
    assert_eq!(plugin.dependencies["lang"], "6.0.2(host@1.0.0)");
}

// A package whose only dep is another package that declares a peer
// should hoist that peer to the importer. The hoisted DirectDep carries
// the declared peer range as its specifier and inherits the requiring
// direct dependency's section classification.
#[test]
fn hoist_auto_installed_peers_hoists_unmet_peers_to_importer() {
    // consumer declares `peer react: ^17 || ^18` and already has
    // `react@18.2.0` wired via its auto-install dependencies map.
    let mut consumer = mk_locked(
        "consumer",
        "1.0.0",
        &[("react", "18.2.0")],
        &[("react", "^17 || ^18")],
    );
    consumer.dep_path = "consumer@1.0.0".to_string();

    let react = mk_locked("react", "18.2.0", &[], &[]);

    let mut packages = BTreeMap::new();
    packages.insert("consumer@1.0.0".to_string(), consumer);
    packages.insert("react@18.2.0".to_string(), react);

    let mut importers = BTreeMap::new();
    importers.insert(
        ".".to_string(),
        vec![DirectDep {
            name: "consumer".to_string(),
            dep_path: "consumer@1.0.0".to_string(),
            dep_type: DepType::Production,
            specifier: Some("^1".to_string()),
        }],
    );

    let graph = LockfileGraph {
        importers,
        packages,
        ..Default::default()
    };
    let (hoisted, _) = hoist_auto_installed_peers(graph, &PeerContextOptions::default());
    let root = hoisted.importers.get(".").unwrap();

    // Sorted by name → [consumer, react].
    assert_eq!(root.len(), 2);
    assert_eq!(root[0].name, "consumer");
    assert_eq!(root[1].name, "react");
    assert_eq!(root[1].dep_path, "react@18.2.0");
    assert_eq!(root[1].dep_type, DepType::Production);
    // Specifier carries the declared peer range verbatim.
    assert_eq!(root[1].specifier.as_deref(), Some("^17 || ^18"));
}

#[test]
fn a_hoisted_peer_is_found_by_the_key_that_names_its_registry() {
    let consumer = mk_locked("consumer", "1.0.0", &[], &[("react", "^18")]);
    let mut react = mk_locked("react", "18.2.0", &[], &[]);
    react.dep_path = "react@work:18.2.0".to_string();
    let root = DirectDep {
        name: "consumer".to_string(),
        dep_path: "consumer@1.0.0".to_string(),
        dep_type: DepType::Production,
        specifier: Some("^1".to_string()),
    };
    let packages = [consumer, react].map(|pkg| (pkg.dep_path.clone(), pkg));
    let graph = LockfileGraph {
        importers: [(".".to_string(), vec![root])].into(),
        packages: packages.into(),
        ..Default::default()
    };
    let (hoisted, _) = hoist_auto_installed_peers(graph, &PeerContextOptions::default());
    let keys = hoisted.importers["."]
        .iter()
        .map(|dep| dep.dep_path.as_str());
    let keys: Vec<_> = keys.collect();
    assert_eq!(keys, ["consumer@1.0.0", "react@work:18.2.0"]);
}

#[test]
fn hoist_auto_installed_peers_preserves_requirer_dep_type() {
    for dep_type in [DepType::Production, DepType::Dev, DepType::Optional] {
        let mut consumer = mk_locked(
            "consumer",
            "1.0.0",
            &[("react", "18.2.0")],
            &[("react", "^18")],
        );
        consumer.dep_path = "consumer@1.0.0".to_string();

        let mut packages = BTreeMap::new();
        packages.insert("consumer@1.0.0".to_string(), consumer);
        packages.insert(
            "react@18.2.0".to_string(),
            mk_locked("react", "18.2.0", &[], &[]),
        );

        let mut importers = BTreeMap::new();
        importers.insert(
            ".".to_string(),
            vec![DirectDep {
                name: "consumer".to_string(),
                dep_path: "consumer@1.0.0".to_string(),
                dep_type,
                specifier: Some("^1".to_string()),
            }],
        );

        let graph = LockfileGraph {
            importers,
            packages,
            ..Default::default()
        };
        let (hoisted, _) = hoist_auto_installed_peers(graph, &PeerContextOptions::default());
        let root = hoisted.importers.get(".").unwrap();
        let react = root.iter().find(|dep| dep.name == "react").unwrap();
        assert_eq!(react.dep_type, dep_type);
    }
}

#[test]
fn hoist_auto_installed_peers_promotes_shared_peer_dep_type() {
    for (first_type, second_type, expected) in [
        (DepType::Dev, DepType::Optional, DepType::Production),
        (DepType::Dev, DepType::Production, DepType::Production),
        (DepType::Optional, DepType::Production, DepType::Production),
    ] {
        let first = mk_locked(
            "first",
            "1.0.0",
            &[("react", "18.2.0")],
            &[("react", "^18")],
        );
        let second = mk_locked(
            "second",
            "1.0.0",
            &[("react", "18.2.0")],
            &[("react", "^18")],
        );

        let mut packages = BTreeMap::new();
        packages.insert("first@1.0.0".to_string(), first);
        packages.insert("second@1.0.0".to_string(), second);
        packages.insert(
            "react@18.2.0".to_string(),
            mk_locked("react", "18.2.0", &[], &[]),
        );

        let mut importers = BTreeMap::new();
        importers.insert(
            ".".to_string(),
            vec![
                DirectDep {
                    name: "first".to_string(),
                    dep_path: "first@1.0.0".to_string(),
                    dep_type: first_type,
                    specifier: Some("^1".to_string()),
                },
                DirectDep {
                    name: "second".to_string(),
                    dep_path: "second@1.0.0".to_string(),
                    dep_type: second_type,
                    specifier: Some("^1".to_string()),
                },
            ],
        );

        let graph = LockfileGraph {
            importers,
            packages,
            ..Default::default()
        };
        let (hoisted, _) = hoist_auto_installed_peers(graph, &PeerContextOptions::default());
        let root = hoisted.importers.get(".").unwrap();
        let react = root.iter().find(|dep| dep.name == "react").unwrap();
        assert_eq!(react.dep_type, expected);
    }
}

// Peers declared by transitive dependencies are still resolved and
// sibling-linked by the peer-context pass, but pnpm does not expose
// them as root importer deps or top-level node_modules entries.
#[test]
fn hoist_auto_installed_peers_does_not_hoist_transitive_peers_to_importer() {
    let parent = mk_locked("parent", "1.0.0", &[("consumer", "1.0.0")], &[]);
    let consumer = mk_locked(
        "consumer",
        "1.0.0",
        &[("react", "18.2.0")],
        &[("react", "^17 || ^18")],
    );
    let react = mk_locked("react", "18.2.0", &[], &[]);

    let mut packages = BTreeMap::new();
    packages.insert("parent@1.0.0".to_string(), parent);
    packages.insert("consumer@1.0.0".to_string(), consumer);
    packages.insert("react@18.2.0".to_string(), react);

    let mut importers = BTreeMap::new();
    importers.insert(
        ".".to_string(),
        vec![DirectDep {
            name: "parent".to_string(),
            dep_path: "parent@1.0.0".to_string(),
            dep_type: DepType::Production,
            specifier: Some("^1".to_string()),
        }],
    );

    let graph = LockfileGraph {
        importers,
        packages,
        ..Default::default()
    };
    let (hoisted, _) = hoist_auto_installed_peers(graph, &PeerContextOptions::default());
    let root = hoisted.importers.get(".").unwrap();

    assert_eq!(root.len(), 1);
    assert_eq!(root[0].name, "parent");
}

// pnpm 11 keeps peers of auto-installed peers contextual to the
// virtual store. If direct dep `consumer` peers on `plugin`, and the
// auto-installed `plugin` peers on `host`, only `plugin` becomes an
// importer dep; `host` is wired later by `apply_peer_contexts`.
#[test]
fn hoist_auto_installed_peers_does_not_hoist_auto_peer_peers_to_importer() {
    let consumer = mk_locked(
        "consumer",
        "1.0.0",
        &[("plugin", "2.0.0")],
        &[("plugin", "^2")],
    );
    let plugin = mk_locked("plugin", "2.0.0", &[("host", "3.0.0")], &[("host", "^3")]);
    let host = mk_locked("host", "3.0.0", &[], &[]);

    let mut packages = BTreeMap::new();
    packages.insert("consumer@1.0.0".to_string(), consumer);
    packages.insert("plugin@2.0.0".to_string(), plugin);
    packages.insert("host@3.0.0".to_string(), host);

    let mut importers = BTreeMap::new();
    importers.insert(
        ".".to_string(),
        vec![DirectDep {
            name: "consumer".to_string(),
            dep_path: "consumer@1.0.0".to_string(),
            dep_type: DepType::Production,
            specifier: Some("^1".to_string()),
        }],
    );

    let graph = LockfileGraph {
        importers,
        packages,
        ..Default::default()
    };
    let (hoisted, _) = hoist_auto_installed_peers(graph, &PeerContextOptions::default());
    let root = hoisted.importers.get(".").unwrap();

    assert_eq!(root.len(), 2);
    assert_eq!(root[0].name, "consumer");
    assert_eq!(root[1].name, "plugin");
    assert_eq!(root[1].dep_path, "plugin@2.0.0");
}

// pnpm's `auto-install-peers` only fills in *required* peers — an
// optional peer (`peerDependenciesMeta.optional = true`) is never
// promoted to the importer, even when another dependency already
// pulled a matching version into the graph. Without the skip, the
// hoist pass would surface `node-sass` as an importer direct dep
// (lockfile importers entry + top-level node_modules symlink) where
// pnpm has none. The required peer alongside proves the skip is
// targeted.
#[test]
fn hoist_auto_installed_peers_skips_optional_peers() {
    let mut loader = mk_locked(
        "loader",
        "1.0.0",
        &[("webpack", "5.0.0")],
        &[("webpack", "^5"), ("node-sass", "^9")],
    );
    loader.peer_dependencies_meta.insert(
        "node-sass".to_string(),
        aube_lockfile::PeerDepMeta { optional: true },
    );
    // `node-sass` is in the graph anyway — a second direct dep
    // depends on it as a regular dependency.
    let legacy = mk_locked("legacy", "1.0.0", &[("node-sass", "9.0.0")], &[]);
    let node_sass = mk_locked("node-sass", "9.0.0", &[], &[]);
    let webpack = mk_locked("webpack", "5.0.0", &[], &[]);

    let mut packages = BTreeMap::new();
    packages.insert("loader@1.0.0".to_string(), loader);
    packages.insert("legacy@1.0.0".to_string(), legacy);
    packages.insert("node-sass@9.0.0".to_string(), node_sass);
    packages.insert("webpack@5.0.0".to_string(), webpack);

    let mut importers = BTreeMap::new();
    importers.insert(
        ".".to_string(),
        vec![
            DirectDep {
                name: "loader".to_string(),
                dep_path: "loader@1.0.0".to_string(),
                dep_type: DepType::Production,
                specifier: Some("^1".to_string()),
            },
            DirectDep {
                name: "legacy".to_string(),
                dep_path: "legacy@1.0.0".to_string(),
                dep_type: DepType::Production,
                specifier: Some("^1".to_string()),
            },
        ],
    );

    let graph = LockfileGraph {
        importers,
        packages,
        ..Default::default()
    };
    let (hoisted, _) = hoist_auto_installed_peers(graph, &PeerContextOptions::default());
    let root = hoisted.importers.get(".").unwrap();

    // The required peer `webpack` hoists; the optional peer
    // `node-sass` does not, despite being resolved in the graph.
    assert_eq!(root.len(), 3);
    assert!(root.iter().any(|d| d.name == "webpack"));
    assert!(
        root.iter().all(|d| d.name != "node-sass"),
        "optional peer must not be hoisted to the importer"
    );
}

// If the peer is already in the importer's direct deps, hoist is a
// no-op — we don't duplicate or shadow the user's own specifier.
#[test]
fn hoist_auto_installed_peers_leaves_already_satisfied_peers_alone() {
    let consumer = mk_locked(
        "consumer",
        "1.0.0",
        &[("react", "17.0.2")],
        &[("react", "^17 || ^18")],
    );
    let react = mk_locked("react", "17.0.2", &[], &[]);

    let mut packages = BTreeMap::new();
    packages.insert("consumer@1.0.0".to_string(), consumer);
    packages.insert("react@17.0.2".to_string(), react);

    let mut importers = BTreeMap::new();
    importers.insert(
        ".".to_string(),
        vec![
            DirectDep {
                name: "consumer".to_string(),
                dep_path: "consumer@1.0.0".to_string(),
                dep_type: DepType::Production,
                specifier: Some("^1".to_string()),
            },
            DirectDep {
                name: "react".to_string(),
                dep_path: "react@17.0.2".to_string(),
                dep_type: DepType::Production,
                specifier: Some("17.0.2".to_string()),
            },
        ],
    );

    let graph = LockfileGraph {
        importers,
        packages,
        ..Default::default()
    };
    let (hoisted, _) = hoist_auto_installed_peers(graph, &PeerContextOptions::default());
    let root = hoisted.importers.get(".").unwrap();

    // Still just the two original entries — no extra react snuck in.
    assert_eq!(root.len(), 2);
    let react_dep = root.iter().find(|d| d.name == "react").unwrap();
    // The user's own pin (17.0.2) survives — not clobbered by the
    // peer range.
    assert_eq!(react_dep.specifier.as_deref(), Some("17.0.2"));
}

// The hoist is scaffolding for the peer-context pass; once stripped,
// the importer must mirror the manifest exactly — pnpm 10 never writes
// auto-installed peers as importer specifiers (`pnpm install
// --frozen-lockfile` rejects a lockfile that has them), and the
// resolved peer must survive in `packages` for snapshot wiring.
#[test]
fn remove_auto_installed_peers_restores_manifest_shaped_importers() {
    let mut consumer = mk_locked(
        "consumer",
        "1.0.0",
        &[("react", "18.2.0")],
        &[("react", "^17 || ^18")],
    );
    consumer.dep_path = "consumer@1.0.0".to_string();
    let react = mk_locked("react", "18.2.0", &[], &[]);

    let mut packages = BTreeMap::new();
    packages.insert("consumer@1.0.0".to_string(), consumer);
    packages.insert("react@18.2.0".to_string(), react);

    let mut importers = BTreeMap::new();
    importers.insert(
        ".".to_string(),
        vec![DirectDep {
            name: "consumer".to_string(),
            dep_path: "consumer@1.0.0".to_string(),
            dep_type: DepType::Production,
            specifier: Some("^1".to_string()),
        }],
    );

    let graph = LockfileGraph {
        importers,
        packages,
        ..Default::default()
    };
    let (mut hoisted, auto_installed) =
        hoist_auto_installed_peers(graph, &PeerContextOptions::default());

    // The hoist reports exactly what it added: react into ".".
    assert_eq!(auto_installed.len(), 1, "expected one importer touched");
    assert!(auto_installed.get(".").unwrap().contains("react"));
    assert_eq!(hoisted.importers.get(".").unwrap().len(), 2);

    remove_auto_installed_peers(&mut hoisted, &auto_installed);

    // Importer is back to the manifest's single direct dep…
    let root = hoisted.importers.get(".").unwrap();
    assert_eq!(root.len(), 1, "auto-installed peer must not stay hoisted");
    assert_eq!(root[0].name, "consumer");
    // …while the resolved peer stays in the package graph for the
    // peer-context/snapshot wiring.
    assert!(hoisted.packages.contains_key("react@18.2.0"));
}

// `detect_unmet_peers` should flag a package whose declared peer
// range isn't satisfied by whatever the graph ends up providing.
// This is the core case: user pins `react@15.7.0`, a consumer
// declares `peer react: ^18`, and we need a warning so the user
// knows their runtime will break.
#[test]
fn detect_unmet_peers_flags_version_mismatch() {
    let mut consumer = mk_locked(
        "consumer",
        "1.0.0",
        &[("react", "15.7.0")],
        &[("react", "^18")],
    );
    consumer.dep_path = "consumer@1.0.0(react@15.7.0)".to_string();

    let mut packages = BTreeMap::new();
    packages.insert(consumer.dep_path.clone(), consumer);

    let graph = LockfileGraph {
        importers: BTreeMap::new(),
        packages,
        ..Default::default()
    };

    let unmet = detect_unmet_peers(&graph);
    assert_eq!(unmet.len(), 1, "expected one unmet peer, got {unmet:?}");
    let u = &unmet[0];
    assert_eq!(u.from_name, "consumer");
    assert_eq!(u.peer_name, "react");
    assert_eq!(u.declared, "^18");
    assert_eq!(u.found.as_deref(), Some("15.7.0"));
}

// When the resolved version *does* satisfy the declared range, no
// warning should fire.
#[test]
fn detect_unmet_peers_silent_when_satisfied() {
    let mut consumer = mk_locked(
        "consumer",
        "1.0.0",
        &[("react", "18.2.0")],
        &[("react", "^17 || ^18")],
    );
    consumer.dep_path = "consumer@1.0.0(react@18.2.0)".to_string();

    let mut packages = BTreeMap::new();
    packages.insert(consumer.dep_path.clone(), consumer);

    let graph = LockfileGraph {
        importers: BTreeMap::new(),
        packages,
        ..Default::default()
    };
    assert!(detect_unmet_peers(&graph).is_empty());
}

// Peer declared but completely absent from `pkg.dependencies` —
// exercises the `found: None` branch that drives the "missing
// required peer" display path in `check_unmet_peers`. Rare in
// practice because the BFS peer walk usually drags *some* version
// in, but possible for corner cases (registry fetch failure, etc).
#[test]
fn detect_unmet_peers_flags_completely_missing_peer() {
    let mut consumer = mk_locked("consumer", "1.0.0", &[], &[("react", "^18")]);
    consumer.dep_path = "consumer@1.0.0".to_string();

    let mut packages = BTreeMap::new();
    packages.insert(consumer.dep_path.clone(), consumer);

    let graph = LockfileGraph {
        importers: BTreeMap::new(),
        packages,
        ..Default::default()
    };

    let unmet = detect_unmet_peers(&graph);
    assert_eq!(unmet.len(), 1);
    let u = &unmet[0];
    assert_eq!(u.from_name, "consumer");
    assert_eq!(u.peer_name, "react");
    assert_eq!(u.declared, "^18");
    assert_eq!(u.found, None);
}

// Optional peers are suppressed even when they would otherwise be
// flagged — matches pnpm's `peerDependenciesMeta.optional` behavior
// with `auto-install-peers=true`.
#[test]
fn detect_unmet_peers_skips_optional_peers() {
    let mut consumer = mk_locked(
        "consumer",
        "1.0.0",
        &[("react", "15.7.0")],
        &[("react", "^18")],
    );
    consumer.dep_path = "consumer@1.0.0(react@15.7.0)".to_string();
    consumer.peer_dependencies_meta.insert(
        "react".to_string(),
        aube_lockfile::PeerDepMeta { optional: true },
    );

    let mut packages = BTreeMap::new();
    packages.insert(consumer.dep_path.clone(), consumer);

    let graph = LockfileGraph {
        importers: BTreeMap::new(),
        packages,
        ..Default::default()
    };
    assert!(detect_unmet_peers(&graph).is_empty());
}

// Mutual dependency cycles must not hang the BFS resolver. The
// walker dedupes on `name@version`, so the second time the cycle
// brings us back to a package we already resolved, we wire the
// parent edge but skip recursing into its transitives.
//
//     cycle-a@1.0.0 -> cycle-b@1.0.0
//     cycle-b@1.0.0 -> cycle-a@1.0.0
#[tokio::test]
async fn resolve_terminates_on_dependency_cycle() {
    let mut a = make_packument("cycle-a", &["1.0.0"], "1.0.0");
    a.versions
        .get_mut("1.0.0")
        .unwrap()
        .dependencies
        .insert("cycle-b".to_string(), "1.0.0".to_string());
    let mut b = make_packument("cycle-b", &["1.0.0"], "1.0.0");
    b.versions
        .get_mut("1.0.0")
        .unwrap()
        .dependencies
        .insert("cycle-a".to_string(), "1.0.0".to_string());

    // The RegistryClient is never hit because we pre-seed the cache.
    let client = Arc::new(aube_registry::client::RegistryClient::new(
        "http://127.0.0.1:0",
    ));
    let mut resolver = Resolver::new(client);
    resolver
        .cache
        .insert(RegistryPackage::configured("cycle-a"), a);
    resolver
        .cache
        .insert(RegistryPackage::configured("cycle-b"), b);

    let mut manifest = PackageJson::default();
    manifest
        .dependencies
        .insert("cycle-a".to_string(), "1.0.0".to_string());

    let graph = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        resolver.resolve(&manifest, None),
    )
    .await
    .expect("resolver hung on dependency cycle")
    .expect("resolve failed");

    assert!(graph.packages.contains_key("cycle-a@1.0.0"));
    assert!(graph.packages.contains_key("cycle-b@1.0.0"));
    assert_eq!(
        graph.packages["cycle-a@1.0.0"].dependencies.get("cycle-b"),
        Some(&"1.0.0".to_string())
    );
    assert_eq!(
        graph.packages["cycle-b@1.0.0"].dependencies.get("cycle-a"),
        Some(&"1.0.0".to_string())
    );
}

// pnpm v11.5.0 fixed a dep-path calculation hang for an npm alias
// participating in a peer cycle. Keep the fixture small but preserve
// the shape: root installs `alias-a -> npm:real-a`, `real-a` peers on
// `b`, and `b` peers back on the alias name while depending on the
// same alias.
#[tokio::test]
async fn resolve_terminates_on_npm_alias_peer_cycle() {
    let mut real_a = make_packument("real-a", &["1.0.0"], "1.0.0");
    let real_a_meta = real_a.versions.get_mut("1.0.0").unwrap();
    real_a_meta
        .dependencies
        .insert("b".to_string(), "1.0.0".to_string());
    real_a_meta
        .peer_dependencies
        .insert("b".to_string(), "^1.0.0".to_string());

    let mut b = make_packument("b", &["1.0.0"], "1.0.0");
    let b_meta = b.versions.get_mut("1.0.0").unwrap();
    b_meta
        .dependencies
        .insert("alias-a".to_string(), "npm:real-a@1.0.0".to_string());
    b_meta
        .peer_dependencies
        .insert("alias-a".to_string(), "1.0.0".to_string());

    // The RegistryClient is never hit because we pre-seed the cache.
    let client = Arc::new(aube_registry::client::RegistryClient::new(
        "http://127.0.0.1:0",
    ));
    let mut resolver = Resolver::new(client);
    resolver
        .cache
        .insert(RegistryPackage::configured("real-a"), real_a);
    resolver.cache.insert(RegistryPackage::configured("b"), b);

    let mut manifest = PackageJson::default();
    manifest
        .dependencies
        .insert("alias-a".to_string(), "npm:real-a@1.0.0".to_string());
    manifest
        .dependencies
        .insert("b".to_string(), "1.0.0".to_string());

    let graph = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        resolver.resolve(&manifest, None),
    )
    .await
    .expect("resolver hung on npm-alias peer cycle")
    .expect("resolve failed");

    let alias_dep_path = graph
        .importers
        .get(".")
        .and_then(|deps| deps.iter().find(|dep| dep.name == "alias-a"))
        .map(|dep| dep.dep_path.as_str())
        .expect("root alias dependency should be present");
    let alias_pkg = graph
        .packages
        .get(alias_dep_path)
        .expect("alias package should be keyed by the alias dep_path");
    assert_eq!(alias_pkg.name, "alias-a");
    assert_eq!(alias_pkg.version, "1.0.0");
    assert_eq!(alias_pkg.alias_of.as_deref(), Some("real-a"));
    assert_eq!(alias_pkg.registry_name(), "real-a");
    assert!(
        graph
            .packages
            .keys()
            .all(|dep_path| !dep_path.starts_with("real-a@")),
        "alias package should not leak a real-name dep_path"
    );
    assert!(
        graph.packages.values().any(|pkg| pkg.name == "b"),
        "peer package should resolve"
    );
}

#[tokio::test]
async fn auto_install_peers_installs_missing_required_peer() {
    let mut consumer = make_packument("consumer", &["1.0.0"], "1.0.0");
    consumer
        .versions
        .get_mut("1.0.0")
        .unwrap()
        .peer_dependencies
        .insert("react".to_string(), "^18".to_string());
    let react = make_packument("react", &["18.2.0"], "18.2.0");

    let client = Arc::new(aube_registry::client::RegistryClient::new(
        "http://127.0.0.1:0",
    ));
    let mut resolver = Resolver::new(client);
    resolver
        .cache
        .insert(RegistryPackage::configured("consumer"), consumer);
    resolver
        .cache
        .insert(RegistryPackage::configured("react"), react);

    let mut manifest = PackageJson::default();
    manifest
        .dependencies
        .insert("consumer".to_string(), "1.0.0".to_string());

    let graph = resolver
        .resolve(&manifest, None)
        .await
        .expect("resolve failed");

    assert!(graph_has_package(&graph, "consumer", "1.0.0"));
    assert!(
        graph_has_package(&graph, "react", "18.2.0"),
        "missing required peer should be auto-installed"
    );
    let importer = graph.importers.get(".").unwrap();
    assert_eq!(
        importer
            .iter()
            .map(|dep| dep.name.as_str())
            .collect::<Vec<_>>(),
        vec!["consumer"],
        "a dependency's peer stays in its peer context instead of becoming an importer dependency"
    );
}

#[tokio::test]
async fn auto_install_peers_installs_importers_own_required_peer() {
    let react = make_packument("react", &["19.2.0"], "19.2.0");

    let client = Arc::new(aube_registry::client::RegistryClient::new(
        "http://127.0.0.1:0",
    ));
    let mut resolver = Resolver::new(client);
    resolver
        .cache
        .insert(RegistryPackage::configured("react"), react);

    let mut manifest = PackageJson::default();
    manifest
        .peer_dependencies
        .insert("react".to_string(), "19.2.0".to_string());

    let graph = resolver
        .resolve(&manifest, None)
        .await
        .expect("resolve failed");

    let importer = graph.importers.get(".").unwrap();
    assert_eq!(importer.len(), 1);
    assert_eq!(importer[0].name, "react");
    assert_eq!(importer[0].specifier.as_deref(), Some("19.2.0"));
    assert_eq!(importer[0].dep_type, DepType::Production);
    assert!(graph_has_package(&graph, "react", "19.2.0"));
}

#[tokio::test]
async fn auto_install_peers_skips_importers_own_optional_peer() {
    let react = make_packument("react", &["19.2.0"], "19.2.0");

    let client = Arc::new(aube_registry::client::RegistryClient::new(
        "http://127.0.0.1:0",
    ));
    let mut resolver = Resolver::new(client);
    resolver
        .cache
        .insert(RegistryPackage::configured("react"), react);

    let mut manifest = PackageJson::default();
    manifest
        .peer_dependencies
        .insert("react".to_string(), "19.2.0".to_string());
    manifest.extra.insert(
        "peerDependenciesMeta".to_string(),
        serde_json::json!({"react": {"optional": true}}),
    );

    let graph = resolver
        .resolve(&manifest, None)
        .await
        .expect("resolve failed");

    assert!(graph.importers.get(".").unwrap().is_empty());
    assert!(!graph_has_package(&graph, "react", "19.2.0"));
}

#[tokio::test]
async fn a_peer_a_workspace_member_satisfies_links_to_the_member() {
    let mut store = make_packument("store", &["1.2.0"], "1.2.0");
    store
        .versions
        .get_mut("1.2.0")
        .unwrap()
        .peer_dependencies
        .insert("react".to_string(), "^18.0.0".to_string());
    let client = Arc::new(aube_registry::client::RegistryClient::new(
        "http://127.0.0.1:0",
    ));
    let mut resolver = Resolver::new(client);
    resolver
        .cache
        .insert(RegistryPackage::configured("store"), store);

    let react = PackageJson {
        name: Some("react".to_string()),
        version: Some("18.2.0".to_string()),
        ..PackageJson::default()
    };
    let mut web = PackageJson {
        name: Some("web".to_string()),
        ..PackageJson::default()
    };
    web.dependencies
        .insert("store".to_string(), "1.2.0".to_string());
    web.dependencies
        .insert("react".to_string(), "workspace:*".to_string());

    let projects = [
        (".".to_string(), PackageJson::default()),
        ("packages/react".to_string(), react),
        ("packages/web".to_string(), web),
    ];
    let graph = resolver
        .resolve_workspace(&projects, None, &Members::new(&projects, "."))
        .await
        .expect("resolve failed");

    // pnpm 10 and 12 write `store@1.2.0(react@packages+react)` with
    // `react: link:packages/react`.
    let store = graph
        .packages
        .get("store@1.2.0(react@packages+react)")
        .unwrap_or_else(|| panic!("{:?}", graph.packages.keys().collect::<Vec<_>>()));
    let edge = &store.dependencies["react"];
    let target = &graph.packages[&format!("react@{edge}")];
    assert_eq!(
        target.local_source,
        Some(aube_lockfile::LocalSource::Link("packages/react".into()))
    );
    let web_react = graph.importers["packages/web"]
        .iter()
        .find(|dep| dep.name == "react")
        .unwrap();
    assert_eq!(
        web_react.dep_path, "react@18.2.0",
        "the importer's own link stays the workspace linker's"
    );
}

/// `"ui": "npm:other@^1.0.0"` asks the registry for `other`, though a member is
/// called `ui` and its version meets the range.
#[tokio::test]
async fn an_alias_keyed_like_a_member_is_the_package_it_names() {
    let client = Arc::new(aube_registry::client::RegistryClient::new(
        "http://127.0.0.1:0",
    ));
    let mut resolver = Resolver::new(client);
    resolver.cache.insert(
        RegistryPackage::configured("other"),
        make_packument("other", &["1.4.0"], "1.4.0"),
    );
    let member = |name: &str| PackageJson {
        name: Some(name.to_string()),
        version: Some("1.0.0".to_string()),
        ..PackageJson::default()
    };
    let mut web = member("web");
    web.dependencies
        .insert("ui".to_string(), "npm:other@^1.0.0".to_string());

    let projects = [
        (".".to_string(), PackageJson::default()),
        ("packages/ui".to_string(), member("ui")),
        ("packages/web".to_string(), web),
    ];
    let graph = resolver
        .resolve_workspace(&projects, None, &Members::new(&projects, "."))
        .await
        .expect("resolve failed");

    let dep = &graph.importers["packages/web"][0];
    let installed = graph
        .packages
        .get(&dep.dep_path)
        .unwrap_or_else(|| panic!("{} is the member", dep.dep_path));
    assert_eq!(installed.alias_of.as_deref(), Some("other"));
    assert_eq!(installed.version, "1.4.0");
}

/// `packages/web` depends on `react` at `react_spec`, on `store` with a `react`
/// peer, and on `uses-react` with an ordinary dependency on it. A member and the
/// registry both have `react` at 18.2.0.
async fn resolve_member_beside_registry_copy(react_spec: &str) -> LockfileGraph {
    let mut store = make_packument("store", &["1.2.0"], "1.2.0");
    store
        .versions
        .get_mut("1.2.0")
        .unwrap()
        .peer_dependencies
        .insert("react".to_string(), "^18.0.0".to_string());
    let mut uses_react = make_packument("uses-react", &["1.0.0"], "1.0.0");
    uses_react
        .versions
        .get_mut("1.0.0")
        .unwrap()
        .dependencies
        .insert("react".to_string(), "^18.0.0".to_string());
    let client = Arc::new(aube_registry::client::RegistryClient::new(
        "http://127.0.0.1:0",
    ));
    let mut resolver = Resolver::new(client);
    resolver
        .cache
        .insert(RegistryPackage::configured("store"), store);
    resolver
        .cache
        .insert(RegistryPackage::configured("uses-react"), uses_react);
    resolver.cache.insert(
        RegistryPackage::configured("react"),
        make_packument("react", &["18.2.0"], "18.2.0"),
    );

    let react = PackageJson {
        name: Some("react".to_string()),
        version: Some("18.2.0".to_string()),
        ..PackageJson::default()
    };
    let web = PackageJson {
        name: Some("web".to_string()),
        dependencies: [
            ("store".to_string(), "1.2.0".to_string()),
            ("uses-react".to_string(), "1.0.0".to_string()),
            ("react".to_string(), react_spec.to_string()),
        ]
        .into(),
        ..PackageJson::default()
    };

    let projects = [
        (".".to_string(), PackageJson::default()),
        ("packages/react".to_string(), react),
        ("packages/web".to_string(), web),
    ];
    resolver
        .resolve_workspace(&projects, None, &Members::new(&projects, "."))
        .await
        .expect("resolve failed")
}

// A compatibility-database peer is an edge of the graph that gets linked. It has to
// land on what the importer chose, with or without a registry copy at the member's
// version, and the member has to survive as a package for that edge to reach.
#[tokio::test]
async fn a_database_peer_lands_on_what_the_importer_chose() {
    let workspace = tempfile::tempdir().unwrap();
    let member = workspace.path().join("packages/react");
    std::fs::create_dir_all(&member).unwrap();
    std::fs::write(
        member.join("package.json"),
        r#"{ "name": "react", "version": "18.2.0" }"#,
    )
    .unwrap();
    for (react_spec, with_registry_copy, lands_on_member) in [
        ("workspace:*", false, true),
        ("workspace:*", true, true),
        ("latest", true, false),
    ] {
        let mut uses_react = make_packument("uses-react", &["1.0.0"], "1.0.0");
        uses_react
            .versions
            .get_mut("1.0.0")
            .unwrap()
            .dependencies
            .insert("react".to_string(), "^18.0.0".to_string());
        let client = Arc::new(aube_registry::client::RegistryClient::new(
            "http://127.0.0.1:0",
        ));
        let mut resolver = Resolver::new(client);
        resolver.cache.insert(
            RegistryPackage::configured("repaired"),
            make_packument("repaired", &["1.0.0"], "1.0.0"),
        );
        resolver
            .cache
            .insert(RegistryPackage::configured("uses-react"), uses_react);
        resolver.cache.insert(
            RegistryPackage::configured("react"),
            make_packument("react", &["18.2.0"], "18.2.0"),
        );

        let mut dependencies: BTreeMap<String, String> = [
            ("repaired".to_string(), "1.0.0".to_string()),
            ("react".to_string(), react_spec.to_string()),
        ]
        .into();
        if with_registry_copy {
            dependencies.insert("uses-react".to_string(), "1.0.0".to_string());
        }
        let web = PackageJson {
            name: Some("web".to_string()),
            dependencies,
            ..PackageJson::default()
        };
        let react = PackageJson {
            name: Some("react".to_string()),
            version: Some("18.2.0".to_string()),
            ..PackageJson::default()
        };
        let projects = [
            (".".to_string(), PackageJson::default()),
            ("packages/react".to_string(), react),
            ("packages/web".to_string(), web),
        ];
        let graph = resolver
            .resolve_workspace(&projects, None, &Members::new(&projects, "."))
            .await
            .expect("resolve failed");
        let entry = crate::PackageExtension {
            selector: "repaired@*".to_string(),
            database_peers: [("react".to_string(), "*".to_string())].into(),
            ..Default::default()
        };
        let peers = crate::DatabasePeers {
            extensions: &[entry],
            resolve_from_workspace_root: true,
            root_path_peers: Default::default(),
            lockfile_per_project: false,
        };
        let graph = peers.link(graph, workspace.path());

        let repaired = &graph.packages["repaired@1.0.0"];
        let target =
            aube_lockfile::resolve_dep_edge("react", &repaired.dependencies["react"], |k| {
                graph.packages.contains_key(k)
            })
            .unwrap_or_else(|| panic!("the repair must reach a package for {react_spec}"));
        assert_eq!(
            graph.packages[&target].local_source,
            lands_on_member.then(|| LocalSource::Link("packages/react".into())),
            "{react_spec}, registry copy: {with_registry_copy}"
        );
    }
}

// A repair's peers resolve like the package's own, as pnpm records them, and the
// package keeps the peers its manifest declares for the lockfiles that copy it:
// `debug@2.6.9` publishes none, and the compatibility database gives it
// `supports-color`.
#[tokio::test]
async fn a_repaired_package_keeps_the_peers_its_manifest_declares() {
    let optional = aube_registry::PeerDepMeta { optional: true };
    let client = Arc::new(aube_registry::client::RegistryClient::new(
        "http://127.0.0.1:0",
    ));
    let mut resolver = Resolver::new(client).with_dependency_policy(crate::DependencyPolicy {
        package_extensions: vec![crate::PackageExtension {
            selector: "debug@<4.2.0".to_string(),
            peer_dependencies_meta: [("supports-color".to_string(), optional.clone())].into(),
            ..Default::default()
        }],
        ..Default::default()
    });
    let mut debug = make_packument("debug", &["2.6.9", "4.3.7"], "4.3.7");
    debug
        .versions
        .get_mut("4.3.7")
        .unwrap()
        .peer_dependencies_meta
        .insert("supports-color".to_string(), optional);
    resolver
        .cache
        .insert(RegistryPackage::configured("debug"), debug);
    let mut newer = make_packument("newer", &["1.0.0"], "1.0.0");
    newer
        .versions
        .get_mut("1.0.0")
        .unwrap()
        .dependencies
        .insert("debug".to_string(), "4.3.7".to_string());
    resolver
        .cache
        .insert(RegistryPackage::configured("newer"), newer);
    let mut manifest = PackageJson::default();
    manifest
        .dependencies
        .extend([("debug", "2.6.9"), ("newer", "1.0.0")].map(|(n, v)| (n.into(), v.into())));

    let graph = resolver.resolve(&manifest, None).await.expect("resolve");

    let names = |peers: &BTreeMap<String, aube_lockfile::PeerDepMeta>| -> Vec<String> {
        peers.keys().cloned().collect()
    };
    let old = &graph.packages["debug@2.6.9"];
    assert_eq!(
        names(&old.peer_dependencies_meta),
        ["supports-color"],
        "the repair applies"
    );
    assert!(
        old.manifest_peer_dependencies_meta().is_empty()
            && old.manifest_peer_dependencies().next().is_none(),
        "debug@2.6.9's manifest declares no peers: {:?}",
        old.manifest_peers
    );
    let new = &graph.packages["debug@4.3.7"];
    assert_eq!(
        names(new.manifest_peer_dependencies_meta()),
        ["supports-color"]
    );
    assert!(
        new.manifest_peer_dependencies().next().is_none(),
        "a peer named only in peerDependenciesMeta is not declared: {:?}",
        new.manifest_peers
    );
}

// `workspace:*` and a registry package that happens to depend on the member's
// exact version name one key. The importer and its peer consumer have to stay on
// the member, and only the registry package's own dependency on the registry copy.
#[tokio::test]
async fn a_member_and_a_registry_package_at_one_version_stay_distinct() {
    let graph = resolve_member_beside_registry_copy("workspace:*").await;

    let member = Some(aube_lockfile::LocalSource::Link("packages/react".into()));
    let web_react = graph.importers["packages/web"]
        .iter()
        .find(|dep| dep.name == "react")
        .unwrap();
    assert_eq!(graph.packages[&web_react.dep_path].local_source, member);

    let store = graph
        .packages
        .get("store@1.2.0(react@packages+react)")
        .unwrap_or_else(|| panic!("{:?}", graph.packages.keys().collect::<Vec<_>>()));
    let peer = format!("react@{}", store.dependencies["react"]);
    assert_eq!(graph.packages[&peer].local_source, member);

    assert_eq!(
        graph.packages["uses-react@1.0.0"].dependencies["react"],
        "18.2.0"
    );
    assert!(graph.packages["react@18.2.0"].local_source.is_none());
}

// A dist-tag names a registry version, so the importer's choice has to survive the
// member sharing that version. It decides the peer consumer's provider too.
#[tokio::test]
async fn a_dist_tag_at_a_members_version_stays_on_the_registry() {
    let graph = resolve_member_beside_registry_copy("latest").await;

    let web_react = graph.importers["packages/web"]
        .iter()
        .find(|dep| dep.name == "react")
        .unwrap();
    assert_eq!(web_react.dep_path, "react@18.2.0");
    assert!(graph.packages["react@18.2.0"].local_source.is_none());
    assert_eq!(
        graph.packages["store@1.2.0(react@18.2.0)"].dependencies["react"],
        "18.2.0"
    );
    assert!(
        !graph
            .packages
            .values()
            .any(|pkg| matches!(pkg.local_source, Some(aube_lockfile::LocalSource::Link(_)))),
        "{:?}",
        graph.packages.keys().collect::<Vec<_>>()
    );
}

#[tokio::test]
async fn importer_peer_dependencies_are_seeded_as_direct_deps() {
    let zod = make_packument("zod", &["3.22.0"], "3.22.0");

    let client = Arc::new(aube_registry::client::RegistryClient::new(
        "http://127.0.0.1:0",
    ));
    let mut resolver = Resolver::new(client);
    resolver
        .cache
        .insert(RegistryPackage::configured("zod"), zod);

    let root = PackageJson::default();
    let mut ui = PackageJson::default();
    ui.peer_dependencies
        .insert("zod".to_string(), "^3.22.0".to_string());

    let graph = resolver
        .resolve_workspace(
            &[(".".to_string(), root), ("packages/ui".to_string(), ui)],
            None,
            &Members::default(),
        )
        .await
        .expect("resolve failed");

    let ui_deps = graph
        .importers
        .get("packages/ui")
        .expect("packages/ui importer");
    let zod_dep = ui_deps
        .iter()
        .find(|dep| dep.name == "zod")
        .expect("peer dependency should be a direct dep");
    assert_eq!(zod_dep.dep_type, DepType::Production);
    assert_eq!(zod_dep.specifier.as_deref(), Some("^3.22.0"));
    assert_eq!(zod_dep.dep_path, "zod@3.22.0");
}

#[tokio::test]
async fn auto_install_peers_false_skips_importer_peer_dependencies() {
    let zod = make_packument("zod", &["3.22.0"], "3.22.0");

    let client = Arc::new(aube_registry::client::RegistryClient::new(
        "http://127.0.0.1:0",
    ));
    let mut resolver = Resolver::new(client).with_auto_install_peers(false);
    resolver
        .cache
        .insert(RegistryPackage::configured("zod"), zod);

    let mut ui = PackageJson::default();
    ui.peer_dependencies
        .insert("zod".to_string(), "^3.22.0".to_string());

    let graph = resolver
        .resolve_workspace(
            &[("packages/ui".to_string(), ui)],
            None,
            &Members::default(),
        )
        .await
        .expect("resolve failed");

    assert!(graph.importers["packages/ui"].is_empty());
    assert!(
        !graph_has_package(&graph, "zod", "3.22.0"),
        "auto-install-peers=false should not install importer peers"
    );
}

#[tokio::test]
async fn importer_optional_peer_dependencies_are_not_seeded() {
    let zod = make_packument("zod", &["3.22.0"], "3.22.0");

    let client = Arc::new(aube_registry::client::RegistryClient::new(
        "http://127.0.0.1:0",
    ));
    let mut resolver = Resolver::new(client);
    resolver
        .cache
        .insert(RegistryPackage::configured("zod"), zod);

    let mut ui = PackageJson::default();
    ui.peer_dependencies
        .insert("zod".to_string(), "^3.22.0".to_string());
    ui.extra.insert(
        "peerDependenciesMeta".to_string(),
        serde_json::json!({"zod": {"optional": true}}),
    );

    let graph = resolver
        .resolve_workspace(
            &[("packages/ui".to_string(), ui)],
            None,
            &Members::default(),
        )
        .await
        .expect("resolve failed");

    assert!(graph.importers["packages/ui"].is_empty());
    assert!(
        !graph_has_package(&graph, "zod", "3.22.0"),
        "optional importer peers should not be auto-installed"
    );
}

#[tokio::test]
async fn importer_peer_dependencies_do_not_duplicate_declared_deps() {
    let zod = make_packument("zod", &["3.22.0", "3.23.0"], "3.23.0");

    let client = Arc::new(aube_registry::client::RegistryClient::new(
        "http://127.0.0.1:0",
    ));
    let mut resolver = Resolver::new(client);
    resolver
        .cache
        .insert(RegistryPackage::configured("zod"), zod);

    let mut ui = PackageJson::default();
    ui.dependencies
        .insert("zod".to_string(), "3.22.0".to_string());
    ui.peer_dependencies
        .insert("zod".to_string(), "^3.0.0".to_string());

    let graph = resolver
        .resolve_workspace(
            &[("packages/ui".to_string(), ui)],
            None,
            &Members::default(),
        )
        .await
        .expect("resolve failed");

    let ui_deps = graph.importers.get("packages/ui").unwrap();
    assert_eq!(ui_deps.len(), 1);
    assert_eq!(ui_deps[0].name, "zod");
    assert_eq!(ui_deps[0].specifier.as_deref(), Some("3.22.0"));
    assert_eq!(ui_deps[0].dep_path, "zod@3.22.0");
}

#[tokio::test]
async fn importer_peer_dependencies_resolve_per_importer_range() {
    let host = make_packument("host", &["1.0.0", "2.0.0"], "2.0.0");

    let client = Arc::new(aube_registry::client::RegistryClient::new(
        "http://127.0.0.1:0",
    ));
    let mut resolver = Resolver::new(client);
    resolver
        .cache
        .insert(RegistryPackage::configured("host"), host);

    let mut one = PackageJson::default();
    one.peer_dependencies
        .insert("host".to_string(), "^1.0.0".to_string());
    let mut two = PackageJson::default();
    two.peer_dependencies
        .insert("host".to_string(), "^2.0.0".to_string());

    let graph = resolver
        .resolve_workspace(
            &[
                ("packages/one".to_string(), one),
                ("packages/two".to_string(), two),
            ],
            None,
            &Members::default(),
        )
        .await
        .expect("resolve failed");

    assert_eq!(graph.importers["packages/one"][0].dep_path, "host@1.0.0");
    assert_eq!(graph.importers["packages/two"][0].dep_path, "host@2.0.0");
}

#[tokio::test]
async fn auto_install_peers_uses_importer_declared_peer_name_without_extra_version() {
    let mut plugin = make_packument("plugin", &["1.0.0"], "1.0.0");
    plugin
        .versions
        .get_mut("1.0.0")
        .unwrap()
        .peer_dependencies
        .insert("eslint".to_string(), "^8.56.0".to_string());
    let eslint = make_packument("eslint", &["8.57.1", "9.0.0"], "9.0.0");

    let client = Arc::new(aube_registry::client::RegistryClient::new(
        "http://127.0.0.1:0",
    ));
    let mut resolver = Resolver::new(client);
    resolver
        .cache
        .insert(RegistryPackage::configured("plugin"), plugin);
    resolver
        .cache
        .insert(RegistryPackage::configured("eslint"), eslint);

    let mut manifest = PackageJson::default();
    manifest
        .dependencies
        .insert("eslint".to_string(), "^9".to_string());
    manifest
        .dependencies
        .insert("plugin".to_string(), "1.0.0".to_string());

    let graph = resolver
        .resolve(&manifest, None)
        .await
        .expect("resolve failed");

    assert!(graph_has_package(&graph, "eslint", "9.0.0"));
    assert!(graph_has_package(&graph, "plugin", "1.0.0"));
    assert!(
        !graph_has_package(&graph, "eslint", "8.57.1"),
        "importer-declared peer name should not pull a second compatible peer tree"
    );
    let unmet = detect_unmet_peers(&graph);
    assert!(
        unmet.iter().any(|unmet| unmet.from_name == "plugin"
            && unmet.peer_name == "eslint"
            && unmet.declared == "^8.56.0"
            && unmet.found.as_deref() == Some("9.0.0")),
        "incompatible importer peer should surface as a version-mismatch warning"
    );
}

#[tokio::test]
async fn auto_install_peers_skips_unrequested_optional_peer_alternatives() {
    let mut loader = make_packument("loader", &["1.0.0"], "1.0.0");
    let loader_meta = loader.versions.get_mut("1.0.0").unwrap();
    loader_meta
        .peer_dependencies
        .insert("sass".to_string(), "^1".to_string());
    loader_meta
        .peer_dependencies
        .insert("webpack".to_string(), "^5".to_string());
    loader_meta
        .peer_dependencies
        .insert("@rspack/core".to_string(), "^1".to_string());
    loader_meta
        .peer_dependencies
        .insert("node-sass".to_string(), "^9".to_string());
    loader_meta.peer_dependencies_meta.insert(
        "@rspack/core".to_string(),
        aube_registry::PeerDepMeta { optional: true },
    );
    loader_meta.peer_dependencies_meta.insert(
        "node-sass".to_string(),
        aube_registry::PeerDepMeta { optional: true },
    );

    let sass = make_packument("sass", &["1.69.0"], "1.69.0");
    let webpack = make_packument("webpack", &["5.0.0"], "5.0.0");
    let rspack = make_packument("@rspack/core", &["1.0.0"], "1.0.0");
    let node_sass = make_packument("node-sass", &["9.0.0"], "9.0.0");

    let client = Arc::new(aube_registry::client::RegistryClient::new(
        "http://127.0.0.1:0",
    ));
    let mut resolver = Resolver::new(client);
    resolver
        .cache
        .insert(RegistryPackage::configured("loader"), loader);
    resolver
        .cache
        .insert(RegistryPackage::configured("sass"), sass);
    resolver
        .cache
        .insert(RegistryPackage::configured("webpack"), webpack);
    resolver
        .cache
        .insert(RegistryPackage::configured("@rspack/core"), rspack);
    resolver
        .cache
        .insert(RegistryPackage::configured("node-sass"), node_sass);

    let mut manifest = PackageJson::default();
    manifest
        .dependencies
        .insert("loader".to_string(), "1.0.0".to_string());
    manifest
        .dependencies
        .insert("sass".to_string(), "^1".to_string());
    manifest
        .dependencies
        .insert("webpack".to_string(), "^5".to_string());

    let graph = resolver
        .resolve(&manifest, None)
        .await
        .expect("resolve failed");

    assert!(graph_has_package(&graph, "loader", "1.0.0"));
    assert!(graph_has_package(&graph, "sass", "1.69.0"));
    assert!(graph_has_package(&graph, "webpack", "5.0.0"));
    assert!(
        !graph_has_package(&graph, "@rspack/core", "1.0.0"),
        "optional peer alternative should not be auto-installed"
    );
    assert!(
        !graph_has_package(&graph, "node-sass", "9.0.0"),
        "optional peer alternative should not be auto-installed"
    );
}

// Scenario test for the bug Cursor Bugbot flagged on #142:
// lockfile has `dep-a@1.0.0`; manifest wants both `dep-a@^1`
// (matches lockfile) AND `other-a@^2` (fresh); `other-a@2.0.0`
// declares a transitive `dep-a@^2` that no lockfile entry
// satisfies.
//
// Correct behavior: resolver picks dep-a@1.0.0 for the direct
// dep (via lockfile reuse) and dep-a@2.0.0 for the transitive
// (via the fetch path).
//
// The original bug: `ensure_fetch!` wrongly skipped the spawn
// when `resolved_versions[dep-a]` was non-empty, regardless of
// whether the packument was actually in `self.cache`. The
// lockfile-reuse path populates `resolved_versions` without
// ever caching the packument, so the transitive dep-a@^2 task
// fell through to the fetch-wait loop, called `ensure_fetch!`,
// got skipped, and panicked with "packument fetch disappeared
// before completing". The fix removes the `resolved_versions`
// guard from `ensure_fetch!` — the macro now checks only
// in-flight + cache, and prefetch gating on lockfile-covered
// names is done by callers via an explicit `existing_names`
// check.
//
// Note: this test pre-seeds the resolver cache with both
// packuments, so the wait-for-fetch loop exits immediately
// without actually calling `ensure_fetch!` — which means the
// test passes with or without the fix. It's kept as an
// end-to-end scenario assertion (resolver produces the
// expected two-version graph) rather than a direct regression
// test for the `ensure_fetch!` bug itself. Triggering the
// actual bug requires a real registry mock that returns the
// packument during the wait loop, which the unit-test harness
// doesn't have; the BATS suite covers the end-to-end path
// through a local Verdaccio registry.
#[tokio::test]
async fn resolve_handles_lockfile_reused_name_with_incompatible_transitive_range() {
    // Packument for `dep-a` has both a 1.x and a 2.x line; only
    // 1.0.0 is in the (fake) lockfile, so the fetch path has to
    // cover the 2.x case.
    let dep_a = make_packument("dep-a", &["1.0.0", "2.0.0"], "2.0.0");
    // `other-a@2.0.0` is the package that triggers the
    // transitive `dep-a@^2` task.
    let mut other_a = make_packument("other-a", &["2.0.0"], "2.0.0");
    other_a
        .versions
        .get_mut("2.0.0")
        .unwrap()
        .dependencies
        .insert("dep-a".to_string(), "^2".to_string());

    let client = Arc::new(aube_registry::client::RegistryClient::new(
        "http://127.0.0.1:0",
    ));
    let mut resolver = Resolver::new(client);
    // Pre-seed the in-memory packument cache so the resolver
    // never needs to touch the fake registry URL.
    resolver
        .cache
        .insert(RegistryPackage::configured("dep-a"), dep_a);
    resolver
        .cache
        .insert(RegistryPackage::configured("other-a"), other_a);

    // Existing lockfile: has `dep-a@1.0.0` (the lockfile-reuse
    // hit) but nothing else. `other-a@^2` is a fresh dep that
    // won't lockfile-reuse.
    let mut existing_pkgs: BTreeMap<String, LockedPackage> = BTreeMap::new();
    existing_pkgs.insert(
        "dep-a@1.0.0".to_string(),
        LockedPackage {
            name: "dep-a".to_string(),
            version: "1.0.0".to_string(),
            dep_path: "dep-a@1.0.0".to_string(),
            ..Default::default()
        },
    );
    let existing = LockfileGraph {
        packages: existing_pkgs,
        registries_in_keys: false,
        unlinked_members: BTreeSet::new(),
        nested_peers: BTreeSet::new(),
        importers: BTreeMap::new(),
        settings: Default::default(),
        overrides: OverrideMap::new(),
        package_extensions_checksum: None,
        pnpmfile_checksum: None,
        ignored_optional_dependencies: BTreeSet::new(),
        times: BTreeMap::new(),
        skipped_optional_dependencies: BTreeMap::new(),
        is_unfinished: false,
        recorded_projects: BTreeMap::new(),
        npm_tree: BTreeMap::new(),
        npm_header: Default::default(),
        kept_npm_copies: BTreeMap::new(),
        bun_file: Default::default(),
        catalogs: BTreeMap::new(),
        bun_config_version: None,
        bun_lockfile_version: None,
        patched_dependencies: BTreeMap::new(),
        patched_dependency_hashes: BTreeMap::new(),
        stacked_patches: BTreeMap::new(),
        trusted_dependencies: None,
        runtimes: BTreeMap::new(),
        extra_fields: BTreeMap::new(),
        workspace_extra_fields: BTreeMap::new(),
        required_peers: BTreeMap::new(),
    };

    let mut manifest = PackageJson::default();
    manifest
        .dependencies
        .insert("dep-a".to_string(), "^1".to_string());
    manifest
        .dependencies
        .insert("other-a".to_string(), "^2".to_string());

    let graph = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        resolver.resolve(&manifest, Some(&existing)),
    )
    .await
    .expect("resolver hung")
    .expect("resolve failed");

    // Both versions of dep-a should be in the resolved graph:
    // 1.0.0 from lockfile-reuse, 2.0.0 from the fetch path.
    assert!(
        graph.packages.contains_key("dep-a@1.0.0"),
        "dep-a@1.0.0 missing (lockfile reuse)"
    );
    assert!(
        graph.packages.contains_key("dep-a@2.0.0"),
        "dep-a@2.0.0 missing (transitive fetch fell through the ensure_fetch guard)"
    );
    assert!(graph.packages.contains_key("other-a@2.0.0"));
}

#[tokio::test]
async fn lockfile_reuse_preserves_transitive_optional_edges() {
    let client = Arc::new(aube_registry::client::RegistryClient::new(
        "http://127.0.0.1:0",
    ));
    let mut resolver = Resolver::new(client);

    let mut existing_pkgs: BTreeMap<String, LockedPackage> = BTreeMap::new();
    existing_pkgs.insert(
        "host@1.0.0".to_string(),
        LockedPackage {
            name: "host".to_string(),
            version: "1.0.0".to_string(),
            dep_path: "host@1.0.0".to_string(),
            dependencies: [("native".to_string(), "1.0.0".to_string())].into(),
            optional_dependencies: [("native".to_string(), "1.0.0".to_string())].into(),
            ..Default::default()
        },
    );
    existing_pkgs.insert(
        "native@1.0.0".to_string(),
        LockedPackage {
            name: "native".to_string(),
            version: "1.0.0".to_string(),
            dep_path: "native@1.0.0".to_string(),
            ..Default::default()
        },
    );
    let existing = LockfileGraph {
        packages: existing_pkgs,
        registries_in_keys: false,
        unlinked_members: BTreeSet::new(),
        nested_peers: BTreeSet::new(),
        importers: BTreeMap::new(),
        settings: Default::default(),
        overrides: OverrideMap::new(),
        package_extensions_checksum: None,
        pnpmfile_checksum: None,
        ignored_optional_dependencies: BTreeSet::new(),
        times: BTreeMap::new(),
        skipped_optional_dependencies: BTreeMap::new(),
        is_unfinished: false,
        recorded_projects: BTreeMap::new(),
        npm_tree: BTreeMap::new(),
        npm_header: Default::default(),
        kept_npm_copies: BTreeMap::new(),
        bun_file: Default::default(),
        catalogs: BTreeMap::new(),
        bun_config_version: None,
        bun_lockfile_version: None,
        patched_dependencies: BTreeMap::new(),
        patched_dependency_hashes: BTreeMap::new(),
        stacked_patches: BTreeMap::new(),
        trusted_dependencies: None,
        runtimes: BTreeMap::new(),
        extra_fields: BTreeMap::new(),
        workspace_extra_fields: BTreeMap::new(),
        required_peers: BTreeMap::new(),
    };

    let mut manifest = PackageJson::default();
    manifest
        .dependencies
        .insert("host".to_string(), "1.0.0".to_string());

    let graph = resolver
        .resolve(&manifest, Some(&existing))
        .await
        .expect("resolve failed");

    let host = graph.packages.get("host@1.0.0").unwrap();
    assert_eq!(host.dependencies.get("native").unwrap(), "1.0.0");
    assert_eq!(
        host.optional_dependencies.get("native").unwrap(),
        "1.0.0",
        "lockfile reuse must keep the optional edge metadata for write()"
    );
}

// The override is what lets a registry package depend on a local path. Its edge
// read back from the lockfile already holds the override's value, so the override
// rewrites nothing there, and it still has to count.
#[tokio::test]
async fn an_override_counts_on_a_reused_edge_that_already_holds_its_value() {
    let project = tempfile::tempdir().unwrap();
    let child_dir = project.path().join("vendor/child");
    std::fs::create_dir_all(&child_dir).unwrap();
    std::fs::write(
        child_dir.join("package.json"),
        r#"{"name":"child","version":"1.0.0"}"#,
    )
    .unwrap();

    let spec = "file:./vendor/child".to_string();
    let client = Arc::new(aube_registry::client::RegistryClient::new(
        "http://127.0.0.1:0",
    ));
    let overrides = OverrideMap::from([("child".to_string(), spec.clone())]);
    let mut resolver = Resolver::new(client)
        .with_project_root(project.path().to_path_buf())
        .with_overrides(overrides.clone());

    let existing = LockfileGraph {
        overrides,
        packages: BTreeMap::from([(
            "parent@1.0.0".to_string(),
            LockedPackage {
                name: "parent".to_string(),
                version: "1.0.0".to_string(),
                dep_path: "parent@1.0.0".to_string(),
                dependencies: [("child".to_string(), spec)].into(),
                ..Default::default()
            },
        )]),
        ..Default::default()
    };

    let mut manifest = PackageJson::default();
    manifest
        .dependencies
        .insert("parent".to_string(), "1.0.0".to_string());

    let graph = resolver
        .resolve(&manifest, Some(&existing))
        .await
        .expect("the override allows a local child under a registry parent");

    let child = graph
        .packages
        .values()
        .find(|pkg| pkg.name == "child")
        .expect("child resolved");
    assert!(
        matches!(
            &child.local_source,
            Some(aube_lockfile::LocalSource::Directory(path)) if path.ends_with("vendor/child")
        ),
        "the path anchors at the project root: {:?}",
        child.local_source
    );
}

// With the override gone, that same edge is stale, and the range the parent
// declares is only in its packument. Removing an override used to leave a project
// unable to install until its lockfile was deleted.
#[tokio::test]
async fn a_removed_override_sends_a_reused_parent_back_to_its_declared_range() {
    let override_rule =
        OverrideMap::from([("child".to_string(), "file:./vendor/child".to_string())]);
    let declares_a_range = BTreeMap::from([("child".to_string(), "^1.0.0".to_string())]);
    let declares_another_source = BTreeMap::from([(
        "child".to_string(),
        "https://example.com/original.tgz".to_string(),
    )]);
    let declares_that_source =
        BTreeMap::from([("child".to_string(), "file:./vendor/child".to_string())]);
    // What says the edge is not the package's own: the overrides the lockfile
    // recorded, even where the declaration reads the same (a git tag cannot be told
    // from another tag of its repository), a range or another source in the
    // declarations an npm-style lockfile records, or a declared peer.
    for (overrides, declared, peer) in [
        (override_rule.clone(), None, false),
        (override_rule, Some(declares_that_source), false),
        (OverrideMap::new(), Some(declares_a_range), false),
        (OverrideMap::new(), Some(declares_another_source), false),
        (OverrideMap::new(), None, true),
    ] {
        let client = Arc::new(aube_registry::client::RegistryClient::new(
            "http://127.0.0.1:0",
        ));
        let mut resolver = Resolver::new(client);
        let mut parent = make_packument("parent", &["1.0.0", "1.1.0"], "1.1.0");
        parent
            .versions
            .get_mut("1.0.0")
            .unwrap()
            .dependencies
            .insert("child".to_string(), "^1.0.0".to_string());
        resolver
            .cache
            .insert(RegistryPackage::configured("parent"), parent);
        resolver.cache.insert(
            RegistryPackage::configured("child"),
            make_packument("child", &["1.0.0"], "1.0.0"),
        );

        let mut locked = LockedPackage {
            name: "parent".to_string(),
            version: "1.0.0".to_string(),
            dep_path: "parent@1.0.0".to_string(),
            dependencies: [("child".to_string(), "file:./vendor/child".to_string())].into(),
            ..Default::default()
        };
        if let Some(declared) = declared {
            locked.declared_dependencies = declared;
            locked.declared_dependencies_known = true;
        }
        if peer {
            locked.peer_dependencies = [("child".to_string(), "^1.0.0".to_string())].into();
        }
        let existing = LockfileGraph {
            packages: BTreeMap::from([("parent@1.0.0".to_string(), locked)]),
            overrides,
            ..Default::default()
        };

        let mut manifest = PackageJson::default();
        manifest
            .dependencies
            .insert("parent".to_string(), "^1.0.0".to_string());

        let graph = resolver
            .resolve(&manifest, Some(&existing))
            .await
            .expect("a stale edge must not stop the install");

        assert!(
            graph.packages.contains_key("parent@1.0.0"),
            "the parent keeps its locked version: {:?}",
            graph.packages.keys().collect::<Vec<_>>()
        );
        assert_eq!(
            graph.packages["parent@1.0.0"].dependencies["child"],
            "1.0.0"
        );
        assert!(graph.packages["child@1.0.0"].local_source.is_none());
    }
}

// pnpm applies an override once, to the range a package declares. A lockfile edge
// holds the value that wrote, so matching it again would move `child` from 1.0.0 to
// 2.0.0 on a later install. An edge whose overrides changed since the lockfile was
// written is decided afresh, from the range behind it.
#[tokio::test]
async fn overrides_meet_the_range_a_reused_package_declares() {
    type Overrides<'a> = &'a [(&'a str, &'a str)];
    const CHAIN: Overrides = &[("child@^3", "1.0.0"), ("child@^1", "2.0.0")];
    // `parent@1.0.0` declares `child: ^3.0.0`.
    type Row<'a> = (
        &'a str,
        Overrides<'a>,
        Option<&'a str>,
        Overrides<'a>,
        Option<&'a str>,
    );
    let rows: &[Row] = &[
        ("no lockfile", &[], None, CHAIN, Some("1.0.0")),
        ("unchanged", CHAIN, Some("1.0.0"), CHAIN, Some("1.0.0")),
        (
            "unchanged beside an unrelated addition",
            CHAIN,
            Some("1.0.0"),
            &[CHAIN[0], CHAIN[1], ("other", "1.0.0")],
            Some("1.0.0"),
        ),
        (
            "added, for the declared range and not the locked version",
            &[],
            Some("3.1.0"),
            &[("child@3.0.0", "2.0.0")],
            Some("2.0.0"),
        ),
        (
            "removed",
            &[("child", "1.0.0")],
            Some("1.0.0"),
            &[],
            Some("3.1.0"),
        ),
        ("removal added", &[], Some("3.1.0"), &[("child", "-")], None),
        (
            "removal removed",
            &[("child", "-")],
            None,
            &[],
            Some("3.1.0"),
        ),
        (
            "removed for another parent",
            &[("other>child", "-"), ("other>absent", "-")],
            Some("3.0.0"),
            &[],
            Some("3.0.0"),
        ),
    ];
    // A pnpm lockfile does not say what a package declares; bun's does. Time-based
    // resolution parks a dependency until every direct one is picked.
    for (declarations_kept, mode) in [
        (false, crate::ResolutionMode::Highest),
        (true, crate::ResolutionMode::Highest),
        (false, crate::ResolutionMode::TimeBased),
    ] {
        for (case, recorded, locked, current, want) in rows {
            let map = |overrides: Overrides| -> OverrideMap {
                let owned = |(k, v): &(&str, &str)| (k.to_string(), v.to_string());
                overrides.iter().map(owned).collect()
            };
            let client = Arc::new(aube_registry::client::RegistryClient::new(
                "http://127.0.0.1:0",
            ));
            let mut resolver = Resolver::new(client)
                .with_overrides(map(current))
                .with_resolution_mode(mode);
            let declared = BTreeMap::from([("child".to_string(), "^3.0.0".to_string())]);
            let mut parent = make_packument("parent", &["1.0.0"], "1.0.0");
            parent.versions.get_mut("1.0.0").unwrap().dependencies = declared.clone();
            let child = make_packument("child", &["1.0.0", "2.0.0", "3.0.0", "3.1.0"], "3.1.0");
            // An edge that stands needs no word from its parent's packument.
            let stands = case.starts_with("unchanged") || *case == "removed for another parent";
            for mut packument in [(!stands).then_some(parent), Some(child)]
                .into_iter()
                .flatten()
            {
                packument.time = packument
                    .versions
                    .keys()
                    .map(|v| (v.clone(), "2020-01-01T00:00:00.000Z".to_string()))
                    .collect();
                resolver.cache.insert(
                    RegistryPackage::configured(packument.name.clone()),
                    packument,
                );
            }
            let package = |name: &str, version: &str| LockedPackage {
                name: name.to_string(),
                version: version.to_string(),
                dep_path: format!("{name}@{version}"),
                ..Default::default()
            };
            let existing = (*case != "no lockfile").then(|| {
                let mut parent = package("parent", "1.0.0");
                if declarations_kept {
                    parent.declared_dependencies = declared;
                    parent.declared_dependencies_known = true;
                }
                let child = locked.map(|version| package("child", version));
                parent.dependencies = child
                    .iter()
                    .map(|child| (child.name.clone(), child.version.clone()))
                    .collect();
                LockfileGraph {
                    packages: std::iter::once(parent)
                        .chain(child)
                        .map(|pkg| (pkg.dep_path.clone(), pkg))
                        .collect(),
                    overrides: map(recorded),
                    ..Default::default()
                }
            });
            let mut manifest = PackageJson::default();
            manifest
                .dependencies
                .insert("parent".to_string(), "^1.0.0".to_string());

            let graph = resolver
                .resolve(&manifest, existing.as_ref())
                .await
                .unwrap_or_else(|err| panic!("{case}, kept={declarations_kept}: {err:?}"));
            assert_eq!(
                graph.packages["parent@1.0.0"]
                    .dependencies
                    .get("child")
                    .map(String::as_str),
                *want,
                "{case}, declarations kept: {declarations_kept}"
            );
        }
    }
}

// An update takes the packages it moves out of the lockfile. Where an override
// gives one a range, the update moves it within that range, not to what another
// override makes of its old version.
#[tokio::test]
async fn an_update_moves_an_overridden_package_within_its_override() {
    let overrides = OverrideMap::from([
        ("child@^3".to_string(), "^1.0.0".to_string()),
        ("child@^1".to_string(), "2.0.0".to_string()),
    ]);
    let client = Arc::new(aube_registry::client::RegistryClient::new(
        "http://127.0.0.1:0",
    ));
    let mut resolver = Resolver::new(client).with_overrides(overrides.clone());
    let mut parent = make_packument("parent", &["1.0.0"], "1.0.0");
    parent
        .versions
        .get_mut("1.0.0")
        .unwrap()
        .dependencies
        .insert("child".to_string(), "^3.0.0".to_string());
    resolver
        .cache
        .insert(RegistryPackage::configured("parent"), parent);
    resolver.cache.insert(
        RegistryPackage::configured("child"),
        make_packument("child", &["1.0.0", "1.1.0", "2.0.0", "3.0.0"], "3.0.0"),
    );
    let without_child = LockfileGraph {
        packages: BTreeMap::from([(
            "parent@1.0.0".to_string(),
            LockedPackage {
                name: "parent".to_string(),
                version: "1.0.0".to_string(),
                dep_path: "parent@1.0.0".to_string(),
                dependencies: [("child".to_string(), "1.0.0".to_string())].into(),
                ..Default::default()
            },
        )]),
        overrides,
        ..Default::default()
    };
    let mut manifest = PackageJson::default();
    manifest
        .dependencies
        .insert("parent".to_string(), "^1.0.0".to_string());

    let graph = resolver
        .resolve(&manifest, Some(&without_child))
        .await
        .unwrap();
    assert_eq!(
        graph.packages["parent@1.0.0"].dependencies["child"],
        "1.1.0"
    );
}

// A package can declare a source itself, which `blockExoticSubdeps: false` lets
// through. That edge is not left over from an override, so reuse keeps it and does
// not go to the parent's packument, which this test does not provide. A registry
// package's `file:` edge then fails on its own, which is past the decision under
// test and needs no network to reach.
#[tokio::test]
async fn a_source_a_package_declares_itself_is_not_a_removed_override() {
    let source = "file:./vendor/child".to_string();

    for declared in [false, true] {
        let client = Arc::new(aube_registry::client::RegistryClient::new(
            "http://127.0.0.1:0",
        ));
        let mut resolver = Resolver::new(client).with_dependency_policy(crate::DependencyPolicy {
            block_exotic_subdeps: false,
            ..Default::default()
        });

        let mut parent = LockedPackage {
            name: "parent".to_string(),
            version: "1.0.0".to_string(),
            dep_path: "parent@1.0.0".to_string(),
            dependencies: [("child".to_string(), source.clone())].into(),
            ..Default::default()
        };
        if declared {
            parent.declared_dependencies = [("child".to_string(), source.clone())].into();
            parent.declared_dependencies_known = true;
        }
        let existing = LockfileGraph {
            packages: BTreeMap::from([("parent@1.0.0".to_string(), parent)]),
            ..Default::default()
        };

        let mut manifest = PackageJson::default();
        manifest
            .dependencies
            .insert("parent".to_string(), "1.0.0".to_string());

        let err = resolver
            .resolve(&manifest, Some(&existing))
            .await
            .expect_err("nothing can anchor the child's path");
        assert!(
            matches!(&err, Error::Registry(name, _) if name == "child"),
            "reuse must reach the child without refetching the parent: {err:?}"
        );
    }
}

// npm stores `github:acme/child#<ref>` as an SSH URL, so a package's declaration and
// the lockfile spell one repository differently. Reuse keeps the edge without the
// parent's packument, which this test does not provide. The child is then blocked as
// an exotic dependency of a registry package, which needs no network to reach.
#[tokio::test]
async fn an_unchanged_git_dependency_spelled_another_way_keeps_its_reused_parent() {
    let sha = "98e8ff1da1a89f93d1397a24d7413ed15421c139";
    for declared in [
        format!("github:acme/child#{sha}"),
        "github:acme/child#main".to_string(),
    ] {
        let client = Arc::new(aube_registry::client::RegistryClient::new(
            "http://127.0.0.1:0",
        ));
        let mut resolver = Resolver::new(client);
        let source = LocalSource::Git(aube_lockfile::GitSource {
            url: "git+ssh://git@github.com/acme/child.git".to_string(),
            committish: None,
            resolved: sha.to_string(),
            integrity: None,
            subpath: None,
        });
        let child_key = source.dep_path("child");
        let edge = child_key.strip_prefix("child@").unwrap().to_string();
        let existing = LockfileGraph {
            packages: BTreeMap::from([
                (
                    "parent@1.0.0".to_string(),
                    LockedPackage {
                        name: "parent".to_string(),
                        version: "1.0.0".to_string(),
                        dep_path: "parent@1.0.0".to_string(),
                        dependencies: [("child".to_string(), edge)].into(),
                        declared_dependencies: [("child".to_string(), declared.clone())].into(),
                        declared_dependencies_known: true,
                        ..Default::default()
                    },
                ),
                (
                    child_key.clone(),
                    LockedPackage {
                        name: "child".to_string(),
                        version: "7.0.0".to_string(),
                        dep_path: child_key,
                        local_source: Some(source),
                        ..Default::default()
                    },
                ),
            ]),
            ..Default::default()
        };

        let mut manifest = PackageJson::default();
        manifest
            .dependencies
            .insert("parent".to_string(), "1.0.0".to_string());

        let err = resolver
            .resolve(&manifest, Some(&existing))
            .await
            .expect_err("a git dependency of a registry package is blocked by default");
        assert!(
            matches!(&err, Error::BlockedExoticSubdep(details) if details.name == "child"),
            "reuse must reach the child without refetching the parent, for {declared}: {err:?}"
        );
    }
}

// `blockExoticSubdeps` keeps out what a resolve would bring in, and every install of the
// lockfile installs what that has. No case may ask the network, so what isn't taken from
// the lockfile fails.
#[tokio::test]
async fn what_the_lockfile_has_at_the_same_edge_passes_the_exotic_guard() {
    let git = LocalSource::Git(aube_lockfile::GitSource {
        url: "git+ssh://git@github.com/acme/child.git".to_string(),
        committish: None,
        resolved: "98e8ff1da1a89f93d1397a24d7413ed15421c139".to_string(),
        integrity: None,
        subpath: None,
    });
    let archive = |integrity: &str| {
        LocalSource::RemoteTarball(aube_lockfile::RemoteTarballSource {
            url: "https://example.com/child-1.0.0.tgz".to_string(),
            integrity: integrity.to_string(),
            git_hosted: false,
        })
    };
    let (of_git, of_archive) = (
        "github:acme/child#main",
        "https://example.com/child-1.0.0.tgz",
    );
    let archive_of = |integrity| (archive(integrity), of_archive);
    // Every one leaves the lockfile as it is but for what it names. Whether the parent is
    // looked up again, though locked, for the override another dependency of it has got.
    let same = |_: &mut LockfileGraph| {};
    let unreached = |lock: &mut LockfileGraph| lock.importers.clear();
    let of_another_parent = |lock: &mut LockfileGraph| {
        let mut parent = lock.packages.remove("parent@1.0.0").unwrap();
        parent.version = "0.9.0".to_string();
        parent.dep_path = "parent@0.9.0".to_string();
        lock.packages.insert(parent.dep_path.clone(), parent);
        lock.importers.get_mut(".").unwrap()[0].dep_path = "parent@0.9.0".to_string();
    };
    type Edit<'a> = &'a dyn Fn(&mut LockfileGraph);
    type Case<'a> = (&'a str, (LocalSource, &'a str), Edit<'a>, bool, bool);
    let cases: [Case<'_>; 9] = [
        ("a commit", (git.clone(), of_git), &same, false, true),
        ("an archive", archive_of("sha512-a"), &same, false, true),
        (
            "below a parent looked up",
            (git.clone(), of_git),
            &same,
            true,
            true,
        ),
        (
            "an archive below one",
            archive_of("sha512-a"),
            &same,
            true,
            true,
        ),
        ("no checksum", archive_of(""), &same, false, true),
        (
            "nothing leads to it",
            (git.clone(), of_git),
            &unreached,
            false,
            false,
        ),
        (
            "another parent",
            (git.clone(), of_git),
            &of_another_parent,
            false,
            false,
        ),
        (
            "another repository",
            (git, "github:acme/fork#main"),
            &same,
            true,
            false,
        ),
        (
            "another address",
            (archive("sha512-a"), "https://example.com/child-1.0.1.tgz"),
            &same,
            true,
            false,
        ),
    ];
    for (case, (source, asked), edit, looked_up, passes) in cases {
        for block_locked_exotic_subdeps in [false, true] {
            let client = Arc::new(aube_registry::client::RegistryClient::new(
                "http://127.0.0.1:0",
            ));
            let overrides = looked_up.then(|| ("other".to_string(), "1.0.0".to_string()));
            let mut resolver = Resolver::new(client)
                .with_overrides(overrides.into_iter().collect())
                .with_dependency_policy(crate::DependencyPolicy {
                    block_locked_exotic_subdeps,
                    ..Default::default()
                });
            let mut parent = make_packument("parent", &["1.0.0"], "1.0.0");
            let declared = &mut parent.versions.get_mut("1.0.0").unwrap().dependencies;
            declared.insert("child".to_string(), asked.to_string());
            declared.insert("other".to_string(), "^1.0.0".to_string());
            let other = make_packument("other", &["1.0.0"], "1.0.0");
            for packument in [parent, other] {
                let name = RegistryPackage::configured(&packument.name);
                resolver.cache.insert(name, packument);
            }
            let key = source.dep_path("child");
            let edge = key.strip_prefix("child@").unwrap().to_string();
            let package = |name: &str, dep_path: &str| LockedPackage {
                name: name.to_string(),
                version: "1.0.0".to_string(),
                dep_path: dep_path.to_string(),
                ..Default::default()
            };
            let packages = [
                LockedPackage {
                    dependencies: [
                        ("child".to_string(), edge),
                        ("other".to_string(), "1.0.0".to_string()),
                    ]
                    .into(),
                    ..package("parent", "parent@1.0.0")
                },
                package("other", "other@1.0.0"),
                LockedPackage {
                    local_source: Some(source.clone()),
                    ..package("child", &key)
                },
            ];
            let row = DirectDep {
                name: "parent".to_string(),
                dep_path: "parent@1.0.0".to_string(),
                dep_type: DepType::Production,
                specifier: Some("1.0.0".to_string()),
            };
            let mut existing = LockfileGraph {
                importers: [(".".to_string(), vec![row])].into(),
                packages: packages.map(|it| (it.dep_path.clone(), it)).into(),
                ..Default::default()
            };
            edit(&mut existing);
            let mut manifest = PackageJson::default();
            manifest
                .dependencies
                .insert("parent".to_string(), "1.0.0".to_string());

            let resolved = resolver.resolve(&manifest, Some(&existing)).await;
            let case = format!("{case}, {block_locked_exotic_subdeps}");
            if passes && !block_locked_exotic_subdeps {
                let graph = resolved.unwrap_or_else(|err| panic!("{case}: {err}"));
                assert_eq!(
                    graph.packages[&key].local_source,
                    Some(source.clone()),
                    "{case}"
                );
            } else {
                let err = resolved.expect_err(&case).to_string();
                assert!(err.contains("blockExoticSubdeps"), "{case}: {err}");
            }
        }
    }
}

#[tokio::test]
async fn a_range_binds_to_the_registry_and_not_a_locked_url_package() {
    let client = Arc::new(aube_registry::client::RegistryClient::new(
        "http://127.0.0.1:0",
    ));
    let mut resolver = Resolver::new(client);
    resolver.cache.insert(
        RegistryPackage::configured("child"),
        make_packument("child", &["1.0.0"], "1.0.0"),
    );

    let source = LocalSource::RemoteTarball(aube_lockfile::RemoteTarballSource {
        url: "https://example.com/fork/child-1.0.0.tgz".to_string(),
        integrity: String::new(),
        git_hosted: false,
    });
    let key = source.dep_path("child");
    let existing = LockfileGraph {
        packages: BTreeMap::from([(
            key.clone(),
            LockedPackage {
                name: "child".to_string(),
                version: "1.0.0".to_string(),
                dep_path: key,
                local_source: Some(source),
                ..Default::default()
            },
        )]),
        ..Default::default()
    };

    let mut manifest = PackageJson::default();
    manifest
        .dependencies
        .insert("child".to_string(), "^1.0.0".to_string());

    let graph = resolver
        .resolve(&manifest, Some(&existing))
        .await
        .expect("the registry has this version");

    assert!(
        graph.packages["child@1.0.0"].local_source.is_none(),
        "the manifest no longer asks for the URL"
    );
}

// Bun and yarn parsers store transitive deps in `pkg.dependencies`
// using the full dep_path form (`is-number@6.0.0`), while pnpm uses
// bare versions (`6.0.0`). The resolver's lockfile-reuse path
// previously used the dep value verbatim as a semver range, which
// hard-failed on bun/yarn lockfiles with a malformed range like
// `is-number@6.0.0`. Strip the `name@` prefix before treating the
// value as a range.
#[tokio::test]
async fn lockfile_reuse_handles_name_at_version_dep_form() {
    let is_number = make_packument("is-number", &["6.0.0", "7.0.0"], "7.0.0");
    let mut is_odd = make_packument("is-odd", &["3.0.1"], "3.0.1");
    is_odd
        .versions
        .get_mut("3.0.1")
        .unwrap()
        .dependencies
        .insert("is-number".to_string(), "^6.0.0".to_string());

    let client = Arc::new(aube_registry::client::RegistryClient::new(
        "http://127.0.0.1:0",
    ));
    let mut resolver = Resolver::new(client);
    resolver
        .cache
        .insert(RegistryPackage::configured("is-number"), is_number);
    resolver
        .cache
        .insert(RegistryPackage::configured("is-odd"), is_odd);

    // Mimic the bun/yarn parser: `dependencies` value is the full
    // dep_path, not a bare version.
    let mut existing_pkgs: BTreeMap<String, LockedPackage> = BTreeMap::new();
    existing_pkgs.insert(
        "is-odd@3.0.1".to_string(),
        LockedPackage {
            name: "is-odd".to_string(),
            version: "3.0.1".to_string(),
            dep_path: "is-odd@3.0.1".to_string(),
            dependencies: [("is-number".to_string(), "is-number@6.0.0".to_string())].into(),
            ..Default::default()
        },
    );
    existing_pkgs.insert(
        "is-number@6.0.0".to_string(),
        LockedPackage {
            name: "is-number".to_string(),
            version: "6.0.0".to_string(),
            dep_path: "is-number@6.0.0".to_string(),
            ..Default::default()
        },
    );
    let existing = LockfileGraph {
        packages: existing_pkgs,
        ..Default::default()
    };

    let mut manifest = PackageJson::default();
    manifest
        .dependencies
        .insert("is-odd".to_string(), "3.0.1".to_string());

    let graph = resolver
        .resolve(&manifest, Some(&existing))
        .await
        .expect("resolve failed");

    assert!(graph_has_package(&graph, "is-odd", "3.0.1"));
    assert!(
        graph_has_package(&graph, "is-number", "6.0.0"),
        "transitive must reuse the locked 6.0.0, not fail or pick 7.0.0"
    );
}

// Regression for the pnpm-11 monorepo install blocker (vuejs/core): a
// registry package whose peer is satisfied by a WORKSPACE member is
// recorded by pnpm as a `link:` transitive in the parent's lockfile
// deps (e.g. `@vitejs/plugin-vue`'s `vue: link:packages/vue`). On
// lockfile reuse that `link:` task reaches the resolver as a transitive
// from a registry parent — the default-on `blockExoticSubdeps` guard
// wrongly treated it as an untrusted exotic dep and HARD-FAILED the
// whole install. A `link:`/`portal:` whose NAME is a workspace member
// is a first-party workspace link (the workspace is the trust
// boundary), so it must bind to the local member, not be blocked.
#[tokio::test]
async fn workspace_link_transitive_from_registry_parent_is_not_blocked_as_exotic() {
    let plugin_vue = make_packument("@vitejs/plugin-vue", &["6.0.7"], "6.0.7");

    let client = Arc::new(aube_registry::client::RegistryClient::new(
        "http://127.0.0.1:0",
    ));
    let mut resolver = Resolver::new(client);
    // Default policy: block_exotic_subdeps = true (the trip wire).
    assert!(resolver.dependency_policy.block_exotic_subdeps);
    resolver.cache.insert(
        RegistryPackage::configured("@vitejs/plugin-vue"),
        plugin_vue,
    );

    // Existing lockfile: the registry plugin-vue resolved its `vue` peer
    // to the workspace member, serialized as `link:packages/vue`.
    let mut existing_pkgs: BTreeMap<String, LockedPackage> = BTreeMap::new();
    existing_pkgs.insert(
        "@vitejs/plugin-vue@6.0.7".to_string(),
        LockedPackage {
            name: "@vitejs/plugin-vue".to_string(),
            version: "6.0.7".to_string(),
            dep_path: "@vitejs/plugin-vue@6.0.7".to_string(),
            dependencies: [("vue".to_string(), "link:packages/vue".to_string())].into(),
            ..Default::default()
        },
    );
    let existing = LockfileGraph {
        packages: existing_pkgs,
        ..Default::default()
    };

    // Root imports plugin-vue; `vue` is a workspace member.
    let root = PackageJson {
        dependencies: [("@vitejs/plugin-vue".to_string(), "6.0.7".to_string())]
            .into_iter()
            .collect(),
        ..Default::default()
    };
    let vue_member = PackageJson {
        name: Some("vue".to_string()),
        version: Some("3.5.38".to_string()),
        ..Default::default()
    };

    let projects = [
        (".".to_string(), root),
        ("packages/vue".to_string(), vue_member),
    ];
    let graph = resolver
        .resolve_workspace(&projects, Some(&existing), &Members::new(&projects, "."))
        .await
        .expect("workspace link peer must not be blocked as an exotic subdep");

    assert!(
        graph_has_package(&graph, "@vitejs/plugin-vue", "6.0.7"),
        "plugin-vue should resolve"
    );
    // The `vue` edge must reach the workspace member, not error.
    let plugin = graph
        .packages
        .get("@vitejs/plugin-vue@6.0.7")
        .expect("plugin-vue in graph");
    let vue = format!("vue@{}", plugin.dependencies["vue"]);
    assert_eq!(
        graph.packages[&vue].local_source,
        Some(LocalSource::Link("packages/vue".into())),
        "plugin-vue's vue edge must land on the workspace member"
    );
    assert_eq!(graph.packages[&vue].version, "3.5.38");
}

// pnpm's default `linkWorkspacePackagesDepth`: a member stands in for what an
// importer declares, not for a registry package's own dependency.
#[tokio::test]
async fn a_registry_packages_dependency_named_like_a_member_comes_from_the_registry() {
    let client = Arc::new(aube_registry::client::RegistryClient::new(
        "http://127.0.0.1:0",
    ));
    let mut resolver = Resolver::new(client);
    let mut parent = make_packument("parent", &["1.0.0"], "1.0.0");
    parent
        .versions
        .get_mut("1.0.0")
        .unwrap()
        .dependencies
        .insert("child".to_string(), "^1.0.0".to_string());
    resolver
        .cache
        .insert(RegistryPackage::configured("parent"), parent);
    resolver.cache.insert(
        RegistryPackage::configured("child"),
        make_packument("child", &["1.0.0"], "1.0.0"),
    );

    let app = PackageJson {
        name: Some("app".to_string()),
        version: Some("0.0.0".to_string()),
        dependencies: [("parent".to_string(), "1.0.0".to_string())].into(),
        ..Default::default()
    };
    let member = PackageJson {
        name: Some("child".to_string()),
        version: Some("1.0.0".to_string()),
        ..Default::default()
    };
    let projects = [
        ("packages/app".to_string(), app),
        ("packages/child".to_string(), member),
    ];
    let graph = resolver
        .resolve_workspace(&projects, None, &Members::new(&projects, "."))
        .await
        .unwrap();

    assert_eq!(
        graph.packages["parent@1.0.0"].dependencies["child"],
        "1.0.0"
    );
    assert!(graph.packages["child@1.0.0"].local_source.is_none());
}

// npm, Yarn and Bun link the members to one another and the root to nobody. A
// published copy at the root's own version stays apart from the root.
#[tokio::test]
async fn a_plain_range_links_the_projects_its_setting_names() {
    use aube_util::pkg::PlainRanges;
    let resolve = async |plain_ranges, root_name: &str| {
        let client = Arc::new(aube_registry::client::RegistryClient::new(
            "http://127.0.0.1:0",
        ));
        let mut resolver = Resolver::new(client).with_plain_ranges(plain_ranges);
        for name in ["top", "member"] {
            let packument = make_packument(name, &["2.0.0", "2.1.0"], "2.1.0");
            resolver
                .cache
                .insert(RegistryPackage::configured(name), packument);
        }
        let manifest = |name: &str, dep: &str, range: &str| PackageJson {
            name: Some(name.to_string()),
            version: Some("2.1.0".to_string()),
            dependencies: [(dep.to_string(), range.to_string())].into(),
            ..Default::default()
        };
        let importers = [
            (".", manifest(root_name, "top", "^2.0.0")),
            ("packages/any", manifest("any", "top", "*")),
            (
                "packages/local",
                manifest("local", root_name, "workspace:*"),
            ),
            ("packages/member", manifest("member", "member", "^2.0.0")),
        ];
        let manifests = importers.map(|(dir, it)| (dir.to_string(), it));
        let graph = resolver
            .resolve_workspace(&manifests, None, &Members::new(&manifests, "."))
            .await
            .unwrap();
        manifests.map(|(dir, _)| {
            let dep_path = &graph.importers[&dir][0].dep_path;
            match graph.packages.get(dep_path).map(|pkg| &pkg.local_source) {
                Some(None) => "registry",
                _ => "link",
            }
        })
    };

    assert_eq!(
        resolve(PlainRanges::Registry, "top").await,
        ["registry", "registry", "link", "registry"]
    );
    assert_eq!(
        resolve(PlainRanges::Members, "top").await,
        ["registry", "registry", "link", "link"]
    );
    assert_eq!(resolve(PlainRanges::Projects, "top").await, ["link"; 4]);
    // The root's name says nothing of a member that has it too.
    assert_eq!(
        resolve(PlainRanges::Members, "member").await,
        ["registry", "registry", "link", "link"]
    );
}

// A local package is first-party code: its dependency on a member links, and
// the edge has to reach it.
#[tokio::test]
async fn a_local_packages_dependency_on_a_member_lands_on_the_member() {
    let project = tempfile::tempdir().unwrap();
    let vendored = project.path().join("vendor/local");
    std::fs::create_dir_all(&vendored).unwrap();
    std::fs::write(
        vendored.join("package.json"),
        r#"{ "name": "local", "version": "1.0.0", "dependencies": { "lib": "^1.0.0" } }"#,
    )
    .unwrap();

    let client = Arc::new(aube_registry::client::RegistryClient::new(
        "http://127.0.0.1:0",
    ));
    let mut resolver = Resolver::new(client).with_project_root(project.path().to_path_buf());

    let root = PackageJson {
        dependencies: [("local".to_string(), "file:./vendor/local".to_string())].into(),
        ..Default::default()
    };
    let lib = PackageJson {
        name: Some("lib".to_string()),
        version: Some("1.0.0".to_string()),
        ..Default::default()
    };
    let projects = [(".".to_string(), root), ("packages/lib".to_string(), lib)];
    let graph = resolver
        .resolve_workspace(&projects, None, &Members::new(&projects, "."))
        .await
        .expect("the member is on disk, so the registry is never asked");

    let local = graph
        .packages
        .values()
        .find(|pkg| pkg.name == "local")
        .expect("the local package resolves");
    let lib = format!("lib@{}", local.dependencies["lib"]);
    assert_eq!(
        graph.packages[&lib].local_source,
        Some(LocalSource::Link("packages/lib".into()))
    );
}

// `bun install --frozen-lockfile` links the commands the lockfile has, not the
// ones in the package.
#[tokio::test]
async fn a_local_packages_commands_are_recorded() {
    let project = tempfile::tempdir().unwrap();
    let mut root = PackageJson::default();
    for (name, manifest) in [
        ("one", r#"{"name":"@acme/tool","bin":"cli.js"}"#),
        ("two", r#"{"name":"two","bin":{"a":"a.js","b":"b.js"}}"#),
    ] {
        let vendored = project.path().join(name);
        std::fs::create_dir_all(&vendored).unwrap();
        std::fs::write(vendored.join("package.json"), manifest).unwrap();
        let spec = format!("file:./{name}");
        root.dependencies.insert(name.to_string(), spec);
    }
    let client = Arc::new(aube_registry::client::RegistryClient::new(
        "http://127.0.0.1:0",
    ));
    let mut resolver = Resolver::new(client).with_project_root(project.path().to_path_buf());
    let graph = resolver.resolve(&root, None).await.unwrap();

    let commands: BTreeMap<&str, Vec<(&str, &str)>> = graph
        .packages
        .values()
        .map(|pkg| {
            let bin = pkg.bin.iter().map(|(k, v)| (k.as_str(), v.as_str()));
            (pkg.name.as_str(), bin.collect())
        })
        .collect();
    assert_eq!(
        commands,
        BTreeMap::from([
            ("one", vec![("tool", "cli.js")]),
            ("two", vec![("a", "a.js"), ("b", "b.js")]),
        ])
    );
}

// bun and yarn name a workspace member by DIRECTORY (`workspace:<dir>`).
// A member at a TOP-LEVEL directory yields a tail with no separator, so a
// lexical path test reads it as a version range, finds it satisfies
// nothing, and sends the whole thing to the registry — which 404s. The
// registry client here points at a dead port with no packument cached, so
// any fall-through to the registry fails the resolve outright.
#[tokio::test]
async fn workspace_member_named_by_a_top_level_directory_binds_to_the_member() {
    let client = Arc::new(aube_registry::client::RegistryClient::new(
        "http://127.0.0.1:0",
    ));
    let mut resolver = Resolver::new(client);

    let mut root = PackageJson::default();
    root.dependencies
        .insert("@eval/plugin".to_string(), "workspace:plugin".to_string());
    let member = PackageJson {
        name: Some("@eval/plugin".to_string()),
        version: Some("0.3.0".to_string()),
        ..Default::default()
    };

    let projects = [(".".to_string(), root), ("plugin".to_string(), member)];
    let graph = resolver
        .resolve_workspace(&projects, None, &Members::new(&projects, "."))
        .await
        .expect(
            "a workspace: tail naming a top-level member directory must not go to the registry",
        );

    let dep = graph
        .importers
        .get(".")
        .expect("root importer")
        .iter()
        .find(|dep| dep.name == "@eval/plugin")
        .expect("@eval/plugin must be a direct dep of the root");
    assert_eq!(
        dep.dep_path, "@eval/plugin@0.3.0",
        "it must bind to the local member, not a registry version"
    );
}

// A fresh resolve must stash the packument's `deprecated` reason on the
// LockedPackage (via `extra_meta`) so the pnpm/aube lockfile writer can
// emit pnpm's `deprecated:` field. Without this the reason is dropped
// and aube's lockfile drifts from pnpm's for every deprecated dep.
#[tokio::test]
async fn fresh_resolve_records_deprecated_reason_on_extra_meta() {
    let mut foo = make_packument("foo", &["1.0.0"], "1.0.0");
    foo.versions.get_mut("1.0.0").unwrap().deprecated = Some("use bar instead".to_string());

    let client = Arc::new(aube_registry::client::RegistryClient::new(
        "http://127.0.0.1:0",
    ));
    let mut resolver = Resolver::new(client);
    resolver
        .cache
        .insert(RegistryPackage::configured("foo"), foo);

    let mut manifest = PackageJson::default();
    manifest
        .dependencies
        .insert("foo".to_string(), "1.0.0".to_string());

    let graph = resolver
        .resolve(&manifest, None)
        .await
        .expect("resolve failed");

    let foo_pkg = graph.packages.get("foo@1.0.0").expect("foo resolved");
    assert_eq!(
        foo_pkg
            .extra_meta
            .get("deprecated")
            .and_then(|v| v.as_str()),
        Some("use bar instead"),
        "fresh resolve must record the deprecation reason on extra_meta"
    );
}

// `allowedDeprecatedVersions` only silences the install *warning* — it
// must not strip the `deprecated:` field from the lockfile. pnpm keeps
// recording the reason on the package entry regardless, so the resolver
// stores the raw packument message rather than the warning-gated one.
#[tokio::test]
async fn deprecated_reason_recorded_even_when_warning_suppressed() {
    let mut foo = make_packument("foo", &["1.0.0"], "1.0.0");
    foo.versions.get_mut("1.0.0").unwrap().deprecated = Some("use bar instead".to_string());

    let client = Arc::new(aube_registry::client::RegistryClient::new(
        "http://127.0.0.1:0",
    ));
    let mut resolver = Resolver::new(client).with_dependency_policy(DependencyPolicy {
        allowed_deprecated_versions: [("foo".to_string(), "*".to_string())].into_iter().collect(),
        ..Default::default()
    });
    resolver
        .cache
        .insert(RegistryPackage::configured("foo"), foo);

    let mut manifest = PackageJson::default();
    manifest
        .dependencies
        .insert("foo".to_string(), "1.0.0".to_string());

    let graph = resolver
        .resolve(&manifest, None)
        .await
        .expect("resolve failed");

    let foo_pkg = graph.packages.get("foo@1.0.0").expect("foo resolved");
    assert_eq!(
        foo_pkg
            .extra_meta
            .get("deprecated")
            .and_then(|v| v.as_str()),
        Some("use bar instead"),
        "lockfile must record deprecated even when the warning is suppressed"
    );
}

// ===== peersSuffixMaxLength =====
//
// Helpers exercised directly: `effective_peer_suffix` for the pnpm
// format invariant; `apply_peer_contexts` for the integration path
// that reads the cap and decides whether to swap the suffix.

#[test]
fn effective_peer_suffix_hashes_to_pnpm_parenthesized_form() {
    // Cap of 0 forces hashing of any non-empty body. pnpm's
    // `createPeerDepGraphHash` wraps the short hash in a single
    // `(...)`, never a bare `_<hex>` marker.
    let out = effective_peer_suffix("(react@18.2.0)", 0);
    assert!(
        out.starts_with('(') && out.ends_with(')'),
        "parens: {out:?}"
    );
    let inner = &out[1..out.len() - 1];
    // `createShortHash` = sha256 hex truncated to 32 chars.
    assert_eq!(inner.len(), 32, "expected 32 hex chars: {out:?}");
    assert!(
        inner
            .chars()
            .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()),
        "expected lowercase hex inside parens: {out:?}"
    );
    // The hash input is the body (suffix without the outer parens),
    // matching pnpm's `dirName = peers.join(')(')`.
    assert_eq!(
        out,
        effective_peer_suffix("(react@18.2.0)", 0),
        "stable output"
    );
}

#[test]
fn effective_peer_suffix_is_identity_within_cap() {
    // Within the cap the suffix is returned verbatim (the common case).
    let suffix = "(react@18.2.0)(redux@4.0.5)";
    assert_eq!(effective_peer_suffix(suffix, 1000), suffix);
}

// Small cap forces the suffix to collapse to `(<short-hash>)`. Uses the
// nested-peer fixture that already proves correct behavior at the
// default cap — same fixture, different cap, different output.
#[test]
fn peer_suffix_is_hashed_when_exceeding_cap() {
    let mut consumer = mk_locked(
        "consumer",
        "1.0.0",
        &[("adapter", "1.0.0"), ("core", "1.0.0")],
        &[("adapter", "^1"), ("core", "^1")],
    );
    consumer.dep_path = "consumer@1.0.0".to_string();
    let mut adapter = mk_locked("adapter", "1.0.0", &[("core", "1.0.0")], &[("core", "^1")]);
    adapter.dep_path = "adapter@1.0.0".to_string();
    let core = mk_locked("core", "1.0.0", &[], &[]);

    let mut packages = BTreeMap::new();
    packages.insert("consumer@1.0.0".to_string(), consumer);
    packages.insert("adapter@1.0.0".to_string(), adapter);
    packages.insert("core@1.0.0".to_string(), core);

    let mut importers = BTreeMap::new();
    importers.insert(
        ".".to_string(),
        vec![DirectDep {
            name: "consumer".to_string(),
            dep_path: "consumer@1.0.0".to_string(),
            dep_type: DepType::Production,
            specifier: Some("^1".to_string()),
        }],
    );

    let graph = LockfileGraph {
        importers,
        packages,
        ..Default::default()
    };

    // Cap of 10 bytes is smaller than any realistic suffix.
    let options = PeerContextOptions {
        peers_suffix_max_length: 10,
        ..PeerContextOptions::default()
    };
    let out = apply_peer_contexts(graph, &options);

    let hashed = effective_peer_suffix("(adapter@1.0.0(core@1.0.0))(core@1.0.0)", 10);
    assert_eq!(
        out.importers["."][0].dep_path,
        format!("consumer@1.0.0{hashed}")
    );
}

// The keys that pnpm 10.34.4, 11.29.1 and 12.30.1 write under a short
// `peersSuffixMaxLength`. They measure and hash the whole suffix: with the peers
// that come up from a dependency (`both` depends on `form`), a peer on a cycle
// without its own peers, and the patch hash of a patched peer.
#[test]
fn a_long_suffix_is_hashed_as_pnpm_hashes_it() {
    let any = |names: &[&'static str]| names.iter().map(|n| (*n, "*")).collect::<Vec<_>>();
    let graph = root_graph(
        vec![
            mk_locked("react", "19.0.0", &[], &[]),
            mk_locked("dom", "1.0.0", &[], &[]),
            mk_locked("form", "1.0.0", &[], &any(&["dom"])),
            mk_locked("both", "1.0.0", &[("form", "1.0.0")], &any(&["react"])),
            mk_locked("loop-a", "1.0.0", &[], &any(&["loop-b"])),
            mk_locked("loop-b", "1.0.0", &[], &any(&["loop-a"])),
            mk_locked("usesloop", "1.0.0", &[], &any(&["loop-a"])),
        ],
        &[
            ("react", "19.0.0"),
            ("dom", "1.0.0"),
            ("both", "1.0.0"),
            ("loop-a", "1.0.0"),
            ("loop-b", "1.0.0"),
            ("usesloop", "1.0.0"),
        ],
    );
    let patch = "3f606e201d91d1fafbe9196b57055918b97c66c3e7beab9cd1860aa26d17492e";
    let short_loop = [
        "loop-a@1.0.0(loop-b@1.0.0)",
        "loop-b@1.0.0(loop-a@1.0.0)",
        "usesloop@1.0.0(loop-a@1.0.0)",
    ];
    for (max_length, patched, expected) in [
        (
            20,
            false,
            [
                "both@1.0.0(bad21fdda0939413b2beebee8062632c)",
                "form@1.0.0(dom@1.0.0)",
            ],
        ),
        (
            5,
            false,
            [
                "both@1.0.0(bad21fdda0939413b2beebee8062632c)",
                "form@1.0.0(4752a8ab70d47ba937e9c52de6bd243b)",
            ],
        ),
        (
            20,
            true,
            [
                "both@1.0.0(b6d6d3467c439063564dbea93b037bec)",
                "form@1.0.0(9e3b9d5cee0ff9ed1557dc79e8c30f7d)",
            ],
        ),
        // `dom@1.0.0(patch_hash=…)` has 86 characters. The graph's keys leave the
        // hash out; the writer puts it in.
        (
            85,
            true,
            [
                "both@1.0.0(b6d6d3467c439063564dbea93b037bec)",
                "form@1.0.0(9e3b9d5cee0ff9ed1557dc79e8c30f7d)",
            ],
        ),
        (
            86,
            true,
            [
                "both@1.0.0(b6d6d3467c439063564dbea93b037bec)",
                "form@1.0.0(dom@1.0.0)",
            ],
        ),
    ] {
        let mut graph = graph.clone();
        if patched {
            let hashes = &mut graph.patched_dependency_hashes;
            hashes.insert("dom@1.0.0".to_string(), patch.to_string());
        }
        let options = PeerContextOptions {
            peers_suffix_max_length: max_length,
            ..PeerContextOptions::default()
        };
        let out = apply_peer_contexts(graph, &options);
        let on_a_cycle = match max_length {
            5 => [
                "loop-a@1.0.0(4773b226db72a89b85d0e52302078a1e)",
                "loop-b@1.0.0(a8464c1eedb1da6f9dbdd57d574e0e98)",
                "usesloop@1.0.0(a8464c1eedb1da6f9dbdd57d574e0e98)",
            ],
            _ => short_loop,
        };
        let keys: Vec<_> = out
            .packages
            .keys()
            .filter(|key| key.contains('('))
            .collect();
        let expected: Vec<_> = expected.into_iter().chain(on_a_cycle).collect();
        assert_eq!(keys, expected, "{max_length}, patched: {patched}");
        assert_edges_resolve(&out);
    }
}

// The hash is of the suffix as the lockfile spells it, which has a folder's path. Each
// of the three writes these for `both`, with `p` patched and not.
#[test]
fn a_long_suffix_is_hashed_with_the_path_of_a_folder() {
    let mut kit = mk_locked("kit", "1.0.0", &[], &[]);
    let source = LocalSource::Directory("kit".into());
    let tail = source.dep_path("kit").replacen("kit@", "", 1);
    kit.dep_path = format!("kit@{tail}");
    kit.local_source = Some(source);
    let graph = root_graph(
        vec![
            kit,
            mk_locked("p", "1.0.0", &[], &[]),
            mk_locked("both", "1.0.0", &[], &[("kit", "*"), ("p", "*")]),
        ],
        &[("kit", &tail), ("p", "1.0.0"), ("both", "1.0.0")],
    );
    let patch = "e95ef33fedf73a6bf860abe96f72237fb5525ded79405c0e9bdd0a6be326319c";
    for (patched, hash) in [
        (false, "627577d6d62c046778120df452e13271"),
        (true, "eeb7206c2de2d0c636b86bc990bac843"),
    ] {
        let mut graph = graph.clone();
        if patched {
            let hashes = &mut graph.patched_dependency_hashes;
            hashes.insert("p@1.0.0".to_string(), patch.to_string());
        }
        let options = PeerContextOptions {
            peers_suffix_max_length: 10,
            ..PeerContextOptions::default()
        };
        let out = apply_peer_contexts(graph, &options);
        let key = format!("both@1.0.0({hash})");
        let keys = out.packages.keys();
        assert!(out.packages.contains_key(&key), "{key} not in {keys:?}");
        assert_edges_resolve(&out);
    }
}

// Default cap leaves the nested form byte-identical to pre-cap output.
// Regression guard: the wiring must not change behavior when the cap
// isn't hit — which is the overwhelmingly common case.
#[test]
fn peer_suffix_unchanged_when_within_cap() {
    let mut consumer = mk_locked(
        "consumer",
        "1.0.0",
        &[("adapter", "1.0.0"), ("core", "1.0.0")],
        &[("adapter", "^1"), ("core", "^1")],
    );
    consumer.dep_path = "consumer@1.0.0".to_string();
    let mut adapter = mk_locked("adapter", "1.0.0", &[("core", "1.0.0")], &[("core", "^1")]);
    adapter.dep_path = "adapter@1.0.0".to_string();
    let core = mk_locked("core", "1.0.0", &[], &[]);

    let mut packages = BTreeMap::new();
    packages.insert("consumer@1.0.0".to_string(), consumer);
    packages.insert("adapter@1.0.0".to_string(), adapter);
    packages.insert("core@1.0.0".to_string(), core);

    let mut importers = BTreeMap::new();
    importers.insert(
        ".".to_string(),
        vec![DirectDep {
            name: "consumer".to_string(),
            dep_path: "consumer@1.0.0".to_string(),
            dep_type: DepType::Production,
            specifier: Some("^1".to_string()),
        }],
    );

    let graph = LockfileGraph {
        importers,
        packages,
        ..Default::default()
    };
    let out = apply_peer_contexts(graph, &PeerContextOptions::default());

    // The nested-peer test's expected key must still be produced.
    assert!(
        out.packages
            .contains_key("consumer@1.0.0(adapter@1.0.0(core@1.0.0))(core@1.0.0)"),
        "default cap corrupted output: {:?}",
        out.packages.keys().collect::<Vec<_>>()
    );
}

// Fresh resolve: when the root manifest carries
// `"odd-alias": "npm:is-odd@3.0.1"`, the resolver must emit the
// graph keyed by the *alias* and stash the real registry name in
// `alias_of`. Before this fix, `task.name` was clobbered to
// `is-odd` at the `npm:` rewrite site, which collapsed
// `node_modules/odd-alias/` to `node_modules/is-odd/` and broke
// `require("odd-alias")` at runtime.
#[tokio::test]
async fn fresh_resolve_preserves_npm_alias_as_folder_name() {
    let is_odd = make_packument("is-odd", &["3.0.1"], "3.0.1");

    // Pre-seed the cache under the *real* package name — the
    // whole point of the fix is that the registry fetch keys by
    // the real name (`is-odd`), not the alias-qualified
    // `odd-alias` that would 404 the registry.
    let client = Arc::new(aube_registry::client::RegistryClient::new(
        "http://127.0.0.1:0",
    ));
    let mut resolver = Resolver::new(client);
    resolver
        .cache
        .insert(RegistryPackage::configured("is-odd"), is_odd);

    let mut manifest = PackageJson::default();
    manifest
        .dependencies
        .insert("odd-alias".to_string(), "npm:is-odd@3.0.1".to_string());

    let graph = resolver
        .resolve(&manifest, None)
        .await
        .expect("alias resolve failed");

    // Graph key and `LockedPackage.name` both carry the alias —
    // that's what the linker drops into `node_modules/` and what
    // any `require("odd-alias")` walks to.
    let pkg = graph
        .packages
        .get("odd-alias@3.0.1")
        .expect("aliased package must be keyed by the alias dep_path");
    assert_eq!(pkg.name, "odd-alias");
    assert_eq!(pkg.version, "3.0.1");
    assert_eq!(pkg.alias_of.as_deref(), Some("is-odd"));
    assert_eq!(pkg.registry_name(), "is-odd");

    // No stray `is-odd@3.0.1` entry from the rewrite leaking the
    // real name past the alias boundary.
    assert!(!graph.packages.contains_key("is-odd@3.0.1"));

    let root = graph.importers.get(".").unwrap();
    assert_eq!(root.len(), 1);
    assert_eq!(root[0].name, "odd-alias");
    assert_eq!(root[0].dep_path, "odd-alias@3.0.1");
}

// `"is-odd": "npm:is-odd@…"` names the package its key already does.
#[tokio::test]
async fn an_alias_to_its_own_name_is_a_plain_dependency() {
    let client = Arc::new(aube_registry::client::RegistryClient::new(
        "http://127.0.0.1:0",
    ));
    let mut resolver = Resolver::new(client);
    let is_odd = make_packument("is-odd", &["3.0.1"], "3.0.1");
    resolver
        .cache
        .insert(RegistryPackage::configured("is-odd"), is_odd);
    let mut manifest = PackageJson::default();
    let spec = "npm:is-odd@^3.0.0";
    manifest
        .dependencies
        .insert("is-odd".to_string(), spec.to_string());

    let graph = resolver.resolve(&manifest, None).await.unwrap();

    assert_eq!(graph.packages["is-odd@3.0.1"].alias_of, None);
    let direct = &graph.importers["."][0];
    assert_eq!(direct.dep_path, "is-odd@3.0.1");
    assert_eq!(direct.specifier.as_deref(), Some(spec));
}

// Catalog expansion happens before npm alias parsing. A versionless
// scoped alias such as `npm:@popperjs/core` must treat the leading `@`
// as the scope sigil and default its range to `latest`; otherwise the
// remainder (`popperjs/core`) is mistaken for GitHub shorthand.
#[tokio::test]
async fn fresh_resolve_handles_versionless_scoped_npm_alias_from_catalog() {
    let popper = make_packument("@popperjs/core", &["2.11.8"], "2.11.8");

    let client = Arc::new(aube_registry::client::RegistryClient::new(
        "http://127.0.0.1:0",
    ));
    let mut catalogs: BTreeMap<String, BTreeMap<String, String>> = BTreeMap::new();
    catalogs
        .entry("default".to_string())
        .or_default()
        .insert("popper2".to_string(), "npm:@popperjs/core".to_string());
    let mut resolver = Resolver::new(client).with_catalogs(catalogs);
    resolver
        .cache
        .insert(RegistryPackage::configured("@popperjs/core"), popper);

    let mut manifest = PackageJson::default();
    manifest
        .dependencies
        .insert("popper2".to_string(), "catalog:".to_string());

    let graph = resolver
        .resolve(&manifest, None)
        .await
        .expect("versionless scoped catalog alias should resolve from npm");

    let pkg = graph
        .packages
        .get("popper2@2.11.8")
        .expect("catalog alias must retain its user-facing package name");
    assert_eq!(pkg.name, "popper2");
    assert_eq!(pkg.version, "2.11.8");
    assert_eq!(pkg.alias_of.as_deref(), Some("@popperjs/core"));
    assert_eq!(pkg.registry_name(), "@popperjs/core");
    assert!(!graph.packages.contains_key("@popperjs/core@2.11.8"));

    let catalog = graph.catalogs.get("default").unwrap();
    let entry = catalog.get("popper2").unwrap();
    assert_eq!(entry.specifier, "npm:@popperjs/core");
    assert_eq!(entry.version, "2.11.8");
    assert_eq!(
        graph.importers["."][0].specifier.as_deref(),
        Some("catalog:"),
        "an ordinary catalog dependency keeps its manifest specifier"
    );
}

#[tokio::test]
async fn catalog_override_records_pnpm_resolved_lockfile_shape() {
    let is_number = make_packument("is-number", &["7.0.0"], "7.0.0");
    let client = Arc::new(aube_registry::client::RegistryClient::new(
        "http://127.0.0.1:0",
    ));
    let catalogs = BTreeMap::from([(
        "default".to_string(),
        BTreeMap::from([
            ("is-number".to_string(), "7.0.0".to_string()),
            ("123numeric".to_string(), "1.0.0".to_string()),
        ]),
    )]);
    let overrides = OverrideMap::from([
        ("is-number".to_string(), "catalog:".to_string()),
        (
            "parent/is-number@>=7.0.0".to_string(),
            "catalog:".to_string(),
        ),
        ("parent@^1>123numeric".to_string(), "catalog:".to_string()),
    ]);
    let mut resolver = Resolver::new(client)
        .with_catalogs(catalogs)
        .with_overrides(overrides);
    resolver
        .cache
        .insert(RegistryPackage::configured("is-number"), is_number);

    let mut manifest = PackageJson::default();
    manifest
        .dev_dependencies
        .insert("is-number".to_string(), "catalog:".to_string());

    let graph = resolver
        .resolve(&manifest, None)
        .await
        .expect("catalog override should resolve");

    assert_eq!(graph.overrides["is-number"], "7.0.0");
    assert_eq!(graph.overrides["parent/is-number@>=7.0.0"], "7.0.0");
    assert_eq!(graph.overrides["parent@^1>123numeric"], "1.0.0");
    let dep = &graph.importers["."][0];
    assert_eq!(dep.name, "is-number");
    assert_eq!(dep.specifier.as_deref(), Some("7.0.0"));
}

#[tokio::test]
async fn skipped_optional_override_keeps_raw_manifest_specifier() {
    let mut optional = make_packument("platform-only", &["7.0.0"], "7.0.0");
    let unsupported_os = if cfg!(target_os = "macos") {
        "linux"
    } else {
        "darwin"
    };
    optional.versions.get_mut("7.0.0").unwrap().os = vec![unsupported_os.to_string()].into();

    let client = Arc::new(aube_registry::client::RegistryClient::new(
        "http://127.0.0.1:0",
    ));
    let overrides = OverrideMap::from([("platform-only".to_string(), "7.0.0".to_string())]);
    let mut resolver = Resolver::new(client).with_overrides(overrides);
    resolver
        .cache
        .insert(RegistryPackage::configured("platform-only"), optional);

    let mut manifest = PackageJson::default();
    manifest
        .optional_dependencies
        .insert("platform-only".to_string(), "^6.0.0".to_string());

    let graph = resolver
        .resolve(&manifest, None)
        .await
        .expect("platform-skipped override should resolve");

    assert_eq!(
        graph.skipped_optional_dependencies["."]["platform-only"], "^6.0.0",
        "skipped-optional drift metadata must keep the manifest value"
    );
}

// Aliased dep + bare override targeting the user-facing (alias) name
// with a bare-range replacement: the override fires by name and replaces the
// range with `^3.14.2`. Without clearing `task.real_name` in the override
// path, the resolver kept fetching `@zkochan/js-yaml`'s packument and bailed
// with "no version of js-yaml matches range ^3.14.2".
#[tokio::test]
async fn override_with_bare_range_undoes_prior_alias() {
    let real_js_yaml = make_packument("js-yaml", &["3.14.2"], "3.14.2");
    let aliased = make_packument("@zkochan/js-yaml", &["0.0.11"], "0.0.11");

    let client = Arc::new(aube_registry::client::RegistryClient::new(
        "http://127.0.0.1:0",
    ));
    let mut overrides = OverrideMap::new();
    overrides.insert("js-yaml".to_string(), "^3.14.2".to_string());

    let mut resolver = Resolver::new(client).with_overrides(overrides);
    resolver
        .cache
        .insert(RegistryPackage::configured("js-yaml"), real_js_yaml);
    resolver
        .cache
        .insert(RegistryPackage::configured("@zkochan/js-yaml"), aliased);

    let mut manifest = PackageJson::default();
    manifest.dependencies.insert(
        "js-yaml".to_string(),
        "npm:@zkochan/js-yaml@0.0.11".to_string(),
    );

    let graph = resolver
        .resolve(&manifest, None)
        .await
        .expect("override should redirect back to real js-yaml");

    let pkg = graph
        .packages
        .get("js-yaml@3.14.2")
        .expect("override target must resolve to real js-yaml@3.14.2");
    assert_eq!(pkg.name, "js-yaml");
    assert_eq!(pkg.version, "3.14.2");
    assert!(
        pkg.alias_of.is_none(),
        "bare-range override must clear the prior npm: alias, got alias_of={:?}",
        pkg.alias_of,
    );
    assert!(!graph.packages.contains_key("js-yaml@0.0.11"));
    assert!(!graph.packages.contains_key("@zkochan/js-yaml@0.0.11"));
    assert_eq!(
        graph.importers["."][0].specifier.as_deref(),
        Some("^3.14.2"),
        "overrides rewrite direct importer specifiers"
    );
}

// Through 11.28.11, pnpm overrides a manifest before it resolves catalogs, so a
// `catalog:` dependency meets each selector as the text `catalog:`. A range-keyed
// selector never fires on it, whatever range the catalog holds, and the
// importer keeps `specifier: 'catalog:'` (nubjs/nub#771: writing the
// override value instead failed `pnpm install --frozen-lockfile`). pnpm's own
// workspace has exactly this shape: catalog `js-yaml: npm:@zkochan/js-yaml@0.0.11`
// beside the override `js-yaml@<3.14.2: ^3.14.2`, and its lockfile keeps the
// aliased 0.0.11 under `catalog:`. pnpm since then reads the catalog's own range,
// and an alias is no range, so that shape resolves the same. A bare name does fire.
#[tokio::test]
async fn a_range_override_leaves_an_aliased_catalog_dependency_alone() {
    async fn resolve_with(
        override_key: &str,
        selection: override_rule::OverrideSelection,
    ) -> LockfileGraph {
        let client = Arc::new(aube_registry::client::RegistryClient::new(
            "http://127.0.0.1:0",
        ));
        let mut catalogs: BTreeMap<String, BTreeMap<String, String>> = BTreeMap::new();
        catalogs.entry("default".to_string()).or_default().insert(
            "js-yaml".to_string(),
            "npm:@zkochan/js-yaml@0.0.11".to_string(),
        );
        let mut overrides = OverrideMap::new();
        overrides.insert(override_key.to_string(), "^3.14.2".to_string());
        let mut resolver = Resolver::new(client)
            .with_catalogs(catalogs)
            .with_overrides(overrides)
            .with_override_selection(selection);
        resolver.cache.insert(
            RegistryPackage::configured("js-yaml"),
            make_packument("js-yaml", &["3.14.2"], "3.14.2"),
        );
        resolver.cache.insert(
            RegistryPackage::configured("@zkochan/js-yaml"),
            make_packument("@zkochan/js-yaml", &["0.0.11"], "0.0.11"),
        );
        let mut manifest = PackageJson::default();
        manifest
            .dependencies
            .insert("js-yaml".to_string(), "catalog:".to_string());
        resolver.resolve(&manifest, None).await.unwrap()
    }

    use override_rule::OverrideSelection;
    let others = [OverrideSelection::NPM, OverrideSelection::BUN];
    for selection in OverrideSelection::ALL.into_iter().chain(others) {
        let graph = resolve_with("js-yaml@<3.14.2", selection).await;
        let direct = &graph.importers["."][0];
        assert_eq!(direct.specifier.as_deref(), Some("catalog:"));
        assert_eq!(direct.dep_path, "js-yaml@0.0.11");
        assert_eq!(
            graph.packages[&direct.dep_path].alias_of.as_deref(),
            Some("@zkochan/js-yaml")
        );
        assert!(graph.catalogs["default"].contains_key("js-yaml"));

        let graph = resolve_with("js-yaml", selection).await;
        let direct = &graph.importers["."][0];
        assert_eq!(direct.specifier.as_deref(), Some("^3.14.2"));
        assert_eq!(direct.dep_path, "js-yaml@3.14.2");
        assert!(
            graph.catalogs.is_empty(),
            "an override leaves no `catalog:` dependency for the lockfile to record"
        );
    }
}

// The frozen-lockfile check must reach the same verdict as resolution on a
// `catalog:` dependency. Of a bare override and a range-keyed one, pnpm through
// 11.28.11 applies only the bare one to the catalog reference, and pnpm since
// then the range-keyed one to the range behind it.
#[tokio::test]
async fn frozen_check_accepts_what_resolution_wrote_for_a_catalog_dependency() {
    let mut catalogs: BTreeMap<String, BTreeMap<String, String>> = BTreeMap::new();
    catalogs
        .entry("default".to_string())
        .or_default()
        .insert("is-odd".to_string(), "^3.0.0".to_string());
    let overrides: OverrideMap = [("is-odd", "2.0.0"), ("is-odd@>=3", "3.0.1")]
        .into_iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
    for (release, recorded) in [((11, 28, 11), "2.0.0"), ((11, 28, 12), "3.0.1")] {
        let client = Arc::new(aube_registry::client::RegistryClient::new(
            "http://127.0.0.1:0",
        ));
        let mut resolver = Resolver::new(client)
            .with_catalogs(catalogs.clone())
            .with_overrides(overrides.clone())
            .with_override_selection(override_rule::OverrideSelection::of_pnpm(release)[0]);
        resolver.cache.insert(
            RegistryPackage::configured("is-odd"),
            make_packument("is-odd", &["2.0.0", "3.0.1"], "3.0.1"),
        );
        let mut manifest = PackageJson::default();
        manifest
            .dependencies
            .insert("is-odd".to_string(), "catalog:".to_string());

        let graph = resolver.resolve(&manifest, None).await.unwrap();
        let direct = &graph.importers["."][0];
        assert_eq!(direct.specifier.as_deref(), Some(recorded));
        assert_eq!(direct.dep_path, format!("is-odd@{recorded}"));
        assert_eq!(
            graph.check_drift(&manifest, &overrides, &[], &catalogs),
            aube_lockfile::DriftStatus::Fresh
        );
    }
}

// Whatever override resolution applies to a direct dependency, the lockfile it
// writes reads fresh. In the last two sets the value the first pick wrote is one
// the other override matches, which does not get a say.
#[tokio::test]
async fn frozen_check_accepts_what_resolution_wrote_for_a_range_override() {
    for (overrides, recorded) in [
        (&[("semver@>=7.5.0", "7.6.0")][..], "7.6.0"),
        (
            &[
                ("semver@>=7.0.0 <7.7.0", "7.6.0"),
                ("semver@>=7.5.0 <8", "7.7.0"),
            ],
            "7.6.0",
        ),
        (
            &[("semver@>=7.5.0 <8", "6.3.1"), ("semver", "7.7.0")],
            "6.3.1",
        ),
        (&[("semver@^7", "6.3.1"), ("semver@^6", "6.3.2")], "6.3.1"),
        // A project is the parent of its own dependencies.
        (&[("semver", "7.7.0"), ("app>semver", "7.6.0")], "7.6.0"),
        (&[("semver@", "7.5.0")], "7.5.0"),
        (&[("semver@", "6.3.1")], "^7.0.0"),
        (&[("semve*", "6.3.1")], "6.3.1"),
        (&[("a*>semver:prod", "6.3.1")], "6.3.1"),
        (&[("semver:optional", "6.3.1")], "^7.0.0"),
    ] {
        let overrides: OverrideMap = overrides
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        let client = Arc::new(aube_registry::client::RegistryClient::new(
            "http://127.0.0.1:0",
        ));
        let mut resolver = Resolver::new(client).with_overrides(overrides.clone());
        resolver.cache.insert(
            RegistryPackage::configured("semver"),
            make_packument(
                "semver",
                &["6.3.1", "6.3.2", "7.5.0", "7.6.0", "7.7.0"],
                "7.7.0",
            ),
        );
        let mut manifest = PackageJson {
            name: Some("app".to_string()),
            ..Default::default()
        };
        manifest
            .dependencies
            .insert("semver".to_string(), "^7.0.0".to_string());

        let graph = resolver.resolve(&manifest, None).await.unwrap();
        let direct = &graph.importers["."][0];
        assert_eq!(direct.specifier.as_deref(), Some(recorded), "{overrides:?}");
        assert_eq!(
            graph.check_drift(&manifest, &overrides, &[], &BTreeMap::new()),
            aube_lockfile::DriftStatus::Fresh,
            "{overrides:?}"
        );
    }
}

// `blockExoticSubdeps` refuses a dependency, and leaves an optional one out.
#[tokio::test]
async fn an_override_lets_an_exotic_dependency_of_its_own_section_in() {
    for (declared, key, expected) in [
        (Section::Prod, "child:prod", Some("1.0.0")),
        (Section::Prod, "child:optional", None),
        (Section::Optional, "child:prod", Some("-")),
        (Section::Optional, "child:optional", Some("1.0.0")),
    ] {
        let mut parent = make_packument("parent", &["1.0.0"], "1.0.0");
        let meta = parent.versions.get_mut("1.0.0").unwrap();
        let section = match declared {
            Section::Optional => &mut meta.optional_dependencies,
            _ => &mut meta.dependencies,
        };
        section.insert("child".into(), "github:acme/child".into());
        let client = aube_registry::client::RegistryClient::new("http://127.0.0.1:0");
        let overrides = OverrideMap::from([(key.to_string(), "1.0.0".to_string())]);
        let mut resolver = Resolver::new(Arc::new(client)).with_overrides(overrides);
        for packument in [parent, make_packument("child", &["1.0.0"], "1.0.0")] {
            let name = RegistryPackage::configured(&packument.name);
            resolver.cache.insert(name, packument);
        }
        let mut manifest = PackageJson::default();
        manifest
            .dependencies
            .insert("parent".into(), "1.0.0".into());
        let got = match resolver.resolve(&manifest, None).await {
            Ok(graph) => {
                let child = graph.packages["parent@1.0.0"].dependencies.get("child");
                Some(child.map_or("-".to_string(), String::clone))
            }
            Err(Error::BlockedExoticSubdep(_)) => None,
            Err(error) => panic!("{declared:?}, {key}: {error:?}"),
        };
        assert_eq!(got.as_deref(), expected, "{declared:?}, {key}");
    }
}

// pnpm installs the optional declaration of a name that is in `dependencies` too.
#[tokio::test]
async fn an_override_for_one_section_goes_by_where_a_project_declares_the_name() {
    const TWICE: &[&str] = &["optionalDependencies", "dependencies"];
    for (sections, key, recorded) in [
        (TWICE, "semver:optional", "6.3.1"),
        (TWICE, "semver:prod", "^7.0.0"),
        (&["devDependencies"], "semver:prod", "^7.0.0"),
        (&["devDependencies"], "semver", "6.3.1"),
    ] {
        let mut manifest = serde_json::json!({ "name": "app" });
        for section in sections {
            manifest[section] = serde_json::json!({ "semver": "^7.0.0" });
        }
        let manifest: PackageJson = serde_json::from_value(manifest).unwrap();
        let overrides = OverrideMap::from([(key.to_string(), "6.3.1".to_string())]);
        let client = aube_registry::client::RegistryClient::new("http://127.0.0.1:0");
        let resolver = Resolver::new(Arc::new(client)).with_overrides(overrides.clone());
        let mut resolver = resolver.with_auto_install_peers(true);
        resolver.cache.insert(
            RegistryPackage::configured("semver"),
            make_packument("semver", &["6.3.1", "7.7.0"], "7.7.0"),
        );
        let graph = resolver.resolve(&manifest, None).await.unwrap();
        let direct = &graph.importers["."][0];
        let case = format!("{key}, in {sections:?}");
        let kind = aube_lockfile::LockfileKind::Pnpm;
        assert_eq!(direct.specifier.as_deref(), Some(recorded), "{case}");
        assert_eq!(
            graph.check_drift_for_kind(&manifest, &overrides, &[], &BTreeMap::new(), kind),
            aube_lockfile::DriftStatus::Fresh,
            "{case}"
        );
    }
}

// pnpm and Bun let `parent>child` name any project, npm only a workspace member.
#[tokio::test]
async fn npm_scopes_no_override_to_the_root_project() {
    use override_rule::OverrideSelection;
    for (selection, root) in [
        (OverrideSelection::CURRENT, "7.5.0"),
        (OverrideSelection::BUN, "7.5.0"),
        (OverrideSelection::NPM, "7.7.0"),
    ] {
        let overrides = [("app>semver", "7.5.0"), ("member>semver", "7.6.0")]
            .map(|(k, v)| (k.to_string(), v.to_string()));
        let client = Arc::new(aube_registry::client::RegistryClient::new(
            "http://127.0.0.1:0",
        ));
        let mut resolver = Resolver::new(client)
            .with_overrides(overrides.into())
            .with_override_selection(selection);
        resolver.cache.insert(
            RegistryPackage::configured("semver"),
            make_packument("semver", &["7.5.0", "7.6.0", "7.7.0"], "7.7.0"),
        );
        let project = |name: &str| PackageJson {
            name: Some(name.to_string()),
            dependencies: [("semver".to_string(), "^7.0.0".to_string())].into(),
            ..Default::default()
        };
        let manifests = [
            (".".to_string(), project("app")),
            ("packages/member".to_string(), project("member")),
        ];
        let graph = resolver
            .resolve_workspace(&manifests, None, &Members::default())
            .await
            .unwrap();
        for (importer, version) in [(".", root), ("packages/member", "7.6.0")] {
            assert_eq!(
                graph.importers[importer][0].dep_path,
                format!("semver@{version}"),
                "{importer} under {selection:?}"
            );
        }
    }
}

/// A resolver that knows only packages that lead to `leaf`.
fn resolver_towards_leaf(overrides: &[(&str, &str)]) -> Resolver {
    let client = Arc::new(aube_registry::client::RegistryClient::new(
        "http://127.0.0.1:0",
    ));
    let overrides = overrides
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()));
    let mut resolver = Resolver::new(client).with_overrides(overrides.collect());
    for (name, versions, dependency) in [
        ("far", &["1.0.0"][..], Some("parent")),
        ("newer", &["1.0.0"], Some("parent@^2.0.0")),
        ("parent", &["1.0.0", "1.1.0", "2.0.0"], Some("shared")),
        ("another", &["1.0.0"], Some("path")),
        ("path", &["1.0.0"], Some("shared")),
        ("shared", &["1.0.0"], Some("middle")),
        ("middle", &["1.0.0"], Some("leaf")),
        ("leaf", &["1.0.0", "2.0.0"], None),
    ] {
        let mut packument = make_packument(name, versions, versions[versions.len() - 1]);
        for version in packument.versions.values_mut() {
            version.dependencies.extend(dependency.map(wanted));
        }
        resolver
            .cache
            .insert(RegistryPackage::configured(name), packument);
    }
    resolver
}

/// The dependency `name[@range]` declares.
fn wanted(dependency: &str) -> (String, String) {
    let (name, range) = dependency.split_once('@').unwrap_or((dependency, "^1.0.0"));
    (name.to_string(), range.to_string())
}

/// Resolves `projects`, the root first, each with the `name@range`s it depends on.
async fn resolve_projects(
    mut resolver: Resolver,
    projects: &[(&str, &[&str])],
    existing: Option<&aube_lockfile::LockfileGraph>,
) -> aube_lockfile::LockfileGraph {
    let mut manifests = Vec::new();
    for (name, dependencies) in projects {
        let manifest = PackageJson {
            name: Some(name.to_string()),
            version: Some("1.0.0".to_string()),
            dependencies: dependencies.iter().map(|name| wanted(name)).collect(),
            ..Default::default()
        };
        if manifests.is_empty() {
            manifests.push((".".to_string(), manifest));
        } else {
            manifests.push((format!("packages/{name}"), manifest));
        }
    }
    resolver
        .resolve_workspace(&manifests, existing, &Members::new(&manifests, "."))
        .await
        .unwrap()
}

async fn resolve_towards_leaf(
    overrides: &[(&str, &str)],
    projects: &[(&str, &[&str])],
    existing: Option<&aube_lockfile::LockfileGraph>,
) -> aube_lockfile::LockfileGraph {
    resolve_projects(resolver_towards_leaf(overrides), projects, existing).await
}

fn versions_of(graph: &aube_lockfile::LockfileGraph, name: &str) -> Vec<String> {
    let packages = graph.packages.values();
    let named = packages.filter(|package| package.name == name);
    named.map(|package| package.version.clone()).collect()
}

/// `graph` as read back from a lockfile that keeps no declared ranges, as pnpm's
/// does not.
fn without_declarations(graph: &aube_lockfile::LockfileGraph) -> aube_lockfile::LockfileGraph {
    let mut graph = graph.clone();
    for package in graph.packages.values_mut() {
        package.declared_dependencies_known = false;
    }
    graph
}

// npm's nested form reaches everything below its parent, a workspace member
// included. A package another path shares resolves once, and takes the override
// though that path came first.
#[tokio::test]
async fn an_override_at_a_distance_reaches_what_another_path_shares() {
    let pinned = &[("parent>**>leaf", "2.0.0")][..];
    let removed = &[("parent>**>leaf", "-")][..];
    let member = &[("member>**>leaf", "2.0.0")][..];
    let inner = &[("member>**>parent>**>leaf", "2.0.0")][..];
    let apart = &[
        ("parent>**>path>**>leaf", "2.0.0"),
        ("path>**>parent>**>leaf", "2.0.0"),
    ][..];
    let beside = &[("parent>**>leaf", "2.0.0"), ("another>**>middle", "1.0.0")][..];
    let none = &[][..];
    for (overrides, root, member, want) in [
        (pinned, &["parent"][..], none, &["2.0.0"][..]),
        (pinned, &["shared", "parent"], none, &["2.0.0"]),
        (pinned, &["shared", "far"], none, &["2.0.0"]),
        (pinned, &["shared"], &["far"], &["2.0.0"]),
        (pinned, &["shared"], none, &["1.0.0"]),
        (removed, &["shared", "parent"], none, &[]),
        (removed, &["shared", "far"], none, &[]),
        (member, &["shared"], &["shared"], &["2.0.0"]),
        (member, &["shared"], none, &["1.0.0"]),
        (beside, &["parent"], &["another"], &["2.0.0"]),
        (inner, &["shared"], &["far"], &["2.0.0"]),
        // Neither path holds both packages that a rule names.
        (inner, &["parent"], &["another"], &["1.0.0"]),
        (apart, &["parent"], &["another"], &["1.0.0"]),
    ] {
        let projects = [("app", root), ("member", member)];
        let graph = resolve_towards_leaf(overrides, &projects, None).await;
        let leaves = |graph: &_| versions_of(graph, "leaf");
        assert_eq!(leaves(&graph), want, "{overrides:?} in {projects:?}");
        let again = resolve_towards_leaf(overrides, &projects, Some(&graph)).await;
        assert_eq!(leaves(&again), want, "{overrides:?} in {projects:?}, again");
        let without = resolve_towards_leaf(&[], &projects, Some(&graph)).await;
        assert_eq!(leaves(&without), ["1.0.0"], "{projects:?} without it");
        let added = resolve_towards_leaf(overrides, &projects, Some(&without)).await;
        assert_eq!(leaves(&added), want, "{overrides:?} added in {projects:?}");
        // The value alone changes, in a lockfile that keeps no declarations.
        let mut other = without_declarations(&graph);
        for value in other.overrides.values_mut() {
            *value = "1.5.0".to_string();
        }
        let moved = resolve_towards_leaf(overrides, &projects, Some(&other)).await;
        assert_eq!(leaves(&moved), want, "{overrides:?} moved in {projects:?}");
    }
    // A rule outside the nested one takes over `shared`, and all that is below it.
    let outside = [pinned[0], ("shared", "1.0.0")];
    let projects = [("app", &["parent"][..])];
    let inside = resolve_towards_leaf(pinned, &projects, None).await;
    let bare = without_declarations(&inside);
    for existing in [None, Some(&inside), Some(&bare)] {
        let graph = resolve_towards_leaf(&outside, &projects, existing).await;
        assert_eq!(versions_of(&graph, "leaf"), ["1.0.0"]);
    }
}

// In `{"parent@1.0.0": {"leaf": "2.0.0"}}` the key picks the dependencies by the
// range they declare, and overrides them to its own.
#[tokio::test]
async fn an_override_nested_under_a_version_pins_the_package_that_holds_it() {
    for (overrides, declared, parent, leaf) in [
        (
            &[("parent@1.0.0>**>leaf", "2.0.0")][..],
            "parent@^1.0.0",
            "1.0.0",
            "2.0.0",
        ),
        (
            &[("parent@1.0.0>**>leaf", "2.0.0")],
            "parent@^2.0.0",
            "2.0.0",
            "1.0.0",
        ),
        (
            &[("parent@1", "2.0.0"), ("parent@1>**>leaf", "2.0.0")],
            "parent@^1.0.0",
            "2.0.0",
            "2.0.0",
        ),
        (
            &[("parent@1", "2.0.0"), ("parent@1>**>leaf", "2.0.0")],
            "parent@^2.0.0",
            "2.0.0",
            "1.0.0",
        ),
        (
            &[("parent@1", "2.0.0"), ("parent@1>**>leaf", "2.0.0")],
            "far",
            "2.0.0",
            "2.0.0",
        ),
        (
            &[("parent@1", "2.0.0"), ("parent@1>**>leaf", "2.0.0")],
            "newer",
            "2.0.0",
            "1.0.0",
        ),
        (
            &[("parent@1>**>leaf", "2.0.0"), ("parent", "1.1.0")],
            "newer",
            "1.1.0",
            "1.0.0",
        ),
    ] {
        let projects = [("app", &[declared][..])];
        let graph = resolve_towards_leaf(overrides, &projects, None).await;
        let again = resolve_towards_leaf(overrides, &projects, Some(&graph)).await;
        let bare = without_declarations(&graph);
        let bare = resolve_towards_leaf(overrides, &projects, Some(&bare)).await;
        // From before the nested override, `parent` is known by its version alone.
        let flat = overrides.iter().filter(|(key, _)| !key.contains("**"));
        let flat: Vec<_> = flat.copied().collect();
        let before = resolve_towards_leaf(&flat, &projects, None).await;
        let before = without_declarations(&before);
        let added = resolve_towards_leaf(overrides, &projects, Some(&before)).await;
        for graph in [graph, again, bare, added] {
            let versions = [versions_of(&graph, "parent"), versions_of(&graph, "leaf")];
            assert_eq!(versions, [[parent], [leaf]], "{overrides:?} on {declared}");
        }
    }
}

// A project's overrides hold in the projects it links to as in any dependency.
#[tokio::test]
async fn an_override_nested_under_a_project_reaches_through_the_links_below_it() {
    let projects = [
        ("app", &[][..]),
        ("outer", &["inner@workspace:*"]),
        ("inner", &["shared"]),
    ];
    let plain = resolve_towards_leaf(&[], &projects, None).await;
    assert_eq!(versions_of(&plain, "leaf"), ["1.0.0"]);
    for (overrides, want) in [
        (&[("outer>**>leaf", "2.0.0")][..], "2.0.0"),
        (&[("outer>**>inner>**>leaf", "2.0.0")], "2.0.0"),
        // A key's range takes a project by its version, and never replaces it.
        (&[("inner@1>**>leaf", "2.0.0")], "2.0.0"),
        (&[("inner@2>**>leaf", "2.0.0")], "1.0.0"),
        // The root project is not above its workspace.
        (&[("app>**>leaf", "2.0.0")], "1.0.0"),
    ] {
        for existing in [None, Some(&plain)] {
            let graph = resolve_towards_leaf(overrides, &projects, existing).await;
            assert_eq!(versions_of(&graph, "leaf"), [want], "{overrides:?}");
            let inner = &graph.importers["packages/outer"][0].dep_path;
            assert_eq!(inner, &plain.importers["packages/outer"][0].dep_path);
        }
    }
}

// A directory npm links is no member: a range on its name takes the release, so
// only its path carries an override to it.
#[tokio::test]
async fn an_override_nested_under_a_project_reaches_a_linked_directory_by_path() {
    let root = tempfile::tempdir().unwrap();
    let json = r#"{"name":"shared","version":"1.0.0","dependencies":{"leaf":"^1.0.0"}}"#;
    std::fs::create_dir(root.path().join("shared")).unwrap();
    std::fs::write(root.path().join("shared/package.json"), json).unwrap();
    for (dependency, want) in [
        ("shared@file:../../shared", "leaf@2.0.0"),
        ("shared@^1.0.0", "leaf@1.0.0"),
    ] {
        let resolver = resolver_towards_leaf(&[("outer>**>leaf", "2.0.0")])
            .with_project_root(root.path().to_path_buf())
            .with_npm_links(true);
        let projects = [
            ("app", &["shared@file:./shared"][..]),
            ("outer", &[dependency]),
        ];
        let graph = resolve_projects(resolver, &projects, None).await;
        assert_eq!(graph.importers["shared"][0].dep_path, want, "{dependency}");
    }
}

// A package can enter or leave a nested override's block with the overrides as
// they were, and the lockfile keeps the version it had on the other side.
#[tokio::test]
async fn an_override_nested_under_a_package_follows_what_it_comes_to_reach() {
    let inner = ("inner", &["shared"][..]);
    let none = &[][..];
    let app = ("app", none);
    for (parent, dependency, value, pinned) in [
        ("outer", "inner@workspace:*", "2.0.0", &["2.0.0"][..]),
        ("outer", "other@workspace:inner@*", "2.0.0", &["2.0.0"]),
        ("outer", "other@workspace:../inner", "2.0.0", &["2.0.0"]),
        ("parent", "parent", "2.0.0", &["2.0.0"]),
        ("parent", "parent", "-", &[]),
    ] {
        let key = format!("{parent}>**>leaf");
        let overrides = [(key.as_str(), value)];
        let brings = [dependency];
        let inside = [app, ("outer", &brings[..]), inner];
        let outside = [app, ("outer", none), inner];
        let mut graph = resolve_towards_leaf(&overrides, &outside, None).await;
        for (projects, leaf) in [
            (&inside[..], pinned),
            (&outside, &["1.0.0"]),
            (&inside, pinned),
            (&[app, inner], &["1.0.0"]),
        ] {
            let existing = without_declarations(&graph);
            graph = resolve_towards_leaf(&overrides, projects, Some(&existing)).await;
            assert_eq!(
                versions_of(&graph, "leaf"),
                leaf,
                "{key}: {value}, {projects:?}"
            );
        }
    }
}

// Reading a package again takes its packument, which an offline install may lack.
#[tokio::test]
async fn an_override_nested_under_an_absent_package_leaves_the_others_reused() {
    let projects = [("app", &["another"][..])];
    for value in ["2.0.0", "-"] {
        let overrides = [("parent>**>leaf", value)];
        let graph = resolve_towards_leaf(&overrides, &projects, None).await;
        let mut offline = resolver_towards_leaf(&overrides);
        offline.cache.clear();
        let graph = resolve_projects(offline, &projects, Some(&without_declarations(&graph))).await;
        assert_eq!(versions_of(&graph, "leaf"), ["1.0.0"], "{value}");
    }
}

#[tokio::test]
async fn fresh_resolve_preserves_jsr_name_as_folder_name() {
    let jsr_collections = make_packument("@jsr/std__collections", &["1.1.6"], "1.1.6");

    let client = Arc::new(aube_registry::client::RegistryClient::new(
        "http://127.0.0.1:0",
    ));
    let mut resolver = Resolver::new(client);
    resolver.cache.insert(
        RegistryPackage::configured("@jsr/std__collections"),
        jsr_collections,
    );

    let mut manifest = PackageJson::default();
    manifest
        .dependencies
        .insert("@std/collections".to_string(), "jsr:^1.1.6".to_string());

    let graph = resolver
        .resolve(&manifest, None)
        .await
        .expect("jsr resolve failed");

    let pkg = graph
        .packages
        .get("@std/collections@1.1.6")
        .expect("jsr package must be keyed by the user-facing dep_path");
    assert_eq!(pkg.name, "@std/collections");
    assert_eq!(pkg.version, "1.1.6");
    assert_eq!(pkg.alias_of.as_deref(), Some("@jsr/std__collections"));
    assert_eq!(pkg.registry_name(), "@jsr/std__collections");
    assert!(
        pkg.tarball_url
            .as_deref()
            .is_some_and(|url| url.contains("@jsr/std__collections")),
        "JSR resolver output must preserve dist.tarball"
    );
    assert!(!graph.packages.contains_key("@jsr/std__collections@1.1.6"));

    let root = graph.importers.get(".").unwrap();
    assert_eq!(root.len(), 1);
    assert_eq!(root[0].name, "@std/collections");
    assert_eq!(root[0].dep_path, "@std/collections@1.1.6");
}

// A package listed in both `dependencies` and `devDependencies`
// must appear in the resolved importer's direct-dep list exactly
// once, with `dep_type = Production` (matches pnpm: production
// wins, dev entry is silently dropped). Without dedupe the linker
// sees the same name twice and parallel step 2 races to create
// the shared `node_modules/<name>` symlink, producing EEXIST.
#[tokio::test]
async fn same_dep_in_dependencies_and_dev_dependencies_dedupes() {
    let pmap = make_packument("p-map", &["7.0.4"], "7.0.4");

    let client = Arc::new(aube_registry::client::RegistryClient::new(
        "http://127.0.0.1:0",
    ));
    let mut resolver = Resolver::new(client);
    resolver
        .cache
        .insert(RegistryPackage::configured("p-map"), pmap);

    let mut manifest = PackageJson::default();
    manifest
        .dependencies
        .insert("p-map".to_string(), "7.0.4".to_string());
    manifest
        .dev_dependencies
        .insert("p-map".to_string(), "7.0.4".to_string());

    let graph = resolver
        .resolve(&manifest, None)
        .await
        .expect("resolve failed");

    let root = graph.importers.get(".").unwrap();
    assert_eq!(
        root.len(),
        1,
        "p-map must appear once in root deps, got {root:?}"
    );
    assert_eq!(root[0].name, "p-map");
    assert_eq!(root[0].dep_type, DepType::Production);
}

// `optionalDependencies` wins over `dependencies` when the same name
// appears in both — same race hazard, same fix. pnpm 9 and 10 file the
// name under the importer's `optionalDependencies`.
#[tokio::test]
async fn same_dep_in_dependencies_and_optional_dependencies_dedupes() {
    let pmap = make_packument("p-map", &["7.0.4"], "7.0.4");

    let client = Arc::new(aube_registry::client::RegistryClient::new(
        "http://127.0.0.1:0",
    ));
    let mut resolver = Resolver::new(client);
    resolver
        .cache
        .insert(RegistryPackage::configured("p-map"), pmap);

    let mut manifest = PackageJson::default();
    manifest
        .dependencies
        .insert("p-map".to_string(), "7.0.4".to_string());
    manifest
        .optional_dependencies
        .insert("p-map".to_string(), "7.0.4".to_string());

    let graph = resolver
        .resolve(&manifest, None)
        .await
        .expect("resolve failed");

    let root = graph.importers.get(".").unwrap();
    assert_eq!(
        root.len(),
        1,
        "p-map must appear once in root deps, got {root:?}"
    );
    assert_eq!(root[0].name, "p-map");
    assert_eq!(root[0].dep_type, DepType::Optional);
}

// `optionalDependencies` wins over `devDependencies` too, as pnpm 9 and
// 10 file it. Covers the remaining overlap branch.
#[tokio::test]
async fn same_dep_in_dev_and_optional_dependencies_dedupes() {
    let pmap = make_packument("p-map", &["7.0.4"], "7.0.4");

    let client = Arc::new(aube_registry::client::RegistryClient::new(
        "http://127.0.0.1:0",
    ));
    let mut resolver = Resolver::new(client);
    resolver
        .cache
        .insert(RegistryPackage::configured("p-map"), pmap);

    let mut manifest = PackageJson::default();
    manifest
        .dev_dependencies
        .insert("p-map".to_string(), "7.0.4".to_string());
    manifest
        .optional_dependencies
        .insert("p-map".to_string(), "7.0.4".to_string());

    let graph = resolver
        .resolve(&manifest, None)
        .await
        .expect("resolve failed");

    let root = graph.importers.get(".").unwrap();
    assert_eq!(
        root.len(),
        1,
        "p-map must appear once in root deps, got {root:?}"
    );
    assert_eq!(root[0].name, "p-map");
    assert_eq!(root[0].dep_type, DepType::Optional);
}

#[test]
fn pick_version_exact_pin_not_hijacked_by_dist_tag() {
    let mut packument = make_packument("foo", &["1.0.0", "1.5.0"], "1.5.0");
    packument
        .dist_tags
        .insert("1.0.0".to_string(), "1.5.0".to_string());
    let result = pick_version(
        &packument,
        "1.0.0",
        None,
        false,
        None,
        None,
        false,
        |_, _| false,
    )
    .unwrap();
    assert_eq!(result.version, "1.0.0");
}

/// Packument with a `time` map: `old` versions dated 2020, `fresh` ones
/// dated 2099 — deterministically before/after any wall-clock cutoff a
/// test-sized `minutes` value produces.
fn make_timed_packument(name: &str, old: &[&str], fresh: &[&str], latest: &str) -> Packument {
    let all: Vec<&str> = old.iter().chain(fresh.iter()).copied().collect();
    let mut packument = make_packument(name, &all, latest);
    for v in old {
        packument
            .time
            .insert(v.to_string(), "2020-01-01T00:00:00.000Z".to_string());
    }
    for v in fresh {
        packument
            .time
            .insert(v.to_string(), "2099-01-01T00:00:00.000Z".to_string());
    }
    packument
}

fn mra(minutes: u64, strict: bool, exclude: &[&str]) -> MinimumReleaseAge {
    let rules: Vec<String> = exclude.iter().map(|s| s.to_string()).collect();
    let (exclude, errors) = crate::trust::PackageVersionPolicy::parse_lossy(rules);
    assert!(errors.is_empty(), "test exclude rules must parse");
    MinimumReleaseAge {
        limit: AgeLimit::Minutes(minutes),
        exclude,
        strict,
        undated: UndatedVersions::Refused,
    }
}

#[test]
fn pick_version_for_add_steers_gated_latest_to_mature_version() {
    // The freshly published version is the one tagged `latest` — the
    // classic supply-chain scenario minimumReleaseAge exists for.
    let packument = make_timed_packument("foo", &["1.0.0"], &["1.1.0"], "1.1.0");
    let gate = mra(1440, false, &[]);
    let result = pick_version_for_add(&packument, "foo", "*", Some(&gate)).unwrap();
    assert_eq!(result.version, "1.0.0");
}

#[test]
fn pick_version_for_add_prefers_mature_latest_tag() {
    // A mature `latest` tag wins over a higher untagged fresh version,
    // matching the resolver's dist-tag preference.
    let packument = make_timed_packument("foo", &["1.0.0"], &["2.0.0"], "1.0.0");
    let gate = mra(1440, false, &[]);
    let result = pick_version_for_add(&packument, "foo", "*", Some(&gate)).unwrap();
    assert_eq!(result.version, "1.0.0");
}

#[test]
fn pick_version_for_add_lenient_fallback_admits_exact_pin() {
    // An exact pin of a fresh version has no older alternative; the
    // lenient (default) mode honors it, same as full resolution.
    let packument = make_timed_packument("foo", &["1.0.0"], &["1.1.0"], "1.1.0");
    let gate = mra(1440, false, &[]);
    let result = pick_version_for_add(&packument, "foo", "1.1.0", Some(&gate)).unwrap();
    assert_eq!(result.version, "1.1.0");
}

#[test]
fn pick_version_for_add_strict_refuses_gated_pick() {
    let packument = make_timed_packument("foo", &["1.0.0"], &["1.1.0"], "1.1.0");
    let gate = mra(1440, true, &[]);
    assert!(matches!(
        pick_version_for_add(&packument, "foo", "1.1.0", Some(&gate)),
        PickResult::AgeGated(AgeGateCause::TooNew)
    ));
}

#[test]
fn pick_version_for_add_exclude_exempts_registry_name() {
    let packument = make_timed_packument("foo", &["1.0.0"], &["1.1.0"], "1.1.0");
    let gate = mra(1440, false, &["foo"]);
    let result = pick_version_for_add(&packument, "foo", "*", Some(&gate)).unwrap();
    assert_eq!(result.version, "1.1.0");
}

#[test]
fn pick_version_for_add_without_gate_keeps_latest_preference() {
    let packument = make_timed_packument("foo", &["1.0.0"], &["1.1.0"], "1.1.0");
    let result = pick_version_for_add(&packument, "foo", "*", None).unwrap();
    assert_eq!(result.version, "1.1.0");
}

#[test]
fn pick_version_for_add_steers_a_gated_latest_range() {
    // `latest` passed verbatim under an active gate must not resolve to the
    // fresh publish.
    let packument = make_timed_packument("foo", &["1.0.0"], &["1.1.0"], "1.1.0");
    let gate = mra(1440, false, &[]);
    let result = pick_version_for_add(&packument, "foo", "latest", Some(&gate)).unwrap();
    assert_eq!(result.version, "1.0.0");
}

/// Every test below shares one wall-clock-free cutoff: `make_timed_packument`
/// dates mature versions 2020 and fresh ones 2099, so this sits between them.
const GATE_CUTOFF: &str = "2050-01-01T00:00:00.000Z";

/// `pick_version` under an active release-age cutoff with the defaults the
/// age-gate cases share: no lockfile pin, highest-first, no exemptions, and no
/// time-based wall.
fn pick_gated<'a>(packument: &'a Packument, range: &str, strict: bool) -> PickResult<'a> {
    pick_version(
        packument,
        range,
        None,
        false,
        Some(GATE_CUTOFF),
        None,
        strict,
        |_, _| false,
    )
}

/// As in pnpm, both where the limit leaves something and as its last resort.
#[test]
fn a_preferred_version_comes_before_any_other() {
    let pick = |old: &[&str], fresh: &[&str], preferred: &[&str]| {
        let packument = make_timed_packument("foo", old, fresh, "1.2.0");
        let cutoff = Some(GATE_CUTOFF);
        let rule = UndatedVersions::Refused;
        let exempt = |_: &str, _: Option<&node_semver::Version>| false;
        semver_util::pick_version(
            &packument, "^1.0.0", preferred, false, cutoff, None, false, rule, exempt,
        )
        .unwrap()
        .version
        .clone()
    };
    let (old, fresh) = (&["1.0.0", "1.1.0"], &["1.2.0"]);
    assert_eq!(pick(old, fresh, &[]), "1.1.0");
    assert_eq!(pick(old, fresh, &["1.2.0"]), "1.1.0");
    assert_eq!(pick(old, fresh, &["1.2.0", "1.0.0"]), "1.0.0");
    let fresh = &["1.0.0", "1.1.0", "1.2.0"];
    assert_eq!(pick(&[], fresh, &[]), "1.0.0");
    assert_eq!(pick(&[], fresh, &["2.0.0", "1.1.0"]), "1.1.0");
}

/// The reported case (#681): `nubx <tool>` synthesizes a `latest` range, and a
/// blocked `dist-tags.latest` used to narrow to a one-version range with no
/// older candidate left — so strict mode failed outright with a mature release
/// sitting right below the tag.
#[test]
fn pick_version_gated_latest_falls_back_to_newest_mature() {
    let packument = make_timed_packument("skills", &["1.5.20", "1.5.21"], &["1.5.22"], "1.5.22");
    assert_eq!(
        pick_gated(&packument, "latest", true).unwrap().version,
        "1.5.21"
    );
}

/// The same narrowing broke lenient mode in the opposite direction: the
/// blocked publish was the only version in range, so the lowest-satisfying
/// fallback re-picked it and the gate was bypassed rather than enforced.
#[test]
fn pick_version_gated_latest_lenient_no_longer_readmits_the_blocked_publish() {
    let packument = make_timed_packument("foo", &["1.0.0"], &["1.1.0"], "1.1.0");
    assert_eq!(
        pick_gated(&packument, "latest", false).unwrap().version,
        "1.0.0"
    );
}

/// A `latest` that CLEARS the cutoff keeps the exact-pin narrowing, so a
/// lockfile entry far below the tag cannot satisfy the range and freeze the
/// dependency there.
#[test]
fn pick_version_mature_latest_keeps_the_exact_tag_pin() {
    let packument = make_timed_packument("foo", &["1.0.0", "1.5.0"], &[], "1.5.0");
    let result = pick_version(
        &packument,
        "latest",
        Some("1.0.0"),
        false,
        Some(GATE_CUTOFF),
        None,
        true,
        |_, _| false,
    );
    assert_eq!(result.unwrap().version, "1.5.0");
}

/// What a tag stands for while the version it names is too new. Measured on npm 11.20,
/// pnpm 10.34, 11.29 and 12.30, Bun 1.4 and Yarn 4.19, whose `next` has no limit.
#[test]
fn a_tag_that_is_too_new_stands_for_what_the_package_manager_takes() {
    use aube_util::TagStandIn::{Bun, Npm, Pnpm, Pnpm10, Yarn};
    let none = "";
    // The old versions, the new one that the tag names, and what stands for it. For
    // `next`, `latest` is 1.1.0.
    let table: [(&str, &[&str], &str, [&str; 5]); 13] = [
        (
            "next",
            &["1.0.0", "1.1.0", "2.0.0-beta.1"],
            "2.0.0-beta.2",
            [
                "2.0.0-beta.1",
                "2.0.0-beta.1",
                "1.1.0",
                "2.0.0-beta.1",
                "2.0.0-beta.1",
            ],
        ),
        (
            "next",
            &["1.0.0", "1.1.0"],
            "2.0.0-beta.1",
            [none, none, "1.1.0", none, none],
        ),
        (
            "next",
            &["1.0.0", "1.1.0", "2.0.0-beta.1"],
            "2.0.0",
            ["2.0.0-beta.1", none, "1.1.0", "1.1.0", none],
        ),
        ("next", &["1.0.0", "1.1.0"], "1.2.0", ["1.1.0"; 5]),
        (
            "next",
            &["1.0.0", "1.1.0", "1.5.0"],
            "2.0.0",
            [none, none, "1.1.0", "1.5.0", none],
        ),
        (
            "next",
            &["1.1.0", "2.0.0-alpha.9"],
            "2.0.0-beta.1",
            [
                "2.0.0-alpha.9",
                "2.0.0-alpha.9",
                "1.1.0",
                none,
                "2.0.0-alpha.9",
            ],
        ),
        (
            "next",
            &["1.1.0", "1.9.0-beta.1"],
            "2.0.0-beta.1",
            [none, none, "1.1.0", "1.9.0-beta.1", none],
        ),
        ("latest", &["1.0.0", "1.1.0"], "1.2.0", ["1.1.0"; 5]),
        (
            "latest",
            &["1.1.0", "2.0.0-beta.1"],
            "2.0.0-beta.2",
            ["2.0.0-beta.1"; 5],
        ),
        (
            "latest",
            &["1.1.0"],
            "2.0.0-beta.1",
            [none, none, "1.1.0", none, "1.1.0"],
        ),
        (
            "latest",
            &["1.1.0", "2.0.0-beta.1"],
            "2.0.0",
            ["2.0.0-beta.1", "1.1.0", "1.1.0", "1.1.0", "1.1.0"],
        ),
        // Moved back from 2.0.0, which pnpm 10 takes.
        (
            "latest",
            &["1.0.0", "1.1.0", "2.0.0"],
            "1.1.1",
            ["1.1.0"; 5],
        ),
        ("latest", &[], "1.0.0", [none; 5]),
    ];
    let stands_for = |rule, packument: &Packument, tag: &str| {
        let clears = |version: &str, _: &_| packument.time[version].as_str() < GATE_CUTOFF;
        crate::semver_util::tag_stand_in(rule, packument, tag, &packument.dist_tags[tag], clears)
            .map_or(String::new(), |meta| meta.version.clone())
    };
    for (tag, old, named, expected) in table {
        let mut packument = make_timed_packument("foo", old, &[named], "1.1.0");
        packument
            .dist_tags
            .insert(tag.to_string(), named.to_string());
        let found = [Pnpm, Pnpm10, Npm, Bun, Yarn].map(|rule| stands_for(rule, &packument, tag));
        assert_eq!(
            found, expected,
            "{tag} names {named}, {old:?} are old (pnpm, pnpm 10, npm, Bun, Yarn)"
        );
    }
    let mut packument = make_timed_packument("foo", &["1.0.0", "1.1.0"], &["1.2.0"], "1.2.0");
    packument.versions.get_mut("1.1.0").unwrap().deprecated = Some("old".to_string());
    for rule in [Pnpm, Pnpm10, Npm, Bun, Yarn] {
        assert_eq!(
            stands_for(rule, &packument, "latest"),
            "1.0.0",
            "1.1.0 is deprecated, {rule:?}"
        );
    }
}

/// The mode that takes the lowest version of a range takes the same version for a tag.
#[test]
fn a_tag_that_is_too_new_stands_for_the_same_version_in_lowest_first_mode() {
    let packument = make_timed_packument("foo", &["1.0.0", "1.5.0"], &["2.0.0"], "2.0.0");
    let result = pick_version(
        &packument,
        "latest",
        None,
        true,
        Some(GATE_CUTOFF),
        None,
        true,
        |_, _| false,
    );
    assert_eq!(result.unwrap().version, "1.5.0");
}

/// The gate still refuses when the fallback finds nothing: a package whose
/// every release is inside the window has no mature version to offer.
#[test]
fn pick_version_gated_latest_still_refuses_when_nothing_is_mature() {
    let packument = make_timed_packument("foo", &[], &["1.0.0", "1.1.0"], "1.1.0");
    assert!(matches!(
        pick_gated(&packument, "latest", true),
        PickResult::AgeGated(AgeGateCause::TooNew)
    ));
}

#[test]
fn pick_version_for_add_gated_latest_survives_missing_dist_tag() {
    let mut packument = make_timed_packument("foo", &["1.0.0"], &["1.1.0"], "1.1.0");
    packument.dist_tags.remove("latest");
    let gate = mra(1440, false, &[]);
    let result = pick_version_for_add(&packument, "foo", "latest", Some(&gate)).unwrap();
    assert_eq!(result.version, "1.0.0");
}

/// The fallback and its notice, through a real resolve rather than a direct
/// `pick_version` call — the half of #681 the unit tests above cannot reach.
///
/// Covers the driver's four-clause record condition, which is the piece that
/// fails silently: keyed on the wrong field it records nothing, and a sink that
/// never fires is indistinguishable from one that works until someone runs the
/// command by hand. (It was keyed on `age_gate_cutoff` at first, which is
/// deliberately `None` in strict mode — nub's posture — so the notice never
/// appeared.)
///
/// The sink is process-global, so the assertion filters to this fixture's own
/// name: another test recording concurrently must not turn this red. Nothing
/// else in this crate arms or drains it.
#[tokio::test]
async fn resolve_records_a_gate_steered_latest_downgrade() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    const NAME: &str = "gate-downgrade-fixture";
    let packument = make_timed_packument(NAME, &["1.0.0"], &["1.1.0"], "1.1.0");
    let body = serde_json::to_vec(&packument).unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let registry = format!("http://{}/", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                break;
            };
            let body = body.clone();
            tokio::spawn(async move {
                let mut buf = [0_u8; 2048];
                let _ = socket.read(&mut buf).await;
                let response = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                    body.len()
                );
                let _ = socket.write_all(response.as_bytes()).await;
                let _ = socket.write_all(&body).await;
            });
        }
    });

    let base = std::env::temp_dir().join(format!(
        "aube-resolver-gate-downgrade-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let cache_dir = base.join("packuments");
    let full_cache_dir = base.join("packuments-full");
    std::fs::create_dir_all(&cache_dir).unwrap();
    std::fs::create_dir_all(&full_cache_dir).unwrap();

    let client = Arc::new(aube_registry::client::RegistryClient::new(&registry));
    // Strict is nub's pin, and the posture that used to make this a hard
    // ERR_AUBE_NO_MATURE_MATCHING_VERSION instead of a fallback.
    let mut resolver = Resolver::new(client)
        .with_packument_cache(cache_dir)
        .with_packument_full_cache(full_cache_dir)
        .with_minimum_release_age(Some(MinimumReleaseAge {
            limit: AgeLimit::Minutes(60),
            strict: true,
            ..Default::default()
        }));
    let mut manifest = PackageJson::default();
    manifest
        .dependencies
        .insert(NAME.to_string(), "latest".to_string());

    aube_util::arm_age_gate_downgrade_collection();
    let resolved = resolver.resolve(&manifest, None).await;
    let downgrades = aube_util::take_age_gate_downgrades();
    server.abort();
    let _ = std::fs::remove_dir_all(base);

    let graph = resolved.unwrap_or_else(|e| {
        panic!("a blocked `latest` with a mature release below it must resolve, got: {e}")
    });
    assert!(
        graph_has_package(&graph, NAME, "1.0.0"),
        "resolve must fall back to the mature 1.0.0, not the gated `latest` 1.1.0"
    );

    let ours: Vec<_> = downgrades.iter().filter(|d| d.name == NAME).collect();
    assert_eq!(
        ours.len(),
        1,
        "exactly one downgrade should be recorded for {NAME}; got {downgrades:?}"
    );
    assert_eq!(
        (ours[0].picked.as_str(), ours[0].blocked.as_str()),
        ("1.0.0", "1.1.0")
    );
}

fn assert_protocol_hijack_blocked(spec: &str) {
    let mut packument = make_packument("@victim/utils", &["1.0.0"], "1.0.0");
    packument
        .dist_tags
        .insert(spec.to_string(), "1.0.0".to_string());
    let result = pick_version(&packument, spec, None, false, None, None, false, |_, _| {
        false
    });
    assert!(
        matches!(result, super::semver_util::PickResult::NoMatch),
        "protocol-prefixed range {spec:?} reached dist-tag fallback",
    );
}

#[test]
fn cve_audit_protocol_dist_tag_hijack_blocked() {
    assert_protocol_hijack_blocked("workspace:*");
    assert_protocol_hijack_blocked("catalog:");
    assert_protocol_hijack_blocked("npm:other-pkg@1.0.0");
    assert_protocol_hijack_blocked("Workspace:*");
    assert_protocol_hijack_blocked("GIT+FILE:/local");
}

// The enumerated-prefix guard above only blocks the ~18 known
// protocols. An attacker can pick a scheme aube never enumerated —
// `evil:steal`, `patch:foo`, `tarball:x` — register a dist-tag of that
// literal name on a package they control, and aube would resolve the
// colon-scheme spec straight to it (dependency-confusion: npm forbids
// colons in dist-tag names, but the registry does not enforce that).
// npm rejects with EUNSUPPORTEDPROTOCOL, pnpm with
// ERR_PNPM_SPEC_NOT_SUPPORTED_BY_ANY_RESOLVER, bun rejects too — none
// resolve a colon-scheme spec to a dist-tag. Any URL-scheme-shaped
// prefix must be blocked, not just the enumerated allowlist.
#[test]
fn cve_audit_unenumerated_scheme_dist_tag_hijack_blocked() {
    assert_protocol_hijack_blocked("evil:steal");
    assert_protocol_hijack_blocked("patch:foo");
    assert_protocol_hijack_blocked("tarball:x");
    assert_protocol_hijack_blocked("x+y.z-1:payload");
}

// The guard must reject scheme-shaped specs WITHOUT swallowing
// legitimate colon-less dist-tags. A real custom tag (`nightly`) still
// resolves through the dist-tag fallback, and so does the `latest`
// special case — npm forbids colons in tag names, so a colon-less name
// is unambiguously a tag, never a protocol selector.
#[test]
fn colonless_dist_tag_still_resolves_after_scheme_guard() {
    let mut packument = make_packument("foo", &["1.0.0", "2.0.0"], "2.0.0");
    packument
        .dist_tags
        .insert("nightly".to_string(), "1.0.0".to_string());
    let result = pick_version(
        &packument,
        "nightly",
        None,
        false,
        None,
        None,
        false,
        |_, _| false,
    )
    .unwrap();
    assert_eq!(result.version, "1.0.0");

    let result = pick_version(
        &packument,
        "latest",
        None,
        false,
        None,
        None,
        false,
        |_, _| false,
    )
    .unwrap();
    assert_eq!(result.version, "2.0.0");
}

// pnpm-parity: a non-peer-declaring package between an importer and a
// peer-declaring descendant must carry the descendant's
// `(peer@version)` suffix on its own dep_path, AND on the importer
// row's `version:` field. Mirrors the assertion at
// `pnpm/test/monorepo/dedupePeers.test.ts:191`.
#[test]
fn peer_suffix_propagates_through_non_peer_intermediary() {
    // parent (no peers) -> leaf (peers on `peer-a`).
    let parent = mk_locked("parent", "1.0.0", &[("leaf", "1.0.0")], &[]);
    let leaf = mk_locked("leaf", "1.0.0", &[("peer-a", "1.0.0")], &[("peer-a", "^1")]);
    let peer_a = mk_locked("peer-a", "1.0.0", &[], &[]);

    let mut packages = BTreeMap::new();
    packages.insert("parent@1.0.0".to_string(), parent);
    packages.insert("leaf@1.0.0".to_string(), leaf);
    packages.insert("peer-a@1.0.0".to_string(), peer_a);

    let mut importers = BTreeMap::new();
    importers.insert(
        ".".to_string(),
        vec![DirectDep {
            name: "parent".to_string(),
            dep_path: "parent@1.0.0".to_string(),
            dep_type: DepType::Production,
            specifier: Some("^1".to_string()),
        }],
    );

    let graph = LockfileGraph {
        importers,
        packages,
        ..Default::default()
    };
    let out = apply_peer_contexts(graph, &PeerContextOptions::default());

    let parent_key = "parent@1.0.0(peer-a@1.0.0)";
    assert!(
        out.packages.contains_key(parent_key),
        "parent's snapshot key must propagate the descendant peer suffix; got {:?}",
        out.packages.keys().collect::<Vec<_>>()
    );
    let leaf_key = "leaf@1.0.0(peer-a@1.0.0)";
    assert!(
        out.packages.contains_key(leaf_key),
        "leaf keeps its self-peer suffix; got {:?}",
        out.packages.keys().collect::<Vec<_>>()
    );
    let importer_dep_path = &out.importers["."][0].dep_path;
    assert_eq!(
        importer_dep_path, parent_key,
        "importer DirectDep.dep_path tracks the propagated parent key"
    );
}

// pnpm-parity regression: a package that DECLARES its own peer must
// STILL absorb a *descendant* peer it does not declare. pnpm's
// `resolvePeersOfNode` unions children's resolved peers
// (`unknownResolvedPeersOfChildren`) with the package's own resolved
// peers (`allResolvedPeers`) — there is no "has own peers ⇒ stop
// propagating" branch. The previous aube code early-returned on
// `has_own_peers`, dropping the descendant peer and producing a
// snapshot key that diverged from pnpm's (→ `node_modules/.pnpm` path
// mismatch → lockfile churn). This guards that the descendant peer
// bubbles into a peer-declarer's key alongside its own.
#[test]
fn peer_suffix_propagation_unions_descendant_peer_onto_peer_declarer() {
    // mid declares its OWN peer (own-peer) and depends on leaf.
    // leaf declares a DIFFERENT peer (desc-peer) that mid does not
    // declare. After resolution mid's key must carry BOTH suffixes.
    let mut mid = mk_locked(
        "mid",
        "1.0.0",
        &[("own-peer", "1.0.0"), ("leaf", "1.0.0")],
        &[("own-peer", "^1")],
    );
    mid.dep_path = "mid@1.0.0".to_string();
    let leaf = mk_locked(
        "leaf",
        "1.0.0",
        &[("desc-peer", "1.0.0")],
        &[("desc-peer", "^1")],
    );
    let own_peer = mk_locked("own-peer", "1.0.0", &[], &[]);
    let desc_peer = mk_locked("desc-peer", "1.0.0", &[], &[]);

    let mut packages = BTreeMap::new();
    packages.insert("mid@1.0.0".to_string(), mid);
    packages.insert("leaf@1.0.0".to_string(), leaf);
    packages.insert("own-peer@1.0.0".to_string(), own_peer);
    packages.insert("desc-peer@1.0.0".to_string(), desc_peer);

    let mut importers = BTreeMap::new();
    importers.insert(
        ".".to_string(),
        vec![DirectDep {
            name: "mid".to_string(),
            dep_path: "mid@1.0.0".to_string(),
            dep_type: DepType::Production,
            specifier: Some("^1".to_string()),
        }],
    );

    let graph = LockfileGraph {
        importers,
        packages,
        ..Default::default()
    };
    let out = apply_peer_contexts(graph, &PeerContextOptions::default());

    // mid's key is the UNION of its own resolved peer and the
    // descendant peer bubbled up from leaf — sorted by peer name
    // (`desc-peer` < `own-peer`).
    let mid_key = "mid@1.0.0(desc-peer@1.0.0)(own-peer@1.0.0)";
    assert!(
        out.packages.contains_key(mid_key),
        "peer-declarer must union the descendant peer (desc-peer) with its own (own-peer); got {:?}",
        out.packages.keys().collect::<Vec<_>>()
    );
    // The importer row tracks the unioned key.
    assert_eq!(
        &out.importers["."][0].dep_path, mid_key,
        "importer DirectDep.dep_path tracks the unioned mid key"
    );
    // leaf keeps its own self-peer suffix.
    assert!(
        out.packages.contains_key("leaf@1.0.0(desc-peer@1.0.0)"),
        "leaf keeps its self-peer suffix; got {:?}",
        out.packages.keys().collect::<Vec<_>>()
    );
}

// pnpm-parity (direct-dependency filter): a descendant peer that the
// peer-declaring node ALSO directly depends on must NOT bubble onto the
// node's key — it is resolved locally. pnpm's `resolvePeersOfChildren`
// builds the bubbling set (`unknownResolvedPeersOfChildren`) by keeping
// only child-resolved peers whose alias is NOT a direct child of the
// node (`if (!children[alias])`,
// `installing/deps-resolver/src/resolvePeers.ts`). Without this filter
// aube over-unions: it would emit `mid@1.0.0(desc-peer@…)(own-peer@…)`
// where pnpm emits `mid@1.0.0(own-peer@…)`. This is the peer-declarer
// shape of the over-union bug.
#[test]
fn peer_suffix_propagation_suppresses_direct_dep_peer_on_peer_declarer() {
    // mid declares its OWN peer (own-peer) and directly depends on BOTH
    // leaf and desc-peer. leaf declares desc-peer as a peer — but since
    // mid directly depends on desc-peer, that peer is resolved locally
    // and must NOT bubble onto mid's key. mid's key carries only its
    // own resolved peer.
    let mut mid = mk_locked(
        "mid",
        "1.0.0",
        &[
            ("own-peer", "1.0.0"),
            ("leaf", "1.0.0"),
            ("desc-peer", "1.0.0"),
        ],
        &[("own-peer", "^1")],
    );
    mid.dep_path = "mid@1.0.0".to_string();
    let leaf = mk_locked(
        "leaf",
        "1.0.0",
        &[("desc-peer", "1.0.0")],
        &[("desc-peer", "^1")],
    );
    let own_peer = mk_locked("own-peer", "1.0.0", &[], &[]);
    let desc_peer = mk_locked("desc-peer", "1.0.0", &[], &[]);

    let mut packages = BTreeMap::new();
    packages.insert("mid@1.0.0".to_string(), mid);
    packages.insert("leaf@1.0.0".to_string(), leaf);
    packages.insert("own-peer@1.0.0".to_string(), own_peer);
    packages.insert("desc-peer@1.0.0".to_string(), desc_peer);

    let mut importers = BTreeMap::new();
    importers.insert(
        ".".to_string(),
        vec![DirectDep {
            name: "mid".to_string(),
            dep_path: "mid@1.0.0".to_string(),
            dep_type: DepType::Production,
            specifier: Some("^1".to_string()),
        }],
    );

    let graph = LockfileGraph {
        importers,
        packages,
        ..Default::default()
    };
    let out = apply_peer_contexts(graph, &PeerContextOptions::default());

    // mid carries ONLY its own resolved peer — desc-peer is suppressed
    // because mid directly depends on it.
    let mid_key = "mid@1.0.0(own-peer@1.0.0)";
    assert!(
        out.packages.contains_key(mid_key),
        "peer-declarer must NOT absorb a descendant peer it directly depends on; got {:?}",
        out.packages.keys().collect::<Vec<_>>()
    );
    assert!(
        !out.packages
            .contains_key("mid@1.0.0(desc-peer@1.0.0)(own-peer@1.0.0)"),
        "desc-peer is mid's direct dep → must not over-union onto mid's key"
    );
    assert_eq!(
        &out.importers["."][0].dep_path, mid_key,
        "importer DirectDep.dep_path tracks mid's own-peer-only key"
    );
}

// pnpm-parity (direct-dependency filter, peer-less shape): a peer-less
// intermediary that directly depends on a peer its child resolves must
// NOT carry that peer on its own key. mid → {leaf, shared}, leaf peers
// on shared. Because mid directly depends on shared, pnpm resolves it
// locally (`if (!children[alias])` drops it from the bubbling set) and
// mid's key stays bare `mid@1.0.0`. This is the peer-less shape of the
// over-union bug — pre-existing before the Q2 patch, same root cause.
#[test]
fn peer_suffix_propagation_suppresses_direct_dep_peer_on_peer_less_intermediary() {
    // mid (no own peers) depends on leaf AND shared. leaf peers on
    // shared. shared is mid's direct child → resolved locally → does
    // not bubble onto mid.
    let mut mid = mk_locked(
        "mid",
        "1.0.0",
        &[("leaf", "1.0.0"), ("shared", "1.0.0")],
        &[],
    );
    mid.dep_path = "mid@1.0.0".to_string();
    let leaf = mk_locked("leaf", "1.0.0", &[("shared", "1.0.0")], &[("shared", "^1")]);
    let shared = mk_locked("shared", "1.0.0", &[], &[]);

    let mut packages = BTreeMap::new();
    packages.insert("mid@1.0.0".to_string(), mid);
    packages.insert("leaf@1.0.0".to_string(), leaf);
    packages.insert("shared@1.0.0".to_string(), shared);

    let mut importers = BTreeMap::new();
    importers.insert(
        ".".to_string(),
        vec![DirectDep {
            name: "mid".to_string(),
            dep_path: "mid@1.0.0".to_string(),
            dep_type: DepType::Production,
            specifier: Some("^1".to_string()),
        }],
    );

    let graph = LockfileGraph {
        importers,
        packages,
        ..Default::default()
    };
    let out = apply_peer_contexts(graph, &PeerContextOptions::default());

    // mid stays bare — shared is its own direct dep, not a bubbled peer.
    assert!(
        out.packages.contains_key("mid@1.0.0"),
        "peer-less intermediary that directly depends on the peer keeps a bare key; got {:?}",
        out.packages.keys().collect::<Vec<_>>()
    );
    assert!(
        !out.packages.contains_key("mid@1.0.0(shared@1.0.0)"),
        "shared is mid's direct dep → must not over-union onto mid's key"
    );
    // leaf still carries its own resolved peer suffix.
    assert!(
        out.packages.contains_key("leaf@1.0.0(shared@1.0.0)"),
        "leaf keeps its self-peer suffix; got {:?}",
        out.packages.keys().collect::<Vec<_>>()
    );
    assert_eq!(
        &out.importers["."][0].dep_path, "mid@1.0.0",
        "importer DirectDep.dep_path tracks mid's bare key"
    );
}

// Mutual peer cycle (a -> peer b, b -> peer a). The propagation post-
// pass must NOT lift `(a@…)` onto a's own dep_path — a node listing
// itself as a peer is not valid pnpm shape. The cycle break suppresses
// the package's own canonical name from cumulative additions.
#[test]
fn peer_suffix_propagation_skips_self_in_mutual_cycle() {
    let a = mk_locked("a", "1.0.0", &[("b", "1.0.0")], &[("b", "^1")]);
    let b = mk_locked("b", "1.0.0", &[("a", "1.0.0")], &[("a", "^1")]);

    let mut packages = BTreeMap::new();
    packages.insert("a@1.0.0".to_string(), a);
    packages.insert("b@1.0.0".to_string(), b);

    let mut importers = BTreeMap::new();
    importers.insert(
        ".".to_string(),
        vec![DirectDep {
            name: "a".to_string(),
            dep_path: "a@1.0.0".to_string(),
            dep_type: DepType::Production,
            specifier: Some("^1".to_string()),
        }],
    );

    let graph = LockfileGraph {
        importers,
        packages,
        ..Default::default()
    };
    let out = apply_peer_contexts(graph, &PeerContextOptions::default());

    // No `(a@…)` self-reference on a, no `(b@…)` self-reference on b.
    assert!(
        out.packages.contains_key("a@1.0.0(b@1.0.0)"),
        "a keeps its existing (b@…) suffix only; got {:?}",
        out.packages.keys().collect::<Vec<_>>()
    );
    assert!(
        !out.packages.contains_key("a@1.0.0(a@1.0.0)(b@1.0.0)"),
        "propagation must NOT lift a's name back onto itself"
    );
    assert!(
        out.packages.contains_key("b@1.0.0(a@1.0.0)"),
        "b keeps its existing (a@…) suffix only"
    );
    assert!(
        !out.packages.contains_key("b@1.0.0(a@1.0.0)(b@1.0.0)"),
        "propagation must NOT lift b's name back onto itself"
    );
}

// Nested self-suffix: `consumer` peers on `helper`, whose own peer
// `core` resolves where `helper` is installed. `core` reaches
// consumer's key only inside helper's segment, since a peer's peers
// never bubble up through the peer edge.
#[test]
fn peer_suffix_propagation_dedupes_nested_self_segments() {
    // consumer peers on helper. helper peers on core. consumer's
    // suffix nests as `(helper@1(core@1))`; we must NOT add a flat
    // `(core@1)` from the descendant scan.
    let mut consumer = mk_locked("consumer", "1.0.0", &[], &[("helper", "^1")]);
    consumer.dep_path = "consumer@1.0.0".to_string();
    let mut helper = mk_locked("helper", "1.0.0", &[("core", "1.0.0")], &[("core", "^1")]);
    helper.dep_path = "helper@1.0.0(core@1.0.0)".to_string();
    let mut core = mk_locked("core", "1.0.0", &[], &[]);
    core.dep_path = "core@1.0.0".to_string();

    let mut packages = BTreeMap::new();
    packages.insert("consumer@1.0.0".to_string(), consumer);
    packages.insert("helper@1.0.0(core@1.0.0)".to_string(), helper);
    packages.insert("core@1.0.0".to_string(), core);

    let mut importers = BTreeMap::new();
    importers.insert(
        ".".to_string(),
        vec![DirectDep {
            name: "consumer".to_string(),
            dep_path: "consumer@1.0.0".to_string(),
            dep_type: DepType::Production,
            specifier: Some("^1".to_string()),
        }],
    );

    let graph = LockfileGraph {
        importers,
        packages,
        ..Default::default()
    };
    let out = apply_peer_contexts(graph, &PeerContextOptions::default());

    // Consumer's nested self-suffix is preserved exactly — no flat
    // `(core@1.0.0)` is appended.
    assert!(
        out.packages
            .contains_key("consumer@1.0.0(helper@1.0.0(core@1.0.0))"),
        "consumer's nested self-suffix is preserved; got {:?}",
        out.packages.keys().collect::<Vec<_>>()
    );
    assert!(
        !out.packages
            .contains_key("consumer@1.0.0(core@1.0.0)(helper@1.0.0(core@1.0.0))"),
        "propagation must not double-emit a peer name already covered transitively in the self suffix"
    );
}

fn root_graph(packages: Vec<LockedPackage>, roots: &[(&str, &str)]) -> LockfileGraph {
    LockfileGraph {
        importers: BTreeMap::from([(
            ".".to_string(),
            roots
                .iter()
                .map(|(name, version)| DirectDep {
                    name: (*name).to_string(),
                    dep_path: format!("{name}@{version}"),
                    dep_type: DepType::Production,
                    specifier: Some((*version).to_string()),
                })
                .collect(),
        )]),
        packages: packages
            .into_iter()
            .map(|p| (p.dep_path.clone(), p))
            .collect(),
        ..Default::default()
    }
}

// pnpm writes `d(@react-router/node@8.5.0(…)(typescript@5.9.3))(typescript@5.9.3)`:
// a peer one of d's own dependencies resolves is listed on d's key even
// when it also sits nested inside one of d's peer segments.
#[test]
fn a_descendant_peer_is_listed_beside_the_same_peer_nested_in_a_segment() {
    let d = mk_locked(
        "d",
        "1.0.0",
        &[("twoslash", "1.0.0")],
        &[("router-node", "^1")],
    );
    let twoslash = mk_locked("twoslash", "1.0.0", &[], &[("ts", "^1")]);
    let router_node = mk_locked("router-node", "1.0.0", &[], &[("ts", "^1")]);
    let ts = mk_locked("ts", "1.0.0", &[], &[]);
    let graph = root_graph(
        vec![d, twoslash, router_node, ts],
        &[("d", "1.0.0"), ("router-node", "1.0.0"), ("ts", "1.0.0")],
    );
    let out = apply_peer_contexts(graph, &PeerContextOptions::default());
    assert!(
        out.packages
            .contains_key("d@1.0.0(router-node@1.0.0(ts@1.0.0))(ts@1.0.0)"),
        "got {:?}",
        out.packages.keys().collect::<Vec<_>>()
    );
}

// pnpm writes `@storybook/csf-plugin@9.1.21(storybook@9.1.21(@testing-library/dom@…)(vite@…))`:
// a peer's segment carries the peers that reach the peer through its own
// dependencies, and those peers stay nested rather than listed again.
#[test]
fn a_peer_segment_carries_the_peers_its_dependencies_resolve() {
    let plugin = mk_locked("plugin", "1.0.0", &[], &[("host", "^1")]);
    let host = mk_locked("host", "1.0.0", &[("child", "1.0.0")], &[]);
    let child = mk_locked("child", "1.0.0", &[], &[("dom", "^1")]);
    let dom = mk_locked("dom", "1.0.0", &[], &[]);
    let graph = root_graph(
        vec![plugin, host, child, dom],
        &[("dom", "1.0.0"), ("host", "1.0.0"), ("plugin", "1.0.0")],
    );
    let out = apply_peer_contexts(graph, &PeerContextOptions::default());
    assert!(
        out.packages.contains_key("host@1.0.0(dom@1.0.0)")
            && out
                .packages
                .contains_key("plugin@1.0.0(host@1.0.0(dom@1.0.0))"),
        "got {:?}",
        out.packages.keys().collect::<Vec<_>>()
    );
    let plugin = &out.packages["plugin@1.0.0(host@1.0.0(dom@1.0.0))"];
    assert_eq!(
        plugin.dependencies.get("host").map(String::as_str),
        Some("1.0.0(dom@1.0.0)")
    );
}

// Peers that reach each other only through ordinary dependencies form a cycle:
// `a → x`, `x` peers on `b`; `b → y`, `y` peers on `a`. pnpm keeps the provider
// bare inside the cycle, `a@1.0.0(b@1.0.0)`, never `a@1.0.0(b@1.0.0(a@1.0.0))`.
#[test]
fn a_peer_cycle_keeps_its_providers_bare() {
    let a = mk_locked("a", "1.0.0", &[("x", "1.0.0")], &[]);
    let b = mk_locked("b", "1.0.0", &[("y", "1.0.0")], &[]);
    let x = mk_locked("x", "1.0.0", &[], &[("b", "^1")]);
    let y = mk_locked("y", "1.0.0", &[], &[("a", "^1")]);
    let graph = root_graph(vec![a, b, x, y], &[("a", "1.0.0"), ("b", "1.0.0")]);
    let out = apply_peer_contexts(graph, &PeerContextOptions::default());
    assert!(
        out.packages.contains_key("a@1.0.0(b@1.0.0)")
            && out.packages.contains_key("b@1.0.0(a@1.0.0)"),
        "got {:?}",
        out.packages.keys().collect::<Vec<_>>()
    );
}

// `plugin` depends on `utils`, which peers on `resolver`, which peers back on
// `plugin`: the shape of `eslint-plugin-import`, `eslint-module-utils` and
// `eslint-import-resolver-typescript`. pnpm names both cycle members bare in
// every key, `utils`'s included, though `utils` is not on the cycle.
#[test]
fn a_package_on_a_peer_cycle_is_named_bare_from_outside_it_too() {
    let plugin = mk_locked(
        "plugin",
        "1.0.0",
        &[("utils", "1.0.0")],
        &[("eslint", "^1")],
    );
    let utils = mk_locked("utils", "1.0.0", &[], &[("resolver", "^1")]);
    let resolver = mk_locked(
        "resolver",
        "1.0.0",
        &[],
        &[("eslint", "^1"), ("plugin", "^1")],
    );
    let eslint = mk_locked("eslint", "1.0.0", &[], &[]);
    let graph = root_graph(
        vec![plugin, utils, resolver, eslint],
        &[
            ("eslint", "1.0.0"),
            ("plugin", "1.0.0"),
            ("resolver", "1.0.0"),
        ],
    );
    let out = apply_peer_contexts(graph, &PeerContextOptions::default());
    let keys: BTreeSet<&str> = out.packages.keys().map(String::as_str).collect();
    for key in [
        "plugin@1.0.0(eslint@1.0.0)(resolver@1.0.0)",
        "resolver@1.0.0(eslint@1.0.0)(plugin@1.0.0)",
        "utils@1.0.0(resolver@1.0.0)",
    ] {
        assert!(keys.contains(key), "{key} missing from {keys:#?}");
    }
}

// Named bare, `resolver` no longer says which ESLint it peers on, so `utils`
// takes that peer into its own key: each workspace member keeps the `utils` that
// leads to its own ESLint, as pnpm 11.29.0 writes them.
#[test]
fn a_bare_cycle_member_keeps_each_workspace_member_on_its_own_peers() {
    let plugin = mk_locked("plugin", "1.0.0", &[("utils", "1.0.0")], &[("eslint", "*")]);
    let utils = mk_locked("utils", "1.0.0", &[], &[("resolver", "^1")]);
    let resolver = mk_locked(
        "resolver",
        "1.0.0",
        &[],
        &[("eslint", "*"), ("plugin", "^1")],
    );
    let member = |eslint: &str| -> Vec<DirectDep> {
        [
            ("eslint", eslint),
            ("plugin", "1.0.0"),
            ("resolver", "1.0.0"),
        ]
        .iter()
        .map(|(name, version)| DirectDep {
            name: (*name).to_string(),
            dep_path: format!("{name}@{version}"),
            dep_type: DepType::Production,
            specifier: Some((*version).to_string()),
        })
        .collect()
    };
    let graph = LockfileGraph {
        importers: BTreeMap::from([
            ("packages/a".to_string(), member("1.0.0")),
            ("packages/b".to_string(), member("2.0.0")),
        ]),
        packages: [
            plugin,
            utils,
            resolver,
            mk_locked("eslint", "1.0.0", &[], &[]),
            mk_locked("eslint", "2.0.0", &[], &[]),
        ]
        .into_iter()
        .map(|p| (p.dep_path.clone(), p))
        .collect(),
        ..Default::default()
    };
    // A project with a lockfile of its own can't see that the other one's peers differ.
    for (dedupe_peers, lockfile_per_project) in
        [(false, false), (true, false), (false, true), (true, true)]
    {
        let options = PeerContextOptions {
            dedupe_peers,
            ..PeerContextOptions::default()
        };
        let out = if lockfile_per_project {
            graph
                .clone()
                .map_projects(|project| apply_peer_contexts(project, &options))
        } else {
            apply_peer_contexts(graph.clone(), &options)
        };
        let edge = |key: &str, name: &str| -> String {
            let pkg = out
                .packages
                .get(key)
                .unwrap_or_else(|| panic!("{key} missing from {:#?}", out.packages.keys()));
            let tail = pkg
                .dependencies
                .get(name)
                .unwrap_or_else(|| panic!("{key} has no {name} edge"));
            format!("{name}@{tail}")
        };
        for (importer, eslint) in [
            ("packages/a", "eslint@1.0.0"),
            ("packages/b", "eslint@2.0.0"),
        ] {
            let plugin = &out.importers[importer]
                .iter()
                .find(|d| d.name == "plugin")
                .unwrap()
                .dep_path;
            let utils = edge(plugin, "utils");
            let resolver = edge(&utils, "resolver");
            assert_eq!(
                edge(&resolver, "eslint"),
                eslint,
                "{importer}: {utils} -> {resolver}"
            );
            if !dedupe_peers && !lockfile_per_project {
                assert!(utils.contains(&format!("({eslint})")), "{utils}");
                assert!(utils.contains("(resolver@1.0.0)"), "{utils}");
            }
        }
    }
}

// `plugin` also peers on `resolver` directly, so the first pass already writes
// the two members of the cycle bare in each other's keys. The cycle still counts:
// `utils` names `resolver` bare, and its edge keeps the full key.
#[test]
fn a_direct_peer_cycle_is_named_bare_from_outside_it_too() {
    let plugin = mk_locked(
        "plugin",
        "1.0.0",
        &[("utils", "1.0.0")],
        &[("eslint", "^1"), ("resolver", "^1")],
    );
    let utils = mk_locked("utils", "1.0.0", &[], &[("resolver", "^1")]);
    let resolver = mk_locked(
        "resolver",
        "1.0.0",
        &[],
        &[("eslint", "^1"), ("plugin", "^1")],
    );
    let eslint = mk_locked("eslint", "1.0.0", &[], &[]);
    let graph = root_graph(
        vec![plugin, utils, resolver, eslint],
        &[
            ("eslint", "1.0.0"),
            ("plugin", "1.0.0"),
            ("resolver", "1.0.0"),
        ],
    );
    let out = apply_peer_contexts(graph, &PeerContextOptions::default());
    let utils = out
        .packages
        .get("utils@1.0.0(resolver@1.0.0)")
        .unwrap_or_else(|| panic!("{:#?}", out.packages.keys()));
    let resolver = format!("resolver@{}", utils.dependencies["resolver"]);
    assert!(
        out.packages.contains_key(&resolver),
        "{resolver} missing from {:#?}",
        out.packages.keys()
    );
    assert_ne!(resolver, "resolver@1.0.0", "the edge keeps the full key");
}

// A `portal:` peer shows its manifest version in a suffix, which is also the key
// of a registry copy elsewhere in the workspace. Expanding that segment must not
// look the registry copy up: the local member keeps its own `a` variant, linked
// to the `portal:` copy of `b`.
#[test]
fn a_portal_peer_segment_is_not_expanded_from_a_registry_namesake() {
    let a = mk_locked("a", "1.0.0", &[], &[("b", "^1")]);
    let mut local_b = mk_locked("b", "1.0.0", &[], &[]);
    local_b.dep_path = "b@portal:vendor/b".to_string();
    local_b.local_source = Some(LocalSource::Portal(std::path::PathBuf::from("vendor/b")));
    let mut registry_b = mk_locked("b", "1.0.0", &[("x", "1.0.0")], &[("c", "^1")]);
    registry_b.peer_dependencies_meta.insert(
        "c".to_string(),
        aube_lockfile::PeerDepMeta { optional: true },
    );
    let x = mk_locked("x", "1.0.0", &[("c", "1.0.0")], &[("c", "^1")]);
    let c = mk_locked("c", "1.0.0", &[], &[]);
    let dep = |name: &str, dep_path: &str| DirectDep {
        name: name.to_string(),
        dep_path: dep_path.to_string(),
        dep_type: DepType::Production,
        specifier: None,
    };
    let graph = LockfileGraph {
        importers: BTreeMap::from([
            (
                "local".to_string(),
                vec![dep("a", "a@1.0.0"), dep("b", "b@portal:vendor/b")],
            ),
            (
                "registry".to_string(),
                vec![
                    dep("a", "a@1.0.0"),
                    dep("b", "b@1.0.0"),
                    dep("c", "c@1.0.0"),
                ],
            ),
            ("alone".to_string(), vec![dep("b", "b@1.0.0")]),
        ]),
        packages: [a, local_b, registry_b, x, c]
            .into_iter()
            .map(|p| (p.dep_path.clone(), p))
            .collect(),
        ..Default::default()
    };
    let options = PeerContextOptions {
        dedupe_peer_dependents: false,
        ..PeerContextOptions::default()
    };
    let out = apply_peer_contexts(graph, &options);
    let b_edge_of_a = |importer: &str| {
        let a_path = &out.importers[importer]
            .iter()
            .find(|d| d.name == "a")
            .expect("importer depends on a")
            .dep_path;
        out.packages[a_path].dependencies["b"].clone()
    };
    assert_eq!(
        b_edge_of_a("local"),
        "portal:vendor/b",
        "got {:?}",
        out.packages.keys().collect::<Vec<_>>()
    );
    assert!(
        !b_edge_of_a("registry").starts_with("portal:"),
        "got {:?}",
        out.packages.keys().collect::<Vec<_>>()
    );
}

// pnpm's `createPeerDepGraphHash` sorts whole `name@version(…)` ids, so
// `react-dom@…` comes before `react@…` (`-` sorts before `@`).
#[test]
fn peer_segments_are_ordered_as_pnpm_orders_them() {
    let consumer = mk_locked(
        "consumer",
        "1.0.0",
        &[],
        &[("react", "^1"), ("react-dom", "^1")],
    );
    let react_dom = mk_locked("react-dom", "1.0.0", &[], &[("react", "^1")]);
    let react = mk_locked("react", "1.0.0", &[], &[]);
    let graph = root_graph(
        vec![consumer, react_dom, react],
        &[
            ("consumer", "1.0.0"),
            ("react", "1.0.0"),
            ("react-dom", "1.0.0"),
        ],
    );
    let out = apply_peer_contexts(graph, &PeerContextOptions::default());
    assert!(
        out.packages
            .contains_key("consumer@1.0.0(react-dom@1.0.0(react@1.0.0))(react@1.0.0)"),
        "got {:?}",
        out.packages.keys().collect::<Vec<_>>()
    );
}

// A peer suffix must stop at the package that *supplies* the peer.
// Real-world chain: `xml2json -> node-expat -> node-gyp -> tinyglobby ->
// fdir`, where `fdir` declares an OPTIONAL `picomatch` peer and
// `tinyglobby` lists `picomatch` in its own `dependencies`. pnpm tags
// only `fdir@6.5.0(picomatch@4.0.4)`; every ancestor — including the
// supplier `tinyglobby` — stays bare.
#[test]
fn peer_suffix_stops_at_supplier_of_the_peer() {
    let xml2json = mk_locked("xml2json", "0.12.0", &[("node-expat", "2.4.3")], &[]);
    let node_expat = mk_locked("node-expat", "2.4.3", &[("node-gyp", "12.3.0")], &[]);
    let node_gyp = mk_locked("node-gyp", "12.3.0", &[("tinyglobby", "0.2.17")], &[]);
    // tinyglobby supplies `picomatch` (resolving fdir's optional peer).
    let tinyglobby = mk_locked(
        "tinyglobby",
        "0.2.17",
        &[("fdir", "6.5.0"), ("picomatch", "4.0.4")],
        &[],
    );
    // fdir only *declares* the optional peer — it doesn't supply it.
    let mut fdir = mk_locked("fdir", "6.5.0", &[], &[("picomatch", "^3 || ^4")]);
    fdir.peer_dependencies_meta.insert(
        "picomatch".to_string(),
        aube_lockfile::PeerDepMeta { optional: true },
    );
    let picomatch = mk_locked("picomatch", "4.0.4", &[], &[]);

    let mut packages = BTreeMap::new();
    for p in [xml2json, node_expat, node_gyp, tinyglobby, fdir, picomatch] {
        packages.insert(p.dep_path.clone(), p);
    }

    let mut importers = BTreeMap::new();
    importers.insert(
        ".".to_string(),
        vec![DirectDep {
            name: "xml2json".to_string(),
            dep_path: "xml2json@0.12.0".to_string(),
            dep_type: DepType::Production,
            specifier: Some("^0.12.0".to_string()),
        }],
    );

    let graph = LockfileGraph {
        importers,
        packages,
        ..Default::default()
    };
    let out = apply_peer_contexts(graph, &PeerContextOptions::default());

    let keys: Vec<&String> = out.packages.keys().collect();
    // Only fdir — the peer *declarer* — carries the suffix.
    assert!(
        out.packages.contains_key("fdir@6.5.0(picomatch@4.0.4)"),
        "fdir keeps its own optional-peer suffix; got {keys:?}"
    );
    // The supplier and every ancestor above it stay bare (pnpm parity).
    for bare in [
        "tinyglobby@0.2.17",
        "node-gyp@12.3.0",
        "node-expat@2.4.3",
        "xml2json@0.12.0",
    ] {
        assert!(
            out.packages.contains_key(bare),
            "{bare} must stay bare; got {keys:?}"
        );
    }
    assert!(
        !out.packages
            .contains_key("tinyglobby@0.2.17(picomatch@4.0.4)"),
        "tinyglobby supplies picomatch, so the suffix must stop there; got {keys:?}"
    );
    assert!(
        !out.packages
            .contains_key("xml2json@0.12.0(picomatch@4.0.4)"),
        "xml2json must not inherit a transitive optional peer; got {keys:?}"
    );
}

// A name only in `peer_dependencies_meta` is not a peer to this pass: the
// resolver is what lists a registry package's meta-only name in
// `peer_dependencies`. A graph that never did stays bare down the whole chain,
// even with a distant ancestor carrying the name as a plain dependency.
#[test]
fn meta_only_optional_peer_stays_bare_in_a_graph_without_the_peer() {
    // provider carries debug as a plain (regular) dependency.
    let provider = mk_locked(
        "provider",
        "1.0.0",
        &[("mid_a", "1.0.0"), ("debug", "3.2.7")],
        &[],
    );
    let mid_a = mk_locked("mid_a", "1.0.0", &[("mid_b", "1.0.0")], &[]);
    let mid_b = mk_locked("mid_b", "1.0.0", &[("mid_c", "1.0.0")], &[]);
    let mid_c = mk_locked("mid_c", "1.0.0", &[("axios", "1.0.0")], &[]);
    let axios = mk_locked("axios", "1.0.0", &[("fr", "1.0.0")], &[]);
    // fr = follow-redirects: debug ONLY in meta (optional), NOT in peer_deps.
    let mut fr = mk_locked("fr", "1.0.0", &[], &[]);
    fr.peer_dependencies_meta.insert(
        "debug".to_string(),
        aube_lockfile::PeerDepMeta { optional: true },
    );
    let debug = mk_locked("debug", "3.2.7", &[], &[]);

    let mut packages = BTreeMap::new();
    for p in [provider, mid_a, mid_b, mid_c, axios, fr, debug] {
        packages.insert(p.dep_path.clone(), p);
    }
    let mut importers = BTreeMap::new();
    importers.insert(
        ".".to_string(),
        vec![DirectDep {
            name: "provider".to_string(),
            dep_path: "provider@1.0.0".to_string(),
            dep_type: DepType::Production,
            specifier: Some("^1".to_string()),
        }],
    );
    let graph = LockfileGraph {
        importers,
        packages,
        ..Default::default()
    };
    let out = apply_peer_contexts(graph, &PeerContextOptions::default());
    let mut keys: Vec<&String> = out.packages.keys().collect();
    keys.sort();
    for bare in [
        "provider@1.0.0",
        "mid_a@1.0.0",
        "mid_b@1.0.0",
        "mid_c@1.0.0",
        "axios@1.0.0",
        "fr@1.0.0",
    ] {
        assert!(
            out.packages.contains_key(bare),
            "{bare} must exist as the single bare instance; got {keys:#?}"
        );
    }
    for suffixed in [
        "fr@1.0.0(debug@3.2.7)",
        "axios@1.0.0(debug@3.2.7)",
        "mid_c@1.0.0(debug@3.2.7)",
        "mid_b@1.0.0(debug@3.2.7)",
        "mid_a@1.0.0(debug@3.2.7)",
    ] {
        assert!(
            !out.packages.contains_key(suffixed),
            "{suffixed} must NOT be created from a meta-only optional peer; got {keys:#?}"
        );
    }
}

// pnpm 11 supplies an optional peer that a package names only in
// `peerDependenciesMeta` (debug's `supports-color`) from elsewhere in the graph;
// pnpm 9 and 10 supply only the optional peers `peerDependencies` declares.
#[test]
fn only_pnpm_11_hoists_a_peer_named_only_in_peer_dependencies_meta() {
    let mut debug = mk_locked("debug", "4.4.3", &[], &[("supports-color", "*")]);
    debug.peer_dependencies_meta.insert(
        "supports-color".to_string(),
        aube_lockfile::PeerDepMeta { optional: true },
    );
    debug.meta_only_peers.insert("supports-color".to_string());
    let mut lint = mk_locked("lint", "1.0.0", &[], &[("typescript", "*")]);
    lint.peer_dependencies_meta.insert(
        "typescript".to_string(),
        aube_lockfile::PeerDepMeta { optional: true },
    );
    let packages = vec![
        mk_locked(
            "app",
            "1.0.0",
            &[("debug", "4.4.3"), ("lint", "1.0.0")],
            &[],
        ),
        debug,
        lint,
        mk_locked("color", "1.0.0", &[("supports-color", "7.2.0")], &[]),
        mk_locked("supports-color", "7.2.0", &[], &[]),
        mk_locked("tools", "1.0.0", &[("typescript", "5.9.3")], &[]),
        mk_locked("typescript", "5.9.3", &[], &[]),
    ];
    let keys = |hoisting: PeerHoisting| {
        let options = PeerContextOptions {
            hoisting,
            ..PeerContextOptions::default()
        };
        let graph = root_graph(
            packages.clone(),
            &[("app", "1.0.0"), ("color", "1.0.0"), ("tools", "1.0.0")],
        );
        let graph = hoist_missing_peers(
            graph,
            &mut AutoInstalledPeers::new(),
            &Default::default(),
            None,
            &options,
        );
        let out = apply_peer_contexts(graph, &options);
        out.packages.into_keys().collect::<BTreeSet<_>>()
    };
    let pnpm11 = keys(PeerHoisting::Pnpm11);
    assert!(
        pnpm11.contains("debug@4.4.3(supports-color@7.2.0)"),
        "{pnpm11:#?}"
    );
    let pnpm10 = keys(PeerHoisting::Pnpm10);
    assert!(pnpm10.contains("debug@4.4.3"), "{pnpm10:#?}");
    assert!(
        pnpm10.contains("lint@1.0.0(typescript@5.9.3)"),
        "a declared optional peer is still supplied: {pnpm10:#?}"
    );
}

// npm hoisted `h` from below `x`, and at the top it finds `t@1.1.0`. The graph has it below
// `x` alone, where `t@1.0.0` is nearer.
#[test]
fn what_only_a_place_in_npms_tree_finds_is_kept() {
    let packages = vec![
        mk_locked("x", "1.0.0", &[("h", "1.0.0"), ("t", "1.0.0")], &[]),
        mk_locked("h", "1.0.0", &[("t", "1.1.0")], &[("t", "^1.0.0")]),
        mk_locked("t", "1.0.0", &[], &[]),
        mk_locked("t", "1.1.0", &[], &[]),
        mk_locked("extraneous", "1.0.0", &[], &[]),
    ];
    let mut graph = root_graph(packages, &[("x", "1.0.0")]);
    let nodes = [
        ("x", "x@1.0.0"),
        ("x/node_modules/t", "t@1.0.0"),
        ("h", "h@1.0.0"),
        ("t", "t@1.1.0"),
        ("extraneous", "extraneous@1.0.0"),
    ];
    graph.npm_tree = nodes
        .map(|(at, key)| {
            let node = aube_lockfile::NpmNode::Package(key.to_string());
            (format!("node_modules/{at}"), node)
        })
        .into();
    let out = apply_peer_contexts(graph, &PeerContextOptions::default());
    assert!(graph_has_package(&out, "t", "1.0.0"), "{:#?}", out.packages);
    assert!(graph_has_package(&out, "t", "1.1.0"), "{:#?}", out.packages);
    assert!(!graph_has_package_named(&out, "extraneous"));
}

// Mocha's own debug binds Mocha's supports-color. pnpm 9 and 10 stop there; the
// top-level debug names supports-color only in `peerDependenciesMeta`, so it
// stays bare rather than taking the version its nested copy bound.
#[test]
fn pnpm_10_supplies_no_meta_only_peer_from_another_parent() {
    let meta_only_debug = |version: &str| {
        let mut debug = mk_locked("debug", version, &[], &[("supports-color", "*")]);
        debug.peer_dependencies_meta.insert(
            "supports-color".to_string(),
            aube_lockfile::PeerDepMeta { optional: true },
        );
        debug.meta_only_peers.insert("supports-color".to_string());
        debug
    };
    let packages = vec![
        meta_only_debug("4.4.3"),
        meta_only_debug("4.3.4"),
        mk_locked(
            "mocha",
            "10.2.0",
            &[("debug", "4.3.4"), ("supports-color", "8.1.1")],
            &[],
        ),
        mk_locked("supports-color", "8.1.1", &[], &[]),
    ];
    let keys = |hoisting: PeerHoisting| {
        let options = PeerContextOptions {
            hoisting,
            ..PeerContextOptions::default()
        };
        let graph = root_graph(packages.clone(), &[("debug", "4.4.3"), ("mocha", "10.2.0")]);
        let graph = hoist_missing_peers(
            graph,
            &mut AutoInstalledPeers::new(),
            &Default::default(),
            None,
            &options,
        );
        let out = apply_peer_contexts(graph, &options);
        out.packages.into_keys().collect::<BTreeSet<_>>()
    };
    let pnpm10 = keys(PeerHoisting::Pnpm10);
    assert!(pnpm10.contains("debug@4.4.3"), "{pnpm10:#?}");
    assert!(
        pnpm10.contains("debug@4.3.4(supports-color@8.1.1)"),
        "{pnpm10:#?}"
    );
    let pnpm11 = keys(PeerHoisting::Pnpm11);
    assert!(
        pnpm11.contains("debug@4.4.3(supports-color@8.1.1)"),
        "{pnpm11:#?}"
    );
}

// The root has `core` 2, `plugin` wants a lower one, and the project `a` has a package with
// `plugin` as its optional peer, which only the project `b` has. pnpm doesn't take one that
// the project's versions don't suit, but the release decides whether a peer counts that a
// dependency of the package's own stands in for.
#[test]
fn a_peer_from_elsewhere_has_to_suit_what_the_project_has() {
    let taken = |depends: bool, is_optional: bool, auto_install_peers, candidate_peers| {
        let deps: &[_] = if depends { &[("core", "1.0.0")] } else { &[] };
        let mut plugin = mk_locked("plugin", "1.0.0", deps, &[("core", "<2")]);
        plugin.declared_dependencies = plugin.dependencies.clone();
        plugin.declared_dependencies_known = true;
        let mut host = mk_locked("host", "1.0.0", &[], &[("plugin", "*")]);
        let optional = aube_lockfile::PeerDepMeta { optional: true };
        if is_optional {
            let meta = &mut plugin.peer_dependencies_meta;
            meta.insert("core".to_string(), optional.clone());
        }
        let meta = &mut host.peer_dependencies_meta;
        meta.insert("plugin".to_string(), optional);
        let packages = vec![
            host,
            plugin,
            mk_locked("user", "1.0.0", &[("plugin", "1.0.0")], &[]),
            mk_locked("core", "1.0.0", &[], &[]),
            mk_locked("core", "2.0.0", &[], &[]),
        ];
        let mut graph = root_graph(packages.clone(), &[("core", "2.0.0")]);
        for (project, dep) in [("a", "host"), ("b", "user")] {
            let deps = root_graph(Vec::new(), &[(dep, "1.0.0")]).importers;
            graph
                .importers
                .insert(project.to_string(), deps["."].clone());
        }
        let options = PeerContextOptions {
            auto_install_peers,
            candidate_peers,
            ..PeerContextOptions::default()
        };
        let mut installed = AutoInstalledPeers::new();
        let own = crate::peer_context::take_own_peers(&mut graph, &installed, &options);
        let graph = hoist_missing_peers(graph, &mut installed, &own, None, &options);
        let graph = apply_hoisted_peer_contexts(graph, &installed, None, &options, None);
        let mut deps = graph.importers["a"].iter();
        let host = deps.find(|dep| dep.name == "host").expect("a direct one");
        let host = &graph.packages[&host.dep_path];
        host.dependencies.contains_key("plugin")
    };
    use aube_util::CandidatePeers::{Declared, Needed, Unchecked};
    for (depends, is_optional, auto_install, expected) in [
        (false, true, true, [true, false, false]),
        (true, true, true, [true, true, false]),
        (true, false, true, [true, false, false]),
        (true, false, false, [true, true, false]),
    ] {
        let got = [Unchecked, Needed, Declared]
            .map(|counted| taken(depends, is_optional, auto_install, counted));
        assert_eq!(
            got, expected,
            "with a dependency of its own: {depends}, optional: {is_optional}, \
             peers installed: {auto_install}"
        );
    }
}

// `lib` depends on `core` 1.0 and has it as a peer too, which the project `b` provides above
// it. In `a` the root's 1.2 is there only for the peers of others. What the peer has replaced
// everywhere doesn't come back for being in range.
#[test]
fn a_dependency_that_its_peer_replaced_stays_out_beside_a_version_out_of_range() {
    let optional = aube_lockfile::PeerDepMeta { optional: true };
    let mut form = mk_locked("form", "1.0.0", &[], &[("core", "^1.0.0"), ("tool", "*")]);
    for peer in ["core", "tool"] {
        let meta = &mut form.peer_dependencies_meta;
        meta.insert(peer.to_string(), optional.clone());
    }
    let mut lib = mk_locked("lib", "1.0.0", &[("core", "1.0.0")], &[("core", "~1.0.0")]);
    lib.declared_dependencies = lib.dependencies.clone();
    lib.declared_dependencies_known = true;
    let meta = &mut lib.peer_dependencies_meta;
    meta.insert("core".to_string(), optional);
    let packages = vec![
        form,
        mk_locked("tool", "1.0.0", &[("lib", "1.0.0")], &[("core", ">=1")]),
        lib,
        mk_locked("core", "1.0.0", &[], &[]),
        mk_locked("core", "1.2.0", &[], &[]),
    ];
    let mut graph = root_graph(packages, &[("core", "1.2.0")]);
    let of_b: &[_] = &[("core", "1.0.0"), ("tool", "1.0.0")];
    for (project, deps) in [("a", &[("form", "1.0.0")] as &[_]), ("b", of_b)] {
        let deps = root_graph(Vec::new(), deps).importers["."].clone();
        graph.importers.insert(project.to_string(), deps);
    }
    let options = PeerContextOptions::default();
    let mut installed = AutoInstalledPeers::new();
    let own = crate::peer_context::take_own_peers(&mut graph, &installed, &options);
    let graph = hoist_missing_peers(graph, &mut installed, &own, None, &options);
    let graph = apply_hoisted_peer_contexts(graph, &installed, None, &options, None);
    for (project, expected) in [("a", "core@1.2.0"), ("b", "core@1.0.0")] {
        let mut deps = graph.importers[project].iter();
        let tool = deps
            .find(|dep| dep.name == "tool")
            .expect("hoisted or direct");
        let core = ["lib", "core"]
            .iter()
            .fold(tool.dep_path.clone(), |key, name| {
                let package = &graph.packages[&key];
                let edge = graph.edge_target(name, &package.dependencies[*name]);
                edge.expect("a package of the graph")
            });
        assert_eq!(core, expected, "below {project}");
    }
}

// A lockfile records debug's meta-only `supports-color` as an optional `*` peer,
// the same as a declared one. Adding dependencies and resolving again must not
// turn it into a peer pnpm 9 and 10 supply from chalk's copy, and reading debug's
// packument for that must leave the rest of the lockfile alone: the alias `wrap`
// depends on, and debug's locked `ms`, which the new direct `ms` also satisfies.
#[tokio::test]
async fn a_meta_only_peer_read_back_from_a_lockfile_stays_unsupplied_for_pnpm_10() {
    let mut debug = make_packument("debug", &["4.4.3"], "4.4.3");
    let debug_meta = debug.versions.get_mut("4.4.3").unwrap();
    debug_meta.peer_dependencies_meta.insert(
        "supports-color".to_string(),
        aube_registry::PeerDepMeta { optional: true },
    );
    debug_meta
        .dependencies
        .insert("ms".to_string(), "^2.1.0".to_string());
    let mut wrap = make_packument("wrap", &["1.0.0"], "1.0.0");
    wrap.versions
        .get_mut("1.0.0")
        .unwrap()
        .dependencies
        .insert("local-debug".to_string(), "npm:debug@4.4.3".to_string());
    let mut chalk = make_packument("chalk", &["4.1.2"], "4.1.2");
    chalk
        .versions
        .get_mut("4.1.2")
        .unwrap()
        .dependencies
        .insert("supports-color".to_string(), "^7.1.0".to_string());
    let packuments = [
        debug,
        chalk,
        wrap,
        make_packument("ms", &["2.1.2", "2.1.3"], "2.1.3"),
        make_packument("supports-color", &["7.2.0"], "7.2.0"),
        make_packument("picocolors", &["1.1.1"], "1.1.1"),
    ];
    let resolve = |deps: &[(&str, &str)], existing: Option<LockfileGraph>| {
        let client = Arc::new(aube_registry::client::RegistryClient::new(
            "http://127.0.0.1:0",
        ));
        let mut resolver = Resolver::new(client).with_peer_hoisting(PeerHoisting::Pnpm10);
        for packument in &packuments {
            resolver.cache.insert(
                RegistryPackage::configured(packument.name.clone()),
                packument.clone(),
            );
        }
        let mut manifest = PackageJson::default();
        for (dep, range) in deps {
            manifest
                .dependencies
                .insert((*dep).to_string(), (*range).to_string());
        }
        async move {
            resolver
                .resolve(&manifest, existing.as_ref())
                .await
                .expect("resolve failed")
        }
    };

    let first = resolve(&[("debug", "*"), ("chalk", "*"), ("wrap", "*")], None).await;
    assert!(
        first.packages.contains_key("debug@4.4.3"),
        "{:#?}",
        first.packages.keys()
    );
    // What a lockfile read gives back: no record of which peers were meta-only.
    let mut existing = first;
    for pkg in existing.packages.values_mut() {
        pkg.meta_only_peers.clear();
    }

    let second = resolve(
        &[
            ("debug", "*"),
            ("chalk", "*"),
            ("wrap", "*"),
            ("picocolors", "*"),
            ("ms", "2.1.2"),
        ],
        Some(existing),
    )
    .await;
    let debug = second
        .packages
        .get("debug@4.4.3")
        .unwrap_or_else(|| panic!("{:#?}", second.packages.keys()));
    assert_eq!(
        debug.dependencies.get("ms").map(String::as_str),
        Some("2.1.3")
    );
    let alias = second
        .packages
        .get("local-debug@4.4.3")
        .unwrap_or_else(|| panic!("{:#?}", second.packages.keys()));
    assert_eq!(alias.alias_of.as_deref(), Some("debug"));
}

// Reuse reads debug's peers from the manifest a fresh resolve would see: its own
// version, fetched when the cached packument lacks it, after the readPackage hook.
// The hook here drops debug's declared `supports-color` and keeps its optional
// metadata, so pnpm 9 and 10 leave it unsupplied on both resolves.
#[tokio::test]
async fn reuse_reads_meta_only_peers_from_the_manifest_a_fresh_resolve_sees() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    struct DropDebugPeer;
    impl ReadPackageHook for DropDebugPeer {
        fn read_package<'a>(
            &'a mut self,
            mut pkg: VersionMetadata,
        ) -> std::pin::Pin<
            Box<dyn std::future::Future<Output = Result<VersionMetadata, String>> + Send + 'a>,
        > {
            Box::pin(async move {
                if pkg.name == "debug" {
                    pkg.peer_dependencies.remove("supports-color");
                }
                Ok(pkg)
            })
        }
    }

    let mut debug = make_packument("debug", &["4.4.3"], "4.4.3");
    let debug_meta = debug.versions.get_mut("4.4.3").unwrap();
    debug_meta
        .peer_dependencies
        .insert("supports-color".to_string(), "*".to_string());
    debug_meta.peer_dependencies_meta.insert(
        "supports-color".to_string(),
        aube_registry::PeerDepMeta { optional: true },
    );
    let mut chalk = make_packument("chalk", &["4.1.2"], "4.1.2");
    chalk
        .versions
        .get_mut("4.1.2")
        .unwrap()
        .dependencies
        .insert("supports-color".to_string(), "^7.1.0".to_string());
    let others = [
        chalk,
        make_packument("supports-color", &["7.2.0"], "7.2.0"),
        make_packument("picocolors", &["1.1.1"], "1.1.1"),
    ];

    let body = serde_json::to_vec(&debug).unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let registry = format!("http://{}/", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            let body = body.clone();
            tokio::spawn(async move {
                let mut buf = [0_u8; 2048];
                let _ = socket.read(&mut buf).await;
                let head = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                    body.len()
                );
                socket.write_all(head.as_bytes()).await.unwrap();
                socket.write_all(&body).await.unwrap();
            });
        }
    });

    let resolve =
        |deps: &[&str], debug: aube_registry::Packument, existing: Option<LockfileGraph>| {
            let client = Arc::new(aube_registry::client::RegistryClient::new(&registry));
            let mut resolver = Resolver::new(client)
                .with_peer_hoisting(PeerHoisting::Pnpm10)
                .with_read_package_hook(Box::new(DropDebugPeer));
            for packument in others.iter().cloned().chain([debug]) {
                resolver.cache.insert(
                    RegistryPackage::configured(packument.name.clone()),
                    packument,
                );
            }
            let mut manifest = PackageJson::default();
            for dep in deps {
                manifest
                    .dependencies
                    .insert((*dep).to_string(), "*".to_string());
            }
            async move {
                resolver
                    .resolve(&manifest, existing.as_ref())
                    .await
                    .expect("resolve failed")
            }
        };

    let first = resolve(&["debug", "chalk"], debug.clone(), None).await;
    assert!(
        first.packages.contains_key("debug@4.4.3"),
        "{:#?}",
        first.packages.keys()
    );
    let mut existing = first;
    for pkg in existing.packages.values_mut() {
        pkg.meta_only_peers.clear();
    }
    // A primer copy that predates the locked version.
    let primer = make_packument("debug", &["4.4.1"], "4.4.1");
    let second = resolve(&["debug", "chalk", "picocolors"], primer, Some(existing)).await;
    assert!(
        second.packages.contains_key("debug@4.4.3"),
        "{:#?}",
        second.packages.keys()
    );
    server.abort();
}

/// A registry that serves `packuments`: its URL, the paths it was asked for, and its task.
pub(crate) async fn serve(
    packuments: &[aube_registry::Packument],
) -> (
    String,
    Arc<std::sync::Mutex<Vec<String>>>,
    tokio::task::JoinHandle<()>,
) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let bodies: Arc<BTreeMap<String, Vec<u8>>> = Arc::new(
        packuments
            .iter()
            .map(|p| (format!("/{}", p.name), serde_json::to_vec(p).unwrap()))
            .collect(),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let registry = format!("http://{}/", listener.local_addr().unwrap());
    let requests = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let server = {
        let requests = requests.clone();
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let bodies = bodies.clone();
                let requests = requests.clone();
                tokio::spawn(async move {
                    let mut buf = [0_u8; 4096];
                    let n = socket.read(&mut buf).await.unwrap_or(0);
                    let request = String::from_utf8_lossy(&buf[..n]);
                    let path = request.split_whitespace().nth(1).unwrap_or("");
                    let path = path.replace("%2f", "/").replace("%2F", "/");
                    requests.lock().unwrap().push(path.clone());
                    let head = match bodies.get(&path) {
                        Some(body) => format!(
                            "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                            body.len()
                        ),
                        None => "HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\nconnection: close\r\n\r\n".to_string(),
                    };
                    socket.write_all(head.as_bytes()).await.unwrap();
                    if let Some(body) = bodies.get(&path) {
                        socket.write_all(body).await.unwrap();
                    }
                });
            }
        })
    };
    (registry, requests, server)
}

// Reading debug's packument on reuse goes through the disk cache like any other
// fetch, so `--prefer-offline` asks the registry for nothing it already has.
#[tokio::test]
async fn reuse_reads_a_cached_packument_without_the_registry_under_prefer_offline() {
    let mut debug = make_packument("debug", &["4.4.3"], "4.4.3");
    debug
        .versions
        .get_mut("4.4.3")
        .unwrap()
        .peer_dependencies_meta
        .insert(
            "supports-color".to_string(),
            aube_registry::PeerDepMeta { optional: true },
        );
    let mut chalk = make_packument("chalk", &["4.1.2"], "4.1.2");
    chalk
        .versions
        .get_mut("4.1.2")
        .unwrap()
        .dependencies
        .insert("supports-color".to_string(), "^7.1.0".to_string());
    let (registry, requests, server) = serve(&[
        debug,
        chalk,
        make_packument("supports-color", &["7.2.0"], "7.2.0"),
        make_packument("picocolors", &["1.1.1"], "1.1.1"),
    ])
    .await;
    let cache = tempfile::tempdir().unwrap();
    let resolve = |deps: &[&str], mode, existing: Option<LockfileGraph>| {
        let client =
            Arc::new(aube_registry::client::RegistryClient::new(&registry).with_network_mode(mode));
        let mut resolver = Resolver::new(client)
            .with_peer_hoisting(PeerHoisting::Pnpm10)
            .with_packument_cache(cache.path().join("abbreviated"))
            .with_packument_full_cache(cache.path().join("full"));
        let mut manifest = PackageJson::default();
        for dep in deps {
            manifest
                .dependencies
                .insert((*dep).to_string(), "*".to_string());
        }
        async move {
            resolver
                .resolve(&manifest, existing.as_ref())
                .await
                .expect("resolve failed")
        }
    };

    let mut existing = resolve(
        &["debug", "chalk", "picocolors"],
        aube_registry::NetworkMode::Online,
        None,
    )
    .await;
    for pkg in existing.packages.values_mut() {
        pkg.meta_only_peers.clear();
    }
    existing
        .importers
        .get_mut(".")
        .unwrap()
        .retain(|d| d.name != "picocolors");
    let before = requests.lock().unwrap().len();
    let graph = resolve(
        &["debug", "chalk", "picocolors"],
        aube_registry::NetworkMode::PreferOffline,
        Some(existing),
    )
    .await;
    assert!(
        graph.packages.contains_key("debug@4.4.3"),
        "{:#?}",
        graph.packages.keys()
    );
    let after = requests.lock().unwrap();
    assert_eq!(
        after[before..],
        [] as [String; 0],
        "all requests: {after:?}"
    );
    server.abort();
}

// ---------------------------------------------------------------------------
// direct_dep_info
// ---------------------------------------------------------------------------

fn direct_dep_info_resolver() -> Resolver {
    let client = Arc::new(aube_registry::client::RegistryClient::new(
        "http://127.0.0.1:0",
    ));
    Resolver::new(client)
}

fn direct_dep_info_graph(
    direct: &[(&str, &str, &str)],
    packages: &[LockedPackage],
) -> LockfileGraph {
    let mut importers = BTreeMap::new();
    importers.insert(
        ".".to_string(),
        direct
            .iter()
            .map(|(name, dep_path, spec)| DirectDep {
                name: (*name).to_string(),
                dep_path: (*dep_path).to_string(),
                dep_type: DepType::Production,
                specifier: Some((*spec).to_string()),
            })
            .collect(),
    );
    let mut pkg_map = BTreeMap::new();
    for pkg in packages {
        pkg_map.insert(pkg.dep_path.clone(), pkg.clone());
    }
    LockfileGraph {
        importers,
        packages: pkg_map,
        ..Default::default()
    }
}

#[test]
fn direct_dep_info_flags_deprecated_resolved_version() {
    let mut packument = make_packument("foo", &["1.0.0", "1.0.1"], "1.0.1");
    packument.versions.get_mut("1.0.0").unwrap().deprecated = Some("use 1.0.1 instead".to_string());

    let mut resolver = direct_dep_info_resolver();
    resolver
        .cache
        .insert(RegistryPackage::configured("foo"), packument);

    let pkg = mk_locked("foo", "1.0.0", &[], &[]);
    let graph = direct_dep_info_graph(&[("foo", "foo@1.0.0", "^1")], &[pkg]);

    let info = resolver.direct_dep_info(&graph);
    let entry = info.get("foo@1.0.0").expect("foo@1.0.0 should have info");
    assert!(entry.deprecated, "resolved version is deprecated");
    assert_eq!(entry.latest.as_deref(), Some("1.0.1"));
}

#[test]
fn direct_dep_info_omits_latest_when_already_on_latest() {
    let packument = make_packument("bar", &["2.0.0"], "2.0.0");
    let mut resolver = direct_dep_info_resolver();
    resolver
        .cache
        .insert(RegistryPackage::configured("bar"), packument);

    let pkg = mk_locked("bar", "2.0.0", &[], &[]);
    let graph = direct_dep_info_graph(&[("bar", "bar@2.0.0", "^2")], &[pkg]);

    let info = resolver.direct_dep_info(&graph);
    // No deprecated and latest == current → no entry at all.
    assert!(
        !info.contains_key("bar@2.0.0"),
        "got unexpected entry: {info:?}"
    );
}

#[test]
fn direct_dep_info_skips_local_source_deps() {
    // file: / link: / git: deps don't have packuments and shouldn't be
    // probed for "latest" even if a same-name packument happens to be
    // cached (e.g. a transitive registry sibling). Local-source deps
    // get no badge.
    let packument = make_packument("baz", &["9.9.9"], "9.9.9");
    let mut resolver = direct_dep_info_resolver();
    resolver
        .cache
        .insert(RegistryPackage::configured("baz"), packument);

    let mut pkg = mk_locked("baz", "0.0.0", &[], &[]);
    pkg.local_source = Some(LocalSource::Directory(std::path::PathBuf::from(
        "./vendor/baz",
    )));
    let graph = direct_dep_info_graph(&[("baz", "baz@0.0.0", "file:./vendor/baz")], &[pkg]);

    let info = resolver.direct_dep_info(&graph);
    assert!(
        info.is_empty(),
        "local-source dep should be skipped: {info:?}"
    );
}

#[test]
fn direct_dep_info_uses_registry_name_for_aliased_dep() {
    // `"h3-v2": "npm:h3@2.0.1-rc.20"` — the manifest alias is `h3-v2`
    // and the packument lives under the registry name `h3`. The
    // resolver's cache is keyed by registry name, so direct_dep_info
    // must follow `LockedPackage::registry_name()` (not `name`) to
    // find the packument.
    let mut packument = make_packument("h3", &["2.0.0", "2.0.1"], "2.0.1");
    packument.versions.get_mut("2.0.0").unwrap().deprecated = Some("rc only".to_string());
    let mut resolver = direct_dep_info_resolver();
    resolver
        .cache
        .insert(RegistryPackage::configured("h3"), packument);

    let mut pkg = mk_locked("h3-v2", "2.0.0", &[], &[]);
    pkg.alias_of = Some("h3".to_string());
    pkg.dep_path = "h3-v2@2.0.0".to_string();
    let graph = direct_dep_info_graph(&[("h3-v2", "h3-v2@2.0.0", "npm:h3@2.0.0")], &[pkg]);

    let info = resolver.direct_dep_info(&graph);
    let entry = info
        .get("h3-v2@2.0.0")
        .expect("aliased entry should resolve via registry_name");
    assert!(entry.deprecated, "aliased resolved version is deprecated");
    assert_eq!(entry.latest.as_deref(), Some("2.0.1"));
}

#[test]
fn direct_dep_info_empty_when_no_packument_cached() {
    // Frozen-lockfile reuse: the resolver never fetches packuments, so
    // direct_dep_info should produce no entries rather than blowing up.
    let resolver = direct_dep_info_resolver();
    let pkg = mk_locked("ghost", "1.0.0", &[], &[]);
    let graph = direct_dep_info_graph(&[("ghost", "ghost@1.0.0", "^1")], &[pkg]);

    let info = resolver.direct_dep_info(&graph);
    assert!(info.is_empty(), "no packument cached → empty map");
}

#[test]
fn age_gated_updates_reports_hidden_aliased_direct_release() {
    let mut packument = make_packument("foo", &["1.0.0", "2.0.0"], "2.0.0");
    packument
        .time
        .insert("1.0.0".to_string(), "2000-01-01T00:00:00.000Z".to_string());
    packument
        .time
        .insert("2.0.0".to_string(), "2999-01-01T00:00:00.000Z".to_string());

    let mut resolver =
        direct_dep_info_resolver().with_minimum_release_age(Some(MinimumReleaseAge {
            limit: AgeLimit::Minutes(1440),
            ..Default::default()
        }));
    resolver
        .cache
        .insert(RegistryPackage::configured("foo"), packument);

    let mut pkg = mk_locked("foo-alias", "1.0.0", &[], &[]);
    pkg.alias_of = Some("foo".to_string());
    let graph = direct_dep_info_graph(
        &[("foo-alias", "foo-alias@1.0.0", "npm:foo@latest")],
        &[pkg],
    );

    assert_eq!(
        resolver.age_gated_updates(&graph),
        vec![AgeGatedUpdate {
            name: "foo-alias".to_string(),
            version: "2.0.0".to_string(),
        }]
    );
}

#[tokio::test]
async fn optional_dep_is_skipped_while_required_dep_resolves() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let registry = format!("http://{}/", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                break;
            };
            tokio::spawn(async move {
                let mut buf = [0_u8; 2048];
                let _ = socket.read(&mut buf).await;
                let response =
                    "HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\nconnection: close\r\n\r\n";
                socket.write_all(response.as_bytes()).await.unwrap();
            });
        }
    });

    // Pre-seed cache for the required dep so it never hits the network.
    let pmap = make_packument("p-map", &["7.0.4"], "7.0.4");
    let client = Arc::new(aube_registry::client::RegistryClient::new(&registry));
    let mut resolver = Resolver::new(client);
    resolver
        .cache
        .insert(RegistryPackage::configured("p-map"), pmap);

    let mut manifest = PackageJson::default();
    manifest
        .dependencies
        .insert("p-map".to_string(), "7.0.4".to_string());
    manifest
        .optional_dependencies
        .insert("missing-optional".to_string(), "1.0.0".to_string());

    let graph = resolver
        .resolve(&manifest, None)
        .await
        .expect("optional dep 404 must not fail the resolve");
    assert!(graph_has_package(&graph, "p-map", "7.0.4"));
    assert!(!graph_has_package(&graph, "missing-optional", "1.0.0"));
    // pnpm parity: fetch-failed optional deps leave no trace in the
    // lockfile — no skippedOptionalDependencies entry.
    assert!(
        graph
            .skipped_optional_dependencies
            .get(".")
            .is_none_or(|skipped| !skipped.contains_key("missing-optional"))
    );

    server.abort();
}

#[tokio::test]
async fn required_dep_propagates_registry_error() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let registry = format!("http://{}/", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                break;
            };
            tokio::spawn(async move {
                let mut buf = [0_u8; 2048];
                let _ = socket.read(&mut buf).await;
                let response =
                    "HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\nconnection: close\r\n\r\n";
                socket.write_all(response.as_bytes()).await.unwrap();
            });
        }
    });

    let client = Arc::new(aube_registry::client::RegistryClient::new(&registry));
    let mut resolver = Resolver::new(client);

    let mut manifest = PackageJson::default();
    manifest
        .dependencies
        .insert("missing-required".to_string(), "1.0.0".to_string());

    let err = resolver
        .resolve(&manifest, None)
        .await
        .expect_err("required dep 404 must propagate");
    match err {
        Error::Unpublished(name, _) => {
            assert_eq!(name, "missing-required");
        }
        other => panic!("expected Error::Unpublished, got {other:?}"),
    }

    server.abort();
}

#[tokio::test]
async fn optional_dep_with_both_fetches_in_flight() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    // Server returns 200 for p-map and 404 for missing-optional,
    // so BOTH deps trigger real concurrent fetches.
    let pkg_body = serde_json::to_vec(&make_packument("p-map", &["7.0.4"], "7.0.4")).unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let registry = format!("http://{}/", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                break;
            };
            let body = pkg_body.clone();
            tokio::spawn(async move {
                let mut buf = [0_u8; 2048];
                let _ = socket.read(&mut buf).await;
                let path = std::str::from_utf8(&buf)
                    .ok()
                    .and_then(|s| s.split_whitespace().nth(1))
                    .unwrap_or("/");
                if path.contains("missing-optional") {
                    let response =
                        "HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\nconnection: close\r\n\r\n";
                    socket.write_all(response.as_bytes()).await.unwrap();
                } else {
                    let response = format!(
                        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                        body.len()
                    );
                    socket.write_all(response.as_bytes()).await.unwrap();
                    socket.write_all(&body).await.unwrap();
                }
            });
        }
    });

    let client = Arc::new(aube_registry::client::RegistryClient::new(&registry));
    let mut resolver = Resolver::new(client);

    let mut manifest = PackageJson::default();
    manifest
        .dependencies
        .insert("p-map".to_string(), "7.0.4".to_string());
    manifest
        .optional_dependencies
        .insert("missing-optional".to_string(), "1.0.0".to_string());

    let graph = resolver
        .resolve(&manifest, None)
        .await
        .expect("optional dep 404 must not fail even with concurrent fetches");
    assert!(graph_has_package(&graph, "p-map", "7.0.4"));
    assert!(!graph_has_package(&graph, "missing-optional", "1.0.0"));
    // pnpm parity: fetch-failed optional deps leave no trace in the
    // lockfile — no skippedOptionalDependencies entry.
    assert!(
        graph
            .skipped_optional_dependencies
            .get(".")
            .is_none_or(|skipped| !skipped.contains_key("missing-optional"))
    );

    server.abort();
}

/// With a client that asks no registry, what the cache lacks doesn't exist.
fn no_registry() -> Arc<aube_registry::client::RegistryClient> {
    let client = aube_registry::client::RegistryClient::new("http://127.0.0.1:1/");
    Arc::new(client.with_network_mode(aube_registry::NetworkMode::Offline))
}

/// A registry that carries the package but not the requested version —
/// a mirror holding only the platform bindings its own users have pulled
/// — must not fail the install when the dep is optional. Reported as
/// nubjs/nub#580: `rolldown` lists all 15 `@rolldown/binding-*` as
/// optional, and the version pick runs before the `os`/`cpu` filter, so a
/// binding that couldn't resolve aborted the whole install even though
/// the platform filter was about to drop it.
#[tokio::test]
async fn optional_dep_with_no_matching_version_is_skipped() {
    let client = no_registry();
    let mut resolver = Resolver::new(client);
    resolver.cache.insert(
        RegistryPackage::configured("p-map"),
        make_packument("p-map", &["7.0.4"], "7.0.4"),
    );
    resolver.cache.insert(
        RegistryPackage::configured("native-binding"),
        make_packument("native-binding", &["1.1.0", "1.2.0"], "1.2.0"),
    );

    let mut manifest = PackageJson::default();
    manifest
        .dependencies
        .insert("p-map".to_string(), "7.0.4".to_string());
    manifest
        .optional_dependencies
        .insert("native-binding".to_string(), "1.0.3".to_string());

    let graph = resolver
        .resolve(&manifest, None)
        .await
        .expect("an optional dep with no matching version must not fail the resolve");
    assert!(graph_has_package(&graph, "p-map", "7.0.4"));
    assert!(!graph_has_package(&graph, "native-binding", "1.0.3"));
}

/// `typescript@7.1.1-rc` lists its 21 platform bindings in both
/// `dependencies` and `optionalDependencies`, and one binding had no
/// `7.1.1-rc` on npm. A name in both maps is one optional edge (npm and
/// pnpm), so the missing binding is skipped and the parent records the
/// present one as optional. The packument is built directly rather than
/// parsed, so this pins the resolver's own rule, not just the parser's.
#[tokio::test]
async fn transitive_dep_listed_in_both_maps_is_optional() {
    let client = no_registry();
    let mut resolver = Resolver::new(client);
    let mut parent = make_packument("tsc-like", &["1.0.0"], "1.0.0");
    let meta = parent.versions.get_mut("1.0.0").unwrap();
    for binding in ["bind-here", "bind-missing"] {
        meta.dependencies
            .insert(binding.to_string(), "1.0.0".to_string());
        meta.optional_dependencies
            .insert(binding.to_string(), "1.0.0".to_string());
    }
    resolver
        .cache
        .insert(RegistryPackage::configured("tsc-like"), parent);
    resolver.cache.insert(
        RegistryPackage::configured("bind-here"),
        make_packument("bind-here", &["1.0.0"], "1.0.0"),
    );
    resolver.cache.insert(
        RegistryPackage::configured("bind-missing"),
        make_packument("bind-missing", &["0.9.0", "1.1.0-beta"], "0.9.0"),
    );

    let mut manifest = PackageJson::default();
    manifest
        .dependencies
        .insert("tsc-like".to_string(), "1.0.0".to_string());

    let graph = resolver
        .resolve(&manifest, None)
        .await
        .expect("a binding listed in both maps is optional, so its missing version is skipped");
    assert!(graph_has_package(&graph, "bind-here", "1.0.0"));
    assert!(!graph_has_package_named(&graph, "bind-missing"));
    let parent = graph
        .packages
        .values()
        .find(|pkg| pkg.name == "tsc-like")
        .unwrap();
    assert!(parent.optional_dependencies.contains_key("bind-here"));
    assert!(!parent.dependencies.contains_key("bind-missing"));
    assert!(!parent.optional_dependencies.contains_key("bind-missing"));
}

/// The importer follows the same rule: a name in both `dependencies` and
/// `optionalDependencies` is an optional direct dep, as pnpm's
/// `getWantedDependencies` makes it.
#[tokio::test]
async fn root_dep_listed_in_both_maps_is_optional() {
    let client = no_registry();
    let mut resolver = Resolver::new(client);
    resolver.cache.insert(
        RegistryPackage::configured("native-binding"),
        make_packument("native-binding", &["1.1.0"], "1.1.0"),
    );
    let mut manifest = PackageJson::default();
    for map in [
        &mut manifest.dependencies,
        &mut manifest.optional_dependencies,
    ] {
        map.insert("native-binding".to_string(), "1.0.3".to_string());
    }

    let graph = resolver
        .resolve(&manifest, None)
        .await
        .expect("an optional direct dep with no matching version must not fail the resolve");
    assert!(graph.importers.get(".").is_none_or(Vec::is_empty));
}

/// A prerelease range is asking about the prerelease line, so the
/// diagnostic lists prereleases rather than only the stables.
#[test]
fn no_match_for_a_prerelease_range_lists_prereleases() {
    let packument = make_packument(
        "@typescript/typescript-sunos-x64",
        &["7.0.1-rc", "7.0.2", "7.1.0-beta"],
        "7.0.2",
    );
    let task = ResolveTask::root(
        "@typescript/typescript-sunos-x64".to_string(),
        "7.1.1-rc".to_string(),
        DepType::Production,
        ".".to_string(),
    );
    let details = crate::error::build_no_match(&task, &packument);
    assert_eq!(details.available, ["7.1.0-beta", "7.0.2", "7.0.1-rc"]);

    let task = ResolveTask::root(
        "@typescript/typescript-sunos-x64".to_string(),
        "^7.1.0".to_string(),
        DepType::Production,
        ".".to_string(),
    );
    let details = crate::error::build_no_match(&task, &packument);
    assert_eq!(details.available, ["7.0.2"]);
}

/// The skip above is scoped to optional deps — a required dep whose range
/// matches nothing is still a hard failure.
#[tokio::test]
async fn required_dep_with_no_matching_version_still_fails() {
    let client = no_registry();
    let mut resolver = Resolver::new(client);
    resolver.cache.insert(
        RegistryPackage::configured("native-binding"),
        make_packument("native-binding", &["1.1.0", "1.2.0"], "1.2.0"),
    );

    let mut manifest = PackageJson::default();
    manifest
        .dependencies
        .insert("native-binding".to_string(), "1.0.3".to_string());

    let err = resolver
        .resolve(&manifest, None)
        .await
        .expect_err("a required dep with no matching version must fail the resolve");
    assert!(matches!(err, Error::NoMatch(_)), "got {err:?}");
}

#[test]
fn sparse_pick_refetches_only_when_a_dropped_version_could_outrank_it() {
    // lodash after the age prune: 4.16.6 and 4.17.21 are the highest of
    // their lines and stay, 4.17.0..4.17.20 are dropped. The full
    // packument picks 4.17.20 for every range in the first group; the
    // seed picked 4.16.6.
    let seed = make_packument("lodash", &["3.10.1", "4.16.6", "4.17.21"], "4.17.21");
    let refetch = |range: &str, picked: &str| {
        crate::semver_util::sparse_pick_needs_refetch(&seed, picked, range, false, &[])
    };
    assert!(refetch("<4.17.21", "4.16.6"));
    assert!(refetch("4.10.0 - 4.17.20", "4.16.6"));
    assert!(refetch(">=4.16.0 <4.17.5", "4.16.6"));
    // A pick at the top of its line has nothing dropped above it.
    assert!(!refetch("^4.0.0", "4.17.21"));
    assert!(!refetch("*", "4.17.21"));
    assert!(!refetch("~4.16.0", "4.16.6"));
    assert!(!refetch("4.16.6", "4.16.6"));
    assert!(!refetch("^3.0.0", "3.10.1"));

    // A dist-tag target held below its line's highest: the versions
    // between them may be dropped.
    let seed = make_packument("foo", &["1.2.0", "1.2.5"], "1.2.0");
    let refetch = |range: &str, picked: &str, lowest: bool, locked: Option<&str>| {
        crate::semver_util::sparse_pick_needs_refetch(
            &seed,
            picked,
            range,
            lowest,
            locked.as_slice(),
        )
    };
    assert!(refetch("<1.2.5", "1.2.0", false, None));
    // The floor of a range, and a locked version the seed lacks, are
    // exactly what the prune drops.
    assert!(refetch("^1.2.0", "1.2.0", true, None));
    assert!(refetch("^1.2.0", "1.2.5", false, Some("1.2.3")));
    assert!(!refetch("^1.2.0", "1.2.5", false, Some("1.2.5")));

    // A deprecated line end loses to a dropped live version below it
    // (`outranks` prefers live over deprecated before comparing versions),
    // so it is not authoritative even with nothing above it. An exact pin
    // has no other candidate.
    let mut seed = make_packument("baz", &["1.0.1"], "1.0.1");
    seed.versions.get_mut("1.0.1").unwrap().deprecated = Some("use 2.x".to_string());
    let refetch = |range: &str, picked: &str| {
        crate::semver_util::sparse_pick_needs_refetch(&seed, picked, range, false, &[])
    };
    assert!(refetch("^1.0.0", "1.0.1"));
    assert!(!refetch("1.0.1", "1.0.1"));

    // Prereleases sit on their own line. A stable pick ignores a held
    // next-major beta unless the range names a prerelease of that line;
    // an exact prerelease pin the seed holds is final; a prerelease range
    // below its line's highest may have lost a candidate to the prune.
    let seed = make_packument(
        "bar",
        &["7.21.4-esm.4", "7.21.8", "8.0.0-beta.1", "8.0.0-beta.3"],
        "7.21.8",
    );
    let refetch = |range: &str, picked: &str| {
        crate::semver_util::sparse_pick_needs_refetch(&seed, picked, range, false, &[])
    };
    assert!(!refetch("^7.21.0", "7.21.8"));
    assert!(!refetch("=7.21.4-esm.4", "7.21.4-esm.4"));
    assert!(refetch(">=8.0.0-beta.1 <8.0.0-beta.3", "8.0.0-beta.1"));
    assert!(refetch("^7.21.0 || 8.0.0-beta.2", "7.21.8"));

    // The check is an overlap of bounds, wider than npm's `intersects`: a
    // prerelease named in another patch of the line could still have been
    // dropped, so it refetches.
    let seed = make_packument("qux", &["1.0.0", "1.1.2-beta.3"], "1.0.0");
    let refetch = |range: &str, picked: &str| {
        crate::semver_util::sparse_pick_needs_refetch(&seed, picked, range, false, &[])
    };
    assert!(refetch("1.0.0 || 1.1.1-beta.2", "1.0.0"));
}

/// Picks are made one at a time. A package whose primer seed won't do has to be
/// asked for before its pick, or every such request waits for the one before it.
#[tokio::test]
async fn packages_the_primer_cannot_answer_are_fetched_together() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let names: Vec<&str> = crate::primer::names().take(2).collect();
    if names.len() < 2 {
        return;
    }
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let registry = format!("http://{}/", listener.local_addr().unwrap());
    // Answers only once both packages have been asked for.
    let server = tokio::spawn(async move {
        let mut waiting = Vec::new();
        while waiting.len() < 2 {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut buf = vec![0_u8; 8192];
            let read = socket.read(&mut buf).await.unwrap();
            let request = String::from_utf8_lossy(&buf[..read]).into_owned();
            let path = request.split(' ').nth(1).unwrap();
            waiting.push((socket, path[1..].replace("%2F", "/").replace("%2f", "/")));
        }
        for (mut socket, name) in waiting {
            let packument = make_packument(&name, &["99999.0.0"], "99999.0.0");
            let body = serde_json::to_string(&packument).unwrap();
            let response = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
            socket.write_all(response.as_bytes()).await.unwrap();
        }
    });

    let client = Arc::new(aube_registry::client::RegistryClient::new(&registry));
    let mut resolver = Resolver::new(client)
        .with_force_metadata_primer(true)
        .with_dependency_policy(crate::DependencyPolicy {
            trust_check: None,
            ..Default::default()
        });
    let mut manifest = PackageJson::default();
    for name in &names {
        // A dist-tag is always read from the registry.
        let range = "latest".to_string();
        manifest.dependencies.insert((*name).to_string(), range);
    }
    let resolve = resolver.resolve(&manifest, None);
    let graph = tokio::time::timeout(std::time::Duration::from_secs(20), resolve)
        .await
        .expect("the second request waited for the first")
        .unwrap();
    assert!(graph.packages.values().all(|p| p.version == "99999.0.0"));
    server.abort();
}

/// A range whose best match the age prune dropped must not settle on the
/// older version the seed still holds: the resolver refetches the full
/// packument and picks from it. Uses the bundled primer, so it looks for
/// a sparse seed with a stable line end `lower` and a higher line of the
/// same major whose highest `upper` has a patch above 0 — then
/// `<upper` resolves to `upper - 1 patch` on the registry and to `lower`
/// on the seed. Skips honestly when the primer has no such entry.
#[tokio::test]
async fn primer_sparse_pick_refetches_when_a_dropped_version_outranks_it() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let Some((name, lower, dropped, upper)) = crate::primer::names().find_map(|name| {
        let seed = crate::primer::get(name)?;
        if !seed.sparse {
            return None;
        }
        let pkt = seed.packument();
        let mut stable: Vec<node_semver::Version> = pkt
            .versions
            .keys()
            .filter_map(|v| node_semver::Version::parse(v).ok())
            .filter(|v| v.pre_release.is_empty())
            .collect();
        stable.sort();
        stable.iter().find_map(|lower| {
            let line_end = !stable
                .iter()
                .any(|h| h > lower && h.major == lower.major && h.minor == lower.minor);
            let meta = pkt.versions.get(&lower.to_string())?;
            let standalone = meta.dependencies.is_empty()
                && meta.optional_dependencies.is_empty()
                && meta.peer_dependencies.is_empty();
            if !line_end || !standalone {
                return None;
            }
            let upper = stable.iter().find(|h| {
                h.major == lower.major
                    && h.minor > lower.minor
                    && h.patch > 0
                    && !stable
                        .iter()
                        .any(|o| o.major == h.major && o.minor == h.minor && o.patch == h.patch - 1)
            })?;
            let dropped = format!("{}.{}.{}", upper.major, upper.minor, upper.patch - 1);
            Some((
                name.to_string(),
                lower.to_string(),
                dropped,
                upper.to_string(),
            ))
        })
    }) else {
        return;
    };

    fn spawn_counting_registry(
        full_body: Vec<u8>,
    ) -> (String, Arc<AtomicUsize>, tokio::task::JoinHandle<()>) {
        let hits = Arc::new(AtomicUsize::new(0));
        let seen = hits.clone();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let addr = listener.local_addr().unwrap();
        let listener = tokio::net::TcpListener::from_std(listener).unwrap();
        let registry = format!("http://{addr}/");
        let server = tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                seen.fetch_add(1, Ordering::Relaxed);
                let full_body = full_body.clone();
                tokio::spawn(async move {
                    let mut buf = vec![0_u8; 8192];
                    let _ = socket.read(&mut buf).await;
                    let response = format!(
                        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                        full_body.len()
                    );
                    let _ = socket.write_all(response.as_bytes()).await;
                    let _ = socket.write_all(&full_body).await;
                });
            }
        });
        (registry, hits, server)
    }

    let full = make_packument(&name, &[&lower, &dropped, &upper], &upper);
    let (registry, hits, server) = spawn_counting_registry(serde_json::to_vec(&full).unwrap());

    let resolve = |range: String| {
        let name = name.clone();
        let registry = registry.clone();
        async move {
            let client = Arc::new(aube_registry::client::RegistryClient::new(&registry));
            let mut resolver = Resolver::new(client)
                .with_force_metadata_primer(true)
                .with_registry_supports_time_field(true);
            let mut manifest = PackageJson::default();
            manifest.dependencies.insert(name.clone(), range);
            let graph = resolver.resolve(&manifest, None).await.expect("resolve");
            graph
                .packages
                .values()
                .find(|p| p.name == name)
                .map(|p| p.version.clone())
                .expect("package resolved")
        }
    };

    // The seed alone would answer `lower`; the registry holds `dropped`.
    let picked = resolve(format!("<{upper}")).await;
    assert_eq!(
        picked, dropped,
        "{name}: sparse seed pick was served without a refetch"
    );
    assert_eq!(
        hits.load(Ordering::Relaxed),
        1,
        "{name}: expected one live refetch"
    );

    // A tilde range lands on the line's highest, which the prune keeps:
    // served from the seed, no registry traffic.
    let line = node_semver::Version::parse(&lower).unwrap();
    let picked = resolve(format!("~{}.{}.0", line.major, line.minor)).await;
    assert_eq!(picked, lower, "{name}: tilde pick must come from the seed");
    assert_eq!(
        hits.load(Ordering::Relaxed),
        1,
        "{name}: tilde pick must not refetch"
    );

    server.abort();
}

/// Resolves `foo` and the optional `maybe` at `^2.0.0`, and `bar` at `^1.0.0`, over a cache
/// that has 1.0.0 of each. Returns the paths that the registry was asked for too.
async fn resolve_over_old_metadata(
    mode: aube_registry::NetworkMode,
    fetched_at: Option<u64>,
    on_registry: &[aube_registry::Packument],
    names: &[&str],
) -> (Result<LockfileGraph, Error>, Vec<String>) {
    let (registry, requests, server) = serve(on_registry).await;
    let cache = tempfile::tempdir().unwrap();
    let client = aube_registry::client::RegistryClient::new(&registry).with_network_mode(mode);
    let mut manifest = PackageJson::default();
    for name in names {
        let packument = make_packument(name, &["1.0.0"], "1.0.0");
        let package = RegistryPackage::configured(*name);
        client.seed_full_packument_cache(&package, cache.path(), &packument, None, None, true);
        if let Some(fetched_at) = fetched_at {
            let origin = std::fs::read_dir(cache.path()).unwrap().next().unwrap();
            let file = origin.unwrap().path().join(format!("{name}.json"));
            let mut entry: serde_json::Value =
                serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
            entry["fetched_at"] = fetched_at.into();
            std::fs::write(&file, entry.to_string()).unwrap();
        }
        let (section, range) = match *name {
            "maybe" => (&mut manifest.optional_dependencies, "^2.0.0"),
            "bar" => (&mut manifest.dependencies, "^1.0.0"),
            _ => (&mut manifest.dependencies, "^2.0.0"),
        };
        section.insert(name.to_string(), range.to_string());
    }
    let graph = Resolver::new(Arc::new(client))
        .with_packument_full_cache(cache.path().to_path_buf())
        .resolve(&manifest, None)
        .await;
    server.abort();
    let mut requests = requests.lock().unwrap().clone();
    requests.sort();
    (graph, requests)
}

/// A version that the cache lacks can be newer than it, however fresh it is.
#[tokio::test]
async fn the_registry_is_asked_once_for_a_version_the_cache_lacks() {
    use aube_registry::NetworkMode::{Offline, Online, PreferOffline};
    let names = ["foo", "maybe", "bar"];
    let newer = ["foo", "maybe"].map(|name| make_packument(name, &["1.0.0", "2.0.0"], "2.0.0"));
    for (mode, fetched_at) in [
        (PreferOffline, Some(1)),
        (PreferOffline, None),
        (Online, None),
    ] {
        let (graph, requests) = resolve_over_old_metadata(mode, fetched_at, &newer, &names).await;
        assert_eq!(
            graph.unwrap().packages.keys().collect::<Vec<_>>(),
            ["bar@1.0.0", "foo@2.0.0", "maybe@2.0.0"],
            "{mode:?}, fetched at {fetched_at:?}"
        );
        assert_eq!(
            requests,
            ["/foo", "/maybe"],
            "{mode:?}, fetched at {fetched_at:?}"
        );
    }

    let same = [make_packument("foo", &["1.0.0"], "1.0.0")];
    let (graph, requests) = resolve_over_old_metadata(Online, None, &same, &["foo"]).await;
    assert!(matches!(graph, Err(Error::NoMatch(_))), "{graph:?}");
    assert_eq!(requests, ["/foo"]);
    let (graph, requests) = resolve_over_old_metadata(Online, Some(1), &same, &["foo"]).await;
    assert!(matches!(graph, Err(Error::NoMatch(_))), "{graph:?}");
    assert_eq!(
        requests,
        ["/foo"],
        "the first answer came from the registry"
    );
    let (graph, requests) = resolve_over_old_metadata(Offline, None, &newer, &["foo"]).await;
    assert!(matches!(graph, Err(Error::NoMatch(_))), "{graph:?}");
    assert!(requests.is_empty(), "{requests:?}");
}

/// The registry gave no answer, so nobody knows that the version doesn't exist.
#[tokio::test]
async fn a_failed_request_for_a_version_is_not_reported_as_a_missing_version() {
    use aube_registry::NetworkMode::Online;
    let (graph, _) = resolve_over_old_metadata(Online, None, &[], &["maybe"]).await;
    let graph = graph.unwrap();
    assert!(graph.packages.is_empty(), "{:?}", graph.packages);
    assert!(
        graph.skipped_optional_dependencies.is_empty(),
        "a skip is for a known miss"
    );
    let (graph, _) = resolve_over_old_metadata(Online, None, &[], &["foo"]).await;
    assert!(matches!(graph, Err(Error::Unpublished(..))), "{graph:?}");
}

// npm gives the root a link to each workspace member, which no declaration of
// the name replaces and no specifier redirects: the member is installed whatever
// section declares it, `--omit=dev` included, and another declaration of the
// name is never read.
#[tokio::test]
async fn an_npm_root_links_a_member_whatever_declares_it() {
    let project = tempfile::tempdir().unwrap();
    for (dir, json) in [
        ("packages/a", r#"{"name":"a","version":"1.0.0"}"#),
        ("other", r#"{"name":"a","version":"2.0.0"}"#),
    ] {
        std::fs::create_dir_all(project.path().join(dir)).unwrap();
        std::fs::write(project.path().join(dir).join("package.json"), json).unwrap();
    }
    let member: PackageJson = serde_json::from_str(r#"{"name":"a","version":"1.0.0"}"#).unwrap();
    let a = |specifier| ("a", DepType::Production, specifier);
    for (root, rows) in [
        (
            r#"{"dependencies":{"a":"file:./packages/a"},"devDependencies":{"a":"file:./other"}}"#,
            vec![a(Some("file:./packages/a"))],
        ),
        (
            r#"{"dependencies":{"a":"file:./other"},"devDependencies":{"a":"file:./packages/a"}}"#,
            vec![a(Some("file:./other"))],
        ),
        (
            r#"{"dependencies":{"a":"file:./other"},"optionalDependencies":{"a":"file:./packages/a"}}"#,
            vec![a(Some("file:./packages/a"))],
        ),
        (r#"{"devDependencies":{"a":"*"}}"#, vec![a(Some("*"))]),
        (
            r#"{"dependencies":{"a":"^2.0.0"}}"#,
            vec![a(Some("^2.0.0"))],
        ),
        ("{}", vec![a(None)]),
        (
            r#"{"devDependencies":{"alias":"file:./packages/a"}}"#,
            vec![("alias", DepType::Dev, Some("file:./packages/a")), a(None)],
        ),
    ] {
        let client = Arc::new(aube_registry::client::RegistryClient::new(
            "http://127.0.0.1:0",
        ));
        let mut resolver = Resolver::new(client)
            .with_project_root(project.path().to_path_buf())
            .with_npm_links(true)
            .with_section_precedence(aube_lockfile::SectionPrecedence::Npm);
        let projects = [
            (".".to_string(), serde_json::from_str(root).unwrap()),
            ("packages/a".to_string(), member.clone()),
        ];
        let graph = resolver
            .resolve_workspace(&projects, None, &Members::new(&projects, "."))
            .await
            .unwrap_or_else(|err| panic!("{root}: {err}"));

        let mut found: Vec<_> = graph.importers["."]
            .iter()
            .map(|dep| {
                let target = graph
                    .packages
                    .get(&dep.dep_path)
                    .and_then(|pkg| pkg.local_source.clone());
                (
                    dep.name.as_str(),
                    dep.dep_type,
                    dep.specifier.as_deref(),
                    target,
                )
            })
            .collect();
        found.sort_by_key(|row| row.0);
        let mut expected: Vec<_> = rows
            .into_iter()
            .map(|(name, dep_type, specifier)| {
                let target = Some(aube_lockfile::LocalSource::Link("packages/a".into()));
                (name, dep_type, specifier, target)
            })
            .collect();
        expected.sort_by_key(|row| row.0);
        assert_eq!(found, expected, "{root}");
        assert!(
            !graph_has_package(&graph, "a", "2.0.0") && !graph.importers.contains_key("other"),
            "{root} read `other`: {:?}",
            graph.packages.keys().collect::<Vec<_>>()
        );
    }
}

/// A root that `workspaces` lists as `.` is one of those members, unless another project has
/// its name.
#[tokio::test]
async fn an_npm_root_that_its_workspace_lists_links_itself() {
    let row = |name, specifier, target: &str| {
        let target = aube_lockfile::LocalSource::Link(target.into());
        (name, specifier, target)
    };
    for (root, member, rows) in [
        (
            r#"{"name":"app","workspaces":["."]}"#,
            "one",
            vec![row("app", None, "."), row("one", None, "packages/one")],
        ),
        (
            r#"{"name":"app","workspaces":["."],"devDependencies":{"app":"^9.0.0"}}"#,
            "one",
            vec![
                row("app", Some("^9.0.0"), "."),
                row("one", None, "packages/one"),
            ],
        ),
        (
            r#"{"name":"app","workspaces":["./"]}"#,
            "one",
            vec![row("one", None, "packages/one")],
        ),
        (
            r#"{"name":"app","workspaces":["."]}"#,
            "app",
            vec![row("app", None, "packages/one")],
        ),
    ] {
        let project = tempfile::tempdir().unwrap();
        let member = format!(r#"{{"name":"{member}","version":"1.0.0"}}"#);
        std::fs::create_dir_all(project.path().join("packages/one")).unwrap();
        std::fs::write(project.path().join("package.json"), root).unwrap();
        std::fs::write(project.path().join("packages/one/package.json"), &member).unwrap();
        let manifests = [(".", root), ("packages/one", &*member)]
            .map(|(path, json)| (path.to_string(), serde_json::from_str(json).unwrap()));
        let client = aube_registry::client::RegistryClient::new("http://127.0.0.1:0");
        let graph = Resolver::new(Arc::new(client))
            .with_project_root(project.path().to_path_buf())
            .with_npm_links(true)
            .with_section_precedence(aube_lockfile::SectionPrecedence::Npm)
            .resolve_workspace(&manifests, None, &Members::new(&manifests, "."))
            .await
            .unwrap_or_else(|err| panic!("{root}: {err}"));
        let mut found: Vec<_> = graph.importers["."]
            .iter()
            .map(|dep| {
                let source = graph.packages[&dep.dep_path].local_source.clone();
                (dep.name.as_str(), dep.specifier.as_deref(), source.unwrap())
            })
            .collect();
        found.sort_by_key(|row| row.0);
        assert_eq!(found, rows, "{root} beside {member}");
    }
}

#[test]
fn a_peers_range_is_what_follows_its_scheme() {
    for (declared, range) in [
        ("^5 || ^6", "^5 || ^6"),
        ("workspace:^5", "^5"),
        ("workspace:*", "*"),
        ("workspace:^", "*"),
        ("npm:bar@^5", "^5"),
        ("work:^5 || work:^6", "^5 || ^6"),
        ("file:../bar", "*"),
        ("next", "*"),
    ] {
        assert_eq!(crate::peer_version_range(declared), range, "{declared}");
    }
}

// A resolve that reuses entries from such a lockfile makes the repairs too: the
// peer the compatibility database gives `redux-thunk@2.3.0` binds to the `redux`
// the graph holds, and the package keeps the manifest's peers for the writers.
#[tokio::test]
async fn a_resolve_reusing_a_lockfile_without_the_repairs_makes_them() {
    let node = |name: &str, version: &str| aube_lockfile::LockedPackage {
        name: name.to_string(),
        version: version.to_string(),
        dep_path: format!("{name}@{version}"),
        declared_dependencies_known: true,
        ..Default::default()
    };
    let existing = LockfileGraph {
        packages: [node("redux-thunk", "2.3.0"), node("redux", "4.2.1")]
            .into_iter()
            .map(|pkg| (pkg.dep_path.clone(), pkg))
            .collect(),
        ..Default::default()
    };
    let client = Arc::new(aube_registry::client::RegistryClient::new(
        "http://127.0.0.1:0",
    ));
    let mut resolver = Resolver::new(client).with_dependency_policy(crate::DependencyPolicy {
        package_extensions: vec![crate::PackageExtension {
            selector: "redux-thunk@<=2.3.0".to_string(),
            peer_dependencies: [("redux".to_string(), "^4.0.0".to_string())].into(),
            ..Default::default()
        }],
        ..Default::default()
    });
    let mut manifest = PackageJson::default();
    manifest.dependencies.extend([
        ("redux-thunk".to_string(), "2.3.0".to_string()),
        ("redux".to_string(), "4.2.1".to_string()),
    ]);

    let graph = resolver
        .resolve(&manifest, Some(&existing))
        .await
        .expect("every package comes from the lockfile");

    let thunk = graph
        .packages
        .values()
        .find(|pkg| pkg.name == "redux-thunk")
        .unwrap_or_else(|| panic!("no redux-thunk: {:?}", graph.packages.keys()));
    assert_eq!(
        thunk.dependencies.get("redux").map(String::as_str),
        Some("4.2.1"),
        "the repaired peer binds: {thunk:?}"
    );
    assert_eq!(
        thunk.manifest_peer_dependencies().count(),
        0,
        "the manifest's peers stay as the lockfile recorded them: {thunk:?}"
    );
}

// The copy a resolve auto-installed for a required peer only a repair names,
// which npm's and bun's lockfiles record with no edge to it: `reactcss`,
// reached through `wrapper`, gets `react`, and `@parcel/transformer-js` gets
// `@parcel/core`.
fn lockfile_with_repaired_peer_copies() -> (LockfileGraph, Vec<crate::PackageExtension>) {
    let node = |name: &str, version: &str, deps: &[(&str, &str)]| aube_lockfile::LockedPackage {
        name: name.to_string(),
        version: version.to_string(),
        dep_path: format!("{name}@{version}"),
        declared_dependencies_known: true,
        dependencies: deps
            .iter()
            .map(|(dep, version)| (dep.to_string(), version.to_string()))
            .collect(),
        declared_dependencies: deps
            .iter()
            .map(|(dep, version)| (dep.to_string(), version.to_string()))
            .collect(),
        ..Default::default()
    };
    let mut graph = LockfileGraph::default();
    for pkg in [
        node("wrapper", "1.0.0", &[("reactcss", "1.2.3")]),
        node("reactcss", "1.2.3", &[]),
        node("react", "19.0.0", &[]),
        node("@parcel/transformer-js", "2.4.0", &[]),
        node("@parcel/core", "2.4.0", &[]),
    ] {
        graph.packages.insert(pkg.dep_path.clone(), pkg);
    }
    graph.importers.insert(
        ".".to_string(),
        [("wrapper", "1.0.0"), ("@parcel/transformer-js", "2.4.0")]
            .map(|(name, version)| DirectDep {
                name: name.to_string(),
                dep_path: format!("{name}@{version}"),
                dep_type: DepType::Production,
                specifier: Some(version.to_string()),
            })
            .into(),
    );
    let extension = |selector: &str, peer: &str| crate::PackageExtension {
        selector: selector.to_string(),
        peer_dependencies: [(peer.to_string(), "*".to_string())].into(),
        ..Default::default()
    };
    let extensions = vec![
        extension("reactcss@*", "react"),
        extension("@parcel/transformer-js@<2.5.0", "@parcel/core"),
    ];
    (graph, extensions)
}

const REPAIRED_PEERS: [(&str, &str, &str); 2] = [
    ("reactcss", "react", "19.0.0"),
    ("@parcel/transformer-js", "@parcel/core", "2.4.0"),
];

// An install from such a lockfile binds each consumer to the recorded copy, a
// transitive consumer too, so the copy survives the install's platform filter,
// which keeps what the importers reach.
#[test]
fn an_install_from_a_lockfile_binds_a_repaired_peer_for_any_consumer() {
    let (graph, extensions) = lockfile_with_repaired_peer_copies();
    let graph = crate::resolve_lockfile_peers(
        graph,
        std::path::Path::new("."),
        &crate::PeerContextOptions::default(),
        false,
        &extensions,
        |graph| {
            crate::platform::filter_graph(graph, &Default::default());
        },
    );
    for (consumer, peer, version) in REPAIRED_PEERS {
        let pkg = graph
            .packages
            .values()
            .find(|pkg| pkg.name == consumer)
            .unwrap_or_else(|| panic!("no {consumer}: {:?}", graph.packages.keys()));
        assert_eq!(
            pkg.dependencies.get(peer).map(String::as_str),
            Some(version),
            "{consumer} binds its repaired peer: {pkg:?}"
        );
        assert!(
            graph.packages.contains_key(&format!("{peer}@{version}")),
            "{peer} survives the filter: {:?}",
            graph.packages.keys()
        );
    }
}

// A resolve that reuses its entries installs the peer as a fresh resolve does,
// taking the recorded copy.
#[tokio::test]
async fn a_resolve_reusing_a_lockfile_installs_a_repaired_peer_for_any_consumer() {
    let (existing, extensions) = lockfile_with_repaired_peer_copies();
    let client = Arc::new(aube_registry::client::RegistryClient::new(
        "http://127.0.0.1:0",
    ));
    let mut resolver = Resolver::new(client).with_dependency_policy(crate::DependencyPolicy {
        package_extensions: extensions,
        ..Default::default()
    });
    let mut manifest = PackageJson::default();
    manifest.dependencies.extend([
        ("wrapper".to_string(), "1.0.0".to_string()),
        ("@parcel/transformer-js".to_string(), "2.4.0".to_string()),
    ]);

    let graph = resolver
        .resolve(&manifest, Some(&existing))
        .await
        .expect("every package comes from the lockfile");

    for (consumer, peer, version) in REPAIRED_PEERS {
        let pkg = graph
            .packages
            .values()
            .find(|pkg| pkg.name == consumer)
            .unwrap_or_else(|| panic!("no {consumer}: {:?}", graph.packages.keys()));
        assert_eq!(
            pkg.dependencies.get(peer).map(String::as_str),
            Some(version),
            "{consumer} gets its repaired peer: {pkg:?}"
        );
    }
}

// npm's and bun's lockfiles record each package as its manifest declares it, so an
// install from one makes the repairs a resolve makes: the peer the compatibility
// database gives `debug@2.6.9`.
#[test]
fn an_install_from_a_lockfile_without_the_repairs_makes_them() {
    let node = |name: &str, version: &str| aube_lockfile::LockedPackage {
        name: name.to_string(),
        version: version.to_string(),
        dep_path: format!("{name}@{version}"),
        declared_dependencies_known: true,
        ..Default::default()
    };
    let mut graph = LockfileGraph::default();
    let packages = [node("debug", "2.6.9"), node("supports-color", "1.0.0")];
    graph.importers.insert(
        ".".to_string(),
        packages
            .iter()
            .map(|pkg| DirectDep {
                name: pkg.name.clone(),
                dep_path: pkg.dep_path.clone(),
                dep_type: DepType::Production,
                specifier: Some(pkg.version.clone()),
            })
            .collect(),
    );
    for pkg in packages {
        graph.packages.insert(pkg.dep_path.clone(), pkg);
    }
    let extensions = [crate::PackageExtension {
        selector: "debug@<4.2.0".to_string(),
        peer_dependencies_meta: [(
            "supports-color".to_string(),
            aube_registry::PeerDepMeta { optional: true },
        )]
        .into(),
        ..Default::default()
    }];

    let graph = crate::resolve_lockfile_peers(
        graph,
        std::path::Path::new("."),
        &crate::PeerContextOptions::default(),
        false,
        &extensions,
        |_| {},
    );

    let mut packages = graph.packages.values();
    let debug = packages.find(|pkg| pkg.name == "debug").unwrap();
    assert_eq!(
        debug.dependencies.get("supports-color").map(String::as_str),
        Some("1.0.0"),
        "the repaired peer binds: {debug:?}"
    );
    assert!(
        debug.manifest_peer_dependencies_meta().is_empty(),
        "the manifest's peers stay as the lockfile recorded them: {debug:?}"
    );
}

// Where nothing above the package provides a repaired peer, an install binds it to the
// copy the lockfile records, which only the repair reaches. An alias of its name is
// another package.
#[test]
fn a_repaired_peer_binds_to_its_package_before_an_alias_of_its_name() {
    let node = |name: &str, version: &str, dependencies: &[(&str, &str)]| {
        let dependencies = dependencies.iter();
        aube_lockfile::LockedPackage {
            name: name.to_string(),
            version: version.to_string(),
            dep_path: format!("{name}@{version}"),
            dependencies: dependencies
                .map(|(name, version)| (name.to_string(), version.to_string()))
                .collect(),
            declared_dependencies_known: true,
            ..Default::default()
        }
    };
    let mut alias = node("react", "19.0.0", &[]);
    alias.alias_of = Some("other".to_string());
    let above = [
        node("picker", "1.0.0", &[("reactcss", "1.2.3")]),
        node("aliased", "1.0.0", &[("react", "19.0.0")]),
    ];
    let mut graph = LockfileGraph::default();
    graph.importers.insert(
        ".".to_string(),
        above
            .iter()
            .map(|pkg| DirectDep {
                name: pkg.name.clone(),
                dep_path: pkg.dep_path.clone(),
                dep_type: DepType::Production,
                specifier: Some(pkg.version.clone()),
            })
            .collect(),
    );
    let below = [
        node("reactcss", "1.2.3", &[]),
        node("react", "18.0.0", &[]),
        alias,
    ];
    for pkg in above.into_iter().chain(below) {
        graph.packages.insert(pkg.dep_path.clone(), pkg);
    }
    let extensions = [crate::PackageExtension {
        selector: "reactcss@*".to_string(),
        peer_dependencies: [("react".to_string(), "*".to_string())].into(),
        ..Default::default()
    }];

    let graph = crate::resolve_lockfile_peers(
        graph,
        std::path::Path::new("."),
        &crate::PeerContextOptions::default(),
        false,
        &extensions,
        LockfileGraph::retain_reached,
    );

    let mut packages = graph.packages.values();
    let reactcss = packages.find(|pkg| pkg.name == "reactcss").unwrap();
    assert_eq!(
        reactcss.dependencies.get("react").map(String::as_str),
        Some("18.0.0"),
        "{reactcss:?}"
    );
}

// A repair can name a peer that the package also depends on itself. npm, Bun and
// Yarn 1 install the dependency, so the package keeps its own copy on an install from
// their lockfile and on a resolve that reuses its entries.
#[tokio::test]
async fn a_repaired_peer_leaves_the_packages_own_dependency_in_place() {
    let node = |name: &str, version: &str| aube_lockfile::LockedPackage {
        name: name.to_string(),
        version: version.to_string(),
        dep_path: format!("{name}@{version}"),
        declared_dependencies_known: true,
        ..Default::default()
    };
    let mut holder = node("holder", "1.0.0");
    let own = |version: &str| BTreeMap::from([("react".to_string(), version.to_string())]);
    holder.dependencies = own("18.0.0");
    holder.declared_dependencies = own("^18.0.0");
    let mut existing = LockfileGraph::default();
    for pkg in [holder, node("react", "18.0.0"), node("react", "19.0.0")] {
        existing.packages.insert(pkg.dep_path.clone(), pkg);
    }
    let direct = [("holder", "1.0.0"), ("react", "19.0.0")];
    existing.importers.insert(
        ".".to_string(),
        direct
            .map(|(name, version)| DirectDep {
                name: name.to_string(),
                dep_path: format!("{name}@{version}"),
                dep_type: DepType::Production,
                specifier: Some(version.to_string()),
            })
            .into(),
    );
    let extensions = vec![crate::PackageExtension {
        selector: "holder@*".to_string(),
        peer_dependencies: [("react".to_string(), "*".to_string())].into(),
        ..Default::default()
    }];

    let installed = crate::resolve_lockfile_peers(
        existing.clone(),
        std::path::Path::new("."),
        &crate::PeerContextOptions::default(),
        false,
        &extensions,
        |_| {},
    );
    let client = Arc::new(aube_registry::client::RegistryClient::new(
        "http://127.0.0.1:0",
    ));
    let mut resolver = Resolver::new(client)
        .with_peer_hoisting(PeerHoisting::Npm)
        .with_dependency_policy(crate::DependencyPolicy {
            package_extensions: extensions,
            ..Default::default()
        });
    let mut manifest = PackageJson::default();
    let direct = direct.map(|(name, version)| (name.to_string(), version.to_string()));
    manifest.dependencies.extend(direct);
    let reused = resolver
        .resolve(&manifest, Some(&existing))
        .await
        .expect("every package comes from the lockfile");

    for (graph, from) in [(installed, "an install"), (reused, "a resolve")] {
        let holder = graph
            .packages
            .values()
            .find(|pkg| pkg.name == "holder")
            .unwrap_or_else(|| panic!("{from}: no holder: {:?}", graph.packages.keys()));
        let linked = graph
            .edge_target("react", &holder.dependencies["react"])
            .unwrap_or_else(|| panic!("{from}: the edge leads nowhere: {holder:?}"));
        assert_eq!(graph.packages[&linked].version, "18.0.0", "{from}");
        assert!(!holder.declares_peer("react"), "{from}: {holder:?}");
    }
}
