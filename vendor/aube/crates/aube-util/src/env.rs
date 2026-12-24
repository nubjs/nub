use std::path::PathBuf;

use crate::engine_context::EngineContext;
use crate::identity::embedder;

/// Whether a *branded* settings env-var alias (the tool-prefixed form like
/// `AUBE_NODE_LINKER`) should be read, given the active embedder's
/// [`read_branded_settings_env`](crate::identity::Embedder::read_branded_settings_env)
/// posture and [`env_prefix`](crate::identity::Embedder::env_prefix).
///
/// aube's settings table declares each branded env alias as `{PREFIX}_<NAME>`
/// alongside the neutral `npm_config_*` / `NPM_CONFIG_*` forms and a handful of
/// bare external vars (`CI`, `HTTP_PROXY`, `NODE_OPTIONS`, …). Two
/// embedder-fixed levers gate the *branded* surface only, composed in order:
///
/// 1. [`read_branded_settings_env`](crate::identity::Embedder::read_branded_settings_env)
///    — the on/off switch for the whole branded settings-env family. `true`
///    (standalone aube) honors it; `false` skips *every* tool-branded settings
///    alias regardless of prefix, for an embedder that exposes no branded env
///    surface for its settings.
/// 2. [`env_prefix`](crate::identity::Embedder::env_prefix) — *which* prefix is
///    the brand. When the family is honored, a branded alias is read only when
///    it is `{prefix}_…`; `None` likewise reads no branded settings env vars.
///
/// Standalone aube (`read_branded_settings_env = true`, `env_prefix =
/// Some("AUBE")`) thus reads every `AUBE_*` settings var exactly as before, and
/// nothing else changes. The neutral `npm_config_*` / `NPM_CONFIG_*` aliases and
/// the bare external vars are never the tool's brand and are always honored.
/// Standalone aube's settings table only ever emits its own `env_prefix` as the
/// branded prefix, so the brand family is exactly the `{prefix}_*` set.
pub fn branded_env_alias_enabled(alias: &str) -> bool {
    // npm-compat family — never the tool's brand, always honored.
    if alias.starts_with("npm_config_") || alias.starts_with("NPM_CONFIG_") {
        return true;
    }
    // pnpm-compat family (`pnpm_config_*` / `PNPM_CONFIG_*`). pnpm v11
    // reads its general settings from this env family, and an embedder
    // whose active package manager IS pnpm mirrors that — reading the
    // active PM's own env is faithful mirroring, not a brand leak. But
    // the family is pnpm-NAMED, so the pnpm-named-paths hard gate
    // applies: it rides the existing `read_branded_pnpm_config` posture
    // — on-by-default for standalone aube (which IS a pnpm-compatible
    // PM), gated to the pnpm-incumbent check under the nub profile. Under
    // a non-pnpm incumbent these vars are another tool's state and are
    // skipped —
    // and `looks_branded` would otherwise misclassify the lowercase
    // form as a neutral var and always read it, so the gate must live
    // here, ahead of that check.
    if alias.starts_with("pnpm_config_") || alias.starts_with("PNPM_CONFIG_") {
        return crate::engine_context().read_branded_pnpm_config;
    }
    // Bare external/neutral vars — not part of any tool's brand family.
    if !looks_branded(alias) {
        return true;
    }
    let id = embedder();
    // A branded-shaped alias. First the family on/off posture, then the prefix
    // match. An embedder that hides its branded settings-env surface
    // (`read_branded_settings_env = false`) skips every branded alias even when
    // it would match the active prefix.
    if !id.read_branded_settings_env {
        return false;
    }
    match id.env_prefix {
        Some(prefix) => alias
            .strip_prefix(prefix)
            .is_some_and(|rest| rest.starts_with('_')),
        None => false,
    }
}

