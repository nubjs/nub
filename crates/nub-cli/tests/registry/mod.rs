//! The offline test registry (`tests/registry/`), for the suites that install
//! packages from it. `NUB_TEST_REGISTRY` holds its URL, which
//! `source tests/registry/start.bash` sets.

use std::path::Path;
use std::process::Command;

fn test_registry() -> Option<String> {
    std::env::var("NUB_TEST_REGISTRY")
        .ok()
        .filter(|url| !url.is_empty() && url != "none")
}

/// The registry's URL, or `None` for a case that has to skip itself.
///
/// A skipped case reports a pass, so where the registry can run (CI and the
/// builder) a run without one fails, unless it says so with
/// `NUB_TEST_REGISTRY=none`. A developer machine can't run it, so there the
/// case just skips.
pub fn registry_or_skip() -> Option<String> {
    let registry = test_registry();
    if registry.is_none() {
        let start = "start one: (cd tests/registry && npm ci) && source tests/registry/start.bash";
        assert!(
            std::env::var_os("NUB_TEST_REGISTRY").is_some_and(|url| url == "none")
                || !nub_core::host_guard::disposable_host(),
            "this case needs the test registry, and without one it would pass without running; \
             {start}, or set NUB_TEST_REGISTRY=none to skip it"
        );
        eprintln!("skipping: no test registry; {start}");
    }
    registry
}

/// Point a `Command` at the registry, if there is one: writes a project
/// `.npmrc` and bypasses any inherited HTTP_PROXY for localhost (reqwest
/// honors NO_PROXY, without which a fleet proxy intercepts the loopback
/// request and returns 405).
pub fn apply_test_registry(cmd: &mut Command, dir: &Path) {
    let Some(registry) = test_registry() else {
        return;
    };
    // Merge the registry line into any existing .npmrc rather than overwriting
    // it: a test may pre-write settings that must be present at spawn time.
    let npmrc = dir.join(".npmrc");
    let existing = std::fs::read_to_string(&npmrc).unwrap_or_default();
    if !existing
        .lines()
        .any(|l| l.trim_start().starts_with("registry="))
    {
        let prefix = if existing.is_empty() || existing.ends_with('\n') {
            ""
        } else {
            "\n"
        };
        std::fs::write(&npmrc, format!("{existing}{prefix}registry={registry}\n")).unwrap();
    }
    cmd.env("NO_PROXY", "localhost,127.0.0.1")
        .env("no_proxy", "localhost,127.0.0.1");
}