/// True when `alias` is a form that CARRIES configuration — the npm-compat
/// family, its pnpm-compat sibling, or the active tool's own branded prefix —
/// rather than an ambient variable a setting merely observes.
///
/// An allow-list, deliberately: a settings entry may declare any external
/// variable it likes, so anything unrecognized has to read as ambient. A
/// deny-list gets this wrong in a way that is easy to miss — several settings
/// declare BOTH spellings of a proxy var (`HTTP_PROXY` and `http_proxy`), so
/// naming only the uppercase forms would hide one and surface the other.
///
/// Distinct from "may this be read": [`branded_env_alias_enabled`] answers
/// that and always honors ambient vars. This answers "is it *configuration*",
/// and the caller is config provenance reporting — `config get` / `config
/// list` surface the env tier, where a `ci=true` row would show up in every CI
/// run for a variable nobody authored as config. npm draws the line in the
/// same place: only its `npm_config_*` family becomes visible config.
pub fn is_config_env_alias(alias: &str) -> bool {
    const CONFIG_PREFIXES: &[&str] =
        &["npm_config_", "NPM_CONFIG_", "pnpm_config_", "PNPM_CONFIG_"];
    if CONFIG_PREFIXES.iter().any(|p| alias.starts_with(p)) {
        return true;
    }
    embedder().env_prefix.is_some_and(|prefix| {
        alias
            .strip_prefix(prefix)
            .is_some_and(|rest| rest.starts_with('_'))
    })
}

/// Does `alias` have the `<UPPER_PREFIX>_<NAME>` shape of a tool-branded env
/// var, as opposed to a bare external var (`CI`) or neutral proxy/Node var
/// (`HTTP_PROXY`, `NODE_OPTIONS`)? aube's settings table only ever emits its
/// own `env_prefix` as the branded prefix, so this just has to separate the
/// branded family from the recognized neutral vars.
fn looks_branded(alias: &str) -> bool {
    const NEUTRAL: &[&str] = &[
        "CI",
        "HTTP_PROXY",
        "HTTPS_PROXY",
        "NO_PROXY",
        "PROXY",
        "NODE_OPTIONS",
    ];
    if NEUTRAL.contains(&alias) {
        return false;
    }
    match alias.split_once('_') {
        Some((head, _)) if !head.is_empty() => head.chars().all(|c| c.is_ascii_uppercase()),
        _ => false,
    }
}

/// Read a tool-prefixed *non-settings, non-user-facing* env toggle through the
/// active embedder's [`env_prefix`](crate::identity::Embedder::env_prefix). For
/// standalone aube (`Some("AUBE")`) `embedder_env("DISABLE_CLONEDIR")` reads
/// `AUBE_DISABLE_CLONEDIR`; for an embedder with `env_prefix = None` (a host
/// that exposes no branded debug surface) it reads nothing and returns `None`,
/// so no branded debug/perf/diag toggle leaks under the embedding host's brand.
///
/// This is for the dev/debug/perf-bisect/diagnostic toggles that are NOT
/// user-facing config — `AUBE_DISABLE_*`, `AUBE_DIAG_*`, `AUBE_CAS_*`,
/// `AUBE_INTERNAL_*`, `AUBE_BENCH_*`, the self-update endpoints, … User-facing
/// config knobs go through [`config_env`] instead, and settings-table branded
/// aliases through [`branded_env_alias_enabled`]. Additive and no-op for
/// standalone aube: an embedder that registers nothing reads exactly the
/// `AUBE_*` forms it read before.
pub fn embedder_env(suffix: &str) -> Option<std::ffi::OsString> {
    let prefix = embedder().env_prefix?;
    std::env::var_os(format!("{prefix}_{suffix}"))
}

/// Read one of the tool's *first-class config* env knobs through the active
/// embedder's [`config_env_prefix`](crate::identity::Embedder::config_env_prefix).
/// For standalone aube (`Some("AUBE")`) `config_env("CACHE_DIR")` reads
/// `AUBE_CACHE_DIR`; for an embedder with `config_env_prefix = Some("NUB")` it
/// reads `NUB_CACHE_DIR`. `None` reads nothing.
///
/// This is the deliberate, minimal exception to the debug-toggle gate: the
/// handful of knobs a host legitimately wants under its OWN brand — the cache
/// dir, the fetch concurrency, the primer TTL — rather than hidden. Distinct
/// from [`embedder_env`]: that family vanishes under an embedder with no
/// `env_prefix`; this family follows the host's `config_env_prefix`, so a host
/// reads its own brand for exactly these knobs and the branded `AUBE_*` form is
/// never read under it.
pub fn config_env(suffix: &str) -> Option<std::ffi::OsString> {
    let prefix = embedder().config_env_prefix?;
    std::env::var_os(format!("{prefix}_{suffix}"))
}

/// Read one of the diagnostics layer's toggles through the active embedder's
/// [`diag_env_prefix`](crate::identity::Embedder::diag_env_prefix). For
/// standalone aube (`Some("AUBE")`) `diag_env("DIAG_FILE")` reads
/// `AUBE_DIAG_FILE`; for an embedder with `diag_env_prefix = Some("NUB")` it
/// reads `NUB_DIAG_FILE`. `None` reads nothing.
///
/// Distinct from [`embedder_env`]: that family follows the broad `env_prefix`
/// and carries aube's whole internal `{env_prefix}_*` toggle surface (~30
/// `DISABLE_*`/`CAS_*`/`INTERNAL_*` knobs), whereas this routes ONLY the
/// `DIAG_*` knobs and `BENCH_PHASES_FILE` through their own prefix — so a host
/// can expose the diagnostics layer under its own brand without inheriting the
/// rest. Default-preserving: standalone aube sets `diag_env_prefix` to its
/// `env_prefix`, so these reads resolve to exactly the `AUBE_*` forms they did
/// when this family lived on `embedder_env`.
pub fn diag_env(suffix: &str) -> Option<std::ffi::OsString> {
    let prefix = embedder().diag_env_prefix?;
    std::env::var_os(format!("{prefix}_{suffix}"))
}

/// Parse a primer-TTL env value into an *override* of the embedder's default.
///
/// Returns:
/// - `None` — the value is unset/empty/unrecognized; the caller keeps the
///   embedder's `primer_ttl` default.
/// - `Some(None)` — an explicit *unlimited* TTL (`0`, `unlimited`, `inf`,
///   `infinite`, `never`); the primer never expires.
/// - `Some(Some(d))` — a finite duration, e.g. `30d`, `720h`, `45m`, `90s`.
///
/// A bare integer with no unit is read as *seconds* (so `0` → unlimited, any
/// other bare number → that many seconds). Units: `s` seconds, `m` minutes,
/// `h` hours, `d` days, `w` weeks. Case-insensitive, surrounding whitespace
/// trimmed. An unparseable value falls through to `None` (embedder default) —
/// a typo never silently disables or un-disables the primer.
pub fn parse_primer_ttl(value: Option<&str>) -> Option<Option<std::time::Duration>> {
    use std::time::Duration;
    let raw = value?.trim();
    if raw.is_empty() {
        return None;
    }
    let lower = raw.to_ascii_lowercase();
    if matches!(
        lower.as_str(),
        "0" | "unlimited" | "inf" | "infinite" | "never"
    ) {
        return Some(None);
    }
    // Split a trailing alphabetic unit off the leading numeric magnitude.
    let split = raw.find(|c: char| !c.is_ascii_digit()).unwrap_or(raw.len());
    let (num, unit) = raw.split_at(split);
    let n: u64 = num.parse().ok()?;
    let secs = match unit.trim().to_ascii_lowercase().as_str() {
        "" | "s" | "sec" | "secs" | "second" | "seconds" => n,
        "m" | "min" | "mins" | "minute" | "minutes" => n.checked_mul(60)?,
        "h" | "hr" | "hrs" | "hour" | "hours" => n.checked_mul(3600)?,
        "d" | "day" | "days" => n.checked_mul(86_400)?,
        "w" | "wk" | "wks" | "week" | "weeks" => n.checked_mul(604_800)?,
        _ => return None,
    };
    Some(Some(Duration::from_secs(secs)))
}

/// Whether this runs in CI. Where `CI` is set to anything, it decides that alone, and
/// `false` says no. Otherwise a pnpm project goes by the variables its pnpm looks at. The
/// `ci-info` package has these rules, which npm, pnpm, and Yarn 4 ask.
pub fn is_ci() -> bool {
    let is_set = |name: &str| std::env::var_os(name).is_some_and(|value| !value.is_empty());
    match std::env::var_os("CI").filter(|value| !value.is_empty()) {
        Some(value) => value != "false",
        None => {
            let engine = crate::engine_context();
            engine.vendor_variables_mean_ci && ci_variables(&engine).any(is_set)
        }
    }
}

/// The variables besides `CI` that mean CI to the project's pnpm. Each release ships a
/// `ci-info` with a list of its own. The lists only grew, but for two services that are
/// gone. pnpm 12.0 to 12.6 had a shorter one, and 12.7 went back to these.
fn ci_variables(engine: &EngineContext) -> impl Iterator<Item = &'static str> {
    let has_4_4 = engine.pnpm_reaches((11, 0, 0));
    let has_4_5 = engine.pnpm_has_change((28, 12), (20, 0));
    let lists = [
        Some(CI_VARIABLES),
        has_4_4.then_some(CI_VARIABLES_SINCE_4_4),
        has_4_5.then_some(CI_VARIABLES_SINCE_4_5),
    ];
    lists.into_iter().flatten().flatten().copied()
}

/// `ci-info` 3.9, in pnpm 9 and 10: what several services set, then a name for each
/// service.
const CI_VARIABLES: &[&str] = &[
    "BUILD_ID",
    "BUILD_NUMBER",
    "CI_APP_ID",
    "CI_BUILD_ID",
    "CI_BUILD_NUMBER",
    "CI_NAME",
    "CONTINUOUS_INTEGRATION",
    "RUN_ID",
    "AC_APPCIRCLE",
    "APPCENTER_BUILD_ID",
    "APPVEYOR",
    "bamboo_planKey",
    "BITBUCKET_COMMIT",
    "BITRISE_IO",
    "BUDDY_WORKSPACE_ID",
    "BUILDER_OUTPUT",
    "BUILDKITE",
    "CF_BUILD_ID",
    "CI_XCODE_PROJECT",
    "CIRCLECI",
    "CIRRUS_CI",
    "CM_BUILD_ID",
    "CODEBUILD_BUILD_ARN",
    "DRONE",
    "DSARI",
    "EAS_BUILD",
    "GERRIT_PROJECT",
    "GITHUB_ACTIONS",
    "GITLAB_CI",
    "GO_PIPELINE_LABEL",
    "HARNESS_BUILD_ID",
    "HUDSON_URL",
    "LAYERCI",
    "MAGNUM",
    "NETLIFY",
    "NEVERCODE",
    "NOW_BUILDER",
    "RELEASE_BUILD_ID",
    "RENDER",
    "SAILCI",
    "SCREWDRIVER",
    "SEMAPHORE",
    "STRIDER",
    "TEAMCITY_VERSION",
    "TF_BUILD",
    "TRAVIS",
    "VERCEL",
    "XCS",
];

/// Added up to `ci-info` 4.4, in pnpm 11.
const CI_VARIABLES_SINCE_4_4: &[&str] = &[
    "AGOLA_GIT_REF",
    "ALPIC_HOST",
    "CF_PAGES",
    "EARTHLY_CI",
    "GITEA_ACTIONS",
    "PROW_JOB_ID",
    "VELA",
    "WORKERS_CI",
];

/// Added in `ci-info` 4.5, in pnpm 11.28.12 and 12.20.
const CI_VARIABLES_SINCE_4_5: &[&str] = &["CAPAWESOME_CLOUD", "RWX"];

/// The process environment as text pairs, leaving out any name or value that
/// is not UTF-8. `std::env::vars` panics on such a pair, and a shell can hold
/// one (a `NODE_OPTIONS` with a stray byte), so every read of the whole
/// environment for settings goes through here; `clippy.toml` refuses the std
/// call. No setting parses from bytes that are not text, and children still
/// inherit the pair from the real environment.
pub fn utf8_vars() -> Vec<(String, String)> {
    std::env::vars_os()
        .filter_map(|(name, value)| Some((name.into_string().ok()?, value.into_string().ok()?)))
        .collect()
}

pub fn home_dir() -> Option<PathBuf> {
    if let Some(h) = std::env::var_os("HOME") {
        return Some(h.into());
    }
    #[cfg(windows)]
    if let Some(h) = std::env::var_os("USERPROFILE") {
        return Some(h.into());
    }
    None
}

fn non_empty_path_var(key: &str) -> Option<PathBuf> {
    std::env::var(key)
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
}

pub fn xdg_config_home() -> Option<PathBuf> {
    non_empty_path_var("XDG_CONFIG_HOME")
}

pub fn xdg_data_home() -> Option<PathBuf> {
    non_empty_path_var("XDG_DATA_HOME")
}

/// Every reader of the variable goes through here, so that they and nub-core's
/// `cache_dir()` name one directory, whatever the value: relative, with `..` in it, or
/// ending in a space.
pub fn xdg_cache_home() -> Option<PathBuf> {
    std::env::var_os("XDG_CACHE_HOME")
        .filter(|path| !path.is_empty())
        .map(|path| resolve_against_cwd(path.into()))
}

/// `path.resolve(path)`: absolute, with each `..` taking the name before it, whatever
/// that name links to.
fn resolve_against_cwd(path: PathBuf) -> PathBuf {
    crate::path::normalize_lexical(&std::path::absolute(&path).unwrap_or(path))
}

/// Read `%LOCALAPPDATA%` (the Windows per-user, machine-local app-data
/// root, e.g. `C:\Users\me\AppData\Local`). Empty/whitespace values are
/// treated as unset. pnpm's directory layout uses this as the base for
/// its config / cache / data / state dirs on Windows when no XDG
/// override is present; mirror that here so [`PnpmConfigRoots`] resolves
/// to the same place pnpm itself does.
pub fn local_app_data() -> Option<PathBuf> {
    non_empty_path_var("LOCALAPPDATA")
}

/// What pnpm looks its config directory up by. Tests pin each of them, so that no
/// developer's environment decides a fixture's place, nor a fixture's file lands in
/// their real profile (nub#605).
#[derive(Debug, Clone, Default)]
pub struct PnpmConfigRoots {
    /// `$PNPM_CONFIG_HOME`, the directory itself.
    pub config_home: Option<PathBuf>,
    pub xdg_config_home: Option<PathBuf>,
    pub home: Option<PathBuf>,
    /// `%LOCALAPPDATA%`, which only Windows looks at.
    pub local_app_data: Option<PathBuf>,
}

impl PnpmConfigRoots {
    /// The process environment, as the project's pnpm reads it: 12.23.0 brought
    /// `PNPM_CONFIG_HOME`, and earlier releases pass it over.
    pub fn from_env() -> Self {
        let reads_config_home = crate::engine_context().pnpm_reaches((12, 23, 0));
        Self {
            config_home: non_empty_path_var("PNPM_CONFIG_HOME").filter(|_| reads_config_home),
            xdg_config_home: xdg_config_home(),
            home: home_dir(),
            local_app_data: local_app_data(),
        }
    }

    /// pnpm's per-user *config* directory, the one with its global `config.yaml`
    /// (pnpm v11) and `auth.ini`, as `default_config_dir` in pnpm 12's
    /// `config/src/defaults.rs` finds it:
    ///
    /// 1. `$PNPM_CONFIG_HOME`;
    /// 2. `$XDG_CONFIG_HOME/pnpm` (every OS);
    /// 3. macOS → `~/Library/Preferences/pnpm`;
    /// 4. Windows → `%LOCALAPPDATA%\pnpm\config`;
    /// 5. otherwise `~/.config/pnpm`.
    ///
    /// Only the branches that join against a home need one: pnpm asks for it there
    /// and not up front, so a Windows machine with neither `HOME` nor `USERPROFILE`
    /// has a config directory too. `None` when no root is there at all.
    pub fn dir(&self) -> Option<PathBuf> {
        if let Some(config_home) = &self.config_home {
            return Some(config_home.clone());
        }
        if let Some(xdg) = &self.xdg_config_home {
            return Some(xdg.join("pnpm"));
        }
        if cfg!(windows)
            && let Some(local) = &self.local_app_data
        {
            return Some(local.join("pnpm").join("config"));
        }
        let home = self.home.as_ref()?;
        Some(if cfg!(target_os = "macos") {
            home.join("Library").join("Preferences").join("pnpm")
        } else {
            home.join(".config").join("pnpm")
        })
    }
}

#[cfg(test)]
mod pnpm_config_dir_tests {
    use super::*;

    /// Each root alone, and each beside every one it wins over.
    #[test]
    fn every_root_moves_the_directory_in_pnpms_order() {
        let (own, xdg, home) = ("/own", "/xdg", "/home/tester");
        let local = "/local/app/data";
        let in_home = match cfg!(target_os = "macos") {
            true => "/home/tester/Library/Preferences/pnpm",
            false => "/home/tester/.config/pnpm",
        };
        let in_local = cfg!(windows).then_some("/local/app/data/pnpm/config");
        for ([config_home, xdg_config_home, home, local_app_data], expected) in [
            ([own, xdg, home, local], Some("/own")),
            ([own, "", "", ""], Some("/own")),
            (["", xdg, home, local], Some("/xdg/pnpm")),
            (["", xdg, "", ""], Some("/xdg/pnpm")),
            (["", "", home, local], in_local.or(Some(in_home))),
            (["", "", home, ""], Some(in_home)),
            (["", "", "", local], in_local),
            (["", "", "", ""], None),
        ] {
            let root = |path: &str| (!path.is_empty()).then(|| PathBuf::from(path));
            let roots = PnpmConfigRoots {
                config_home: root(config_home),
                xdg_config_home: root(xdg_config_home),
                home: root(home),
                local_app_data: root(local_app_data),
            };
            assert_eq!(roots.dir(), expected.map(PathBuf::from), "{roots:?}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_pnpm_knows_the_ci_services_that_its_release_lists() {
        for (declared, gitea, rwx) in [
            (None, true, true),
            (Some("9.15.9"), false, false),
            (Some("10.34.10"), false, false),
            (Some("^10.2.0"), false, false),
            (Some("11.0.0"), true, false),
            (Some("11.28.11"), true, false),
            (Some("11.28.12"), true, true),
            (Some("12.19.0"), true, false),
            (Some("12.20.0"), true, true),
        ] {
            let engine = EngineContext {
                declared_pnpm: declared.and_then(aube_semver::Range::parse),
                ..EngineContext::default()
            };
            let known = |name| ci_variables(&engine).any(|listed| listed == name);
            assert!(known("TF_BUILD") && known("BUILD_ID"), "{declared:?}");
            assert_eq!(known("GITEA_ACTIONS"), gitea, "{declared:?}");
            assert_eq!(known("RWX"), rwx, "{declared:?}");
        }
    }

    /// nub-core's `cache_dir()` and `runtime/cache-root.cjs` read the same list.
    #[test]
    fn a_relative_cache_home_resolves_as_the_shared_vectors_say() {
        let vectors: serde_json::Value = serde_json::from_str(include_str!(
            "../../../../../crates/nub-core/src/node/cache_root_vectors.json"
        ))
        .unwrap();
        let cwd = std::env::current_dir().unwrap();
        let cwd = cwd.to_str().unwrap();
        let platform = if cfg!(windows) { "win32" } else { "posix" };
        for case in vectors["resolved"].as_array().unwrap() {
            if case["platform"] != platform {
                continue;
            }
            let fill = |key: &str| {
                let text = case[key].as_str().unwrap();
                text.replace("{cwd}", cwd).replace("{drive}", &cwd[..2])
            };
            let root = resolve_against_cwd(fill("XDG_CACHE_HOME").into()).join("nub");
            assert_eq!(root, PathBuf::from(fill("root")), "{case}");
        }
    }

    /// Under the default (AUBE) profile — `env_prefix = Some("AUBE")` — every
    /// settings env alias aube's table declares is honored: the branded
    /// `AUBE_*` form, the neutral `npm_config_*` / `NPM_CONFIG_*` forms, and
    /// the bare external vars. This is the standalone-neutrality contract for
    /// the env-prefix gate: a binary that registers no profile reads exactly
    /// what aube read before the gate existed.
    #[test]
    fn aube_profile_honors_every_settings_env_family() {
        // Branded family (the tool's own prefix).
        assert!(branded_env_alias_enabled("AUBE_NODE_LINKER"));
        assert!(branded_env_alias_enabled("AUBE_NO_LOCK"));
        assert!(branded_env_alias_enabled("AUBE_LINK_CONCURRENCY"));
        // npm-compat family — never gated.
        assert!(branded_env_alias_enabled("npm_config_node_linker"));
        assert!(branded_env_alias_enabled("NPM_CONFIG_NODE_LINKER"));
        // Bare external / neutral vars — never gated.
        assert!(branded_env_alias_enabled("CI"));
        assert!(branded_env_alias_enabled("HTTP_PROXY"));
        assert!(branded_env_alias_enabled("NODE_OPTIONS"));
    }

    /// Under the default (AUBE) profile — `env_prefix = Some("AUBE")`,
    /// `config_env_prefix = Some("AUBE")` — both helpers compose the prefix onto
    /// the suffix and read the resulting `AUBE_*` var. This is the
    /// standalone-neutrality contract: a binary that registers no profile reads
    /// exactly the `AUBE_*` forms it read before the helpers existed. Tests run
    /// serially (`RUST_TEST_THREADS=1`) and restore the prior value so they
    /// don't bleed into the next test.
    ///
    /// The `None`-prefix branch (an embedder that hides a family → the helper
    /// returns `None`) can't be exercised here without `set_embedder`, which
    /// would flip the process-global fallback the default-profile tests rely on;
    /// it's covered by the `embedder_env_brand_gate` integration test, which
    /// registers a real non-aube profile in its own process.
    #[test]
    fn embedder_and_config_env_read_aube_prefixed_under_default_profile() {
        // RAII guard so a panic in `f()` still restores the prior value —
        // a bare restore-after-`f()` would leak the var on panic and flake
        // the next serial test.
        struct EnvGuard {
            key: String,
            prev: Option<std::ffi::OsString>,
        }
        impl Drop for EnvGuard {
            fn drop(&mut self) {
                // SAFETY: tests run serially via RUST_TEST_THREADS=1.
                unsafe {
                    match &self.prev {
                        Some(v) => std::env::set_var(&self.key, v),
                        None => std::env::remove_var(&self.key),
                    }
                }
            }
        }
        fn with_var<F: FnOnce()>(key: &str, value: &str, f: F) {
            let _guard = EnvGuard {
                key: key.to_string(),
                prev: std::env::var_os(key),
            };
            // SAFETY: tests run serially via RUST_TEST_THREADS=1.
            unsafe { std::env::set_var(key, value) };
            f();
        }

        with_var("AUBE_DISABLE_CLONEDIR", "1", || {
            assert_eq!(
                embedder_env("DISABLE_CLONEDIR").as_deref(),
                Some(std::ffi::OsStr::new("1")),
            );
        });
        with_var("AUBE_CACHE_DIR", "/tmp/x", || {
            assert_eq!(
                config_env("CACHE_DIR").as_deref(),
                Some(std::ffi::OsStr::new("/tmp/x")),
            );
        });
        // The diag family defaults to `env_prefix` under AUBE, so `diag_env`
        // reads exactly the `AUBE_DIAG_*` forms it read when these knobs lived
        // on `embedder_env` — the default-preserving contract for the carve-out.
        with_var("AUBE_DIAG_FILE", "/tmp/d.jsonl", || {
            assert_eq!(
                diag_env("DIAG_FILE").as_deref(),
                Some(std::ffi::OsStr::new("/tmp/d.jsonl")),
            );
        });
        with_var("AUBE_BENCH_PHASES_FILE", "/tmp/p.json", || {
            assert_eq!(
                diag_env("BENCH_PHASES_FILE").as_deref(),
                Some(std::ffi::OsStr::new("/tmp/p.json")),
            );
        });
    }

    /// `parse_primer_ttl` distinguishes the three outcomes the gate needs:
    /// unset/typo → keep the embedder default (`None`); explicit-unlimited →
    /// `Some(None)`; a unit'd duration → `Some(Some(d))`. A bare integer is
    /// seconds, and `0` is the unlimited sentinel, not a zero-second TTL.
    #[test]
    fn parse_primer_ttl_classifies_unlimited_finite_and_default() {
        use std::time::Duration;
        // Unset / empty / unrecognized → embedder default.
        assert_eq!(parse_primer_ttl(None), None);
        assert_eq!(parse_primer_ttl(Some("")), None);
        assert_eq!(parse_primer_ttl(Some("   ")), None);
        assert_eq!(parse_primer_ttl(Some("garbage")), None);
        assert_eq!(parse_primer_ttl(Some("30x")), None); // unknown unit
        // Explicit unlimited.
        assert_eq!(parse_primer_ttl(Some("0")), Some(None));
        assert_eq!(parse_primer_ttl(Some("unlimited")), Some(None));
        assert_eq!(parse_primer_ttl(Some("INF")), Some(None));
        assert_eq!(parse_primer_ttl(Some("never")), Some(None));
        // Finite durations.
        assert_eq!(
            parse_primer_ttl(Some("90")),
            Some(Some(Duration::from_secs(90)))
        );
        assert_eq!(
            parse_primer_ttl(Some("45m")),
            Some(Some(Duration::from_secs(45 * 60)))
        );
        assert_eq!(
            parse_primer_ttl(Some("720h")),
            Some(Some(Duration::from_secs(720 * 3600)))
        );
        assert_eq!(
            parse_primer_ttl(Some("30d")),
            Some(Some(Duration::from_secs(30 * 86_400)))
        );
        assert_eq!(
            parse_primer_ttl(Some(" 2w ")),
            Some(Some(Duration::from_secs(2 * 604_800)))
        );
        // 30d and 720h are the same window.
        assert_eq!(
            parse_primer_ttl(Some("30d")),
            parse_primer_ttl(Some("720h"))
        );
    }

    /// The pnpm-compat env family (`pnpm_config_*` / `PNPM_CONFIG_*`) is
    /// pnpm-NAMED, so the pnpm-named-paths hard gate applies: it rides the
    /// existing `read_branded_pnpm_config` posture — on-by-default for
    /// standalone aube, gated to the pnpm-incumbent check under the nub
    /// profile (`engine_context().read_branded_pnpm_config`). Flips the
    /// process-global engine context and restores it; the suite runs
    /// serially via `RUST_TEST_THREADS=1`, so the temporary flip can't
    /// bleed into a sibling test.
    ///
    /// Note the lowercase form would otherwise read as a *neutral* var
    /// (its head `pnpm` isn't all-uppercase), so without the explicit
    /// gate it would be honored unconditionally — this guards that the
    /// gate, not `looks_branded`, decides the pnpm family.
    #[test]
    fn pnpm_config_env_family_gated_on_pnpm_incumbent() {
        let restore = crate::engine_context().read_branded_pnpm_config;

        crate::update_engine_context(|c| c.read_branded_pnpm_config = true);
        assert!(branded_env_alias_enabled("pnpm_config_node_linker"));
        assert!(branded_env_alias_enabled("PNPM_CONFIG_NODE_LINKER"));

        crate::update_engine_context(|c| c.read_branded_pnpm_config = false);
        assert!(
            !branded_env_alias_enabled("pnpm_config_node_linker"),
            "lowercase pnpm_config_* must be skipped under a non-pnpm incumbent"
        );
        assert!(
            !branded_env_alias_enabled("PNPM_CONFIG_NODE_LINKER"),
            "uppercase PNPM_CONFIG_* must be skipped under a non-pnpm incumbent"
        );
        // The npm-compat family is never gated on the incumbent.
        assert!(branded_env_alias_enabled("npm_config_node_linker"));
        assert!(branded_env_alias_enabled("NPM_CONFIG_NODE_LINKER"));

        crate::update_engine_context(|c| c.read_branded_pnpm_config = restore);
    }

    /// `looks_branded` separates the tool-branded `<UPPER>_<NAME>` shape from
    /// the recognized neutral/external vars, so the `None`-prefix embedder
    /// skips exactly the branded family and nothing else.
    #[test]
    fn looks_branded_distinguishes_brand_from_neutral() {
        assert!(looks_branded("AUBE_NODE_LINKER"));
        assert!(looks_branded("FOO_BAR")); // any UPPER-prefixed var reads as branded
        assert!(!looks_branded("CI"));
        assert!(!looks_branded("HTTP_PROXY"));
        assert!(!looks_branded("NODE_OPTIONS"));
        assert!(!looks_branded("npm_config_node_linker")); // lowercase head
    }
}
