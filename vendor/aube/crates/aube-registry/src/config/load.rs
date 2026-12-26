use aube_util::env::PnpmConfigRoots;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, OnceLock};

use super::apply::inherited_npmrc_value;
use super::env::{bun_env_entries_from, bun_env_entries_from_std, npm_config_env_entries_from};
use super::npmrc::{parse_npmrc, parse_npmrc_untrusted};
use super::replace_host::ReplaceRegistryHost;
use super::saved_logins::{LoginRegistries, SavedLogins};
use super::types::{NpmConfig, NpmrcSource};
use super::yarnrc;
use aube_settings::Heir;

/// Whether pnpm's global `auth.ini` and `config.yaml` are read, both in
/// [`PnpmConfigRoots::dir`]. They are user-scope files, so the gate is
/// `read_pnpm_global_config` and not the project's `read_branded_pnpm_config`;
/// Nub opens it only under a provable pnpm 11 or later. The `.npmrc` and
/// `npmrcAuthFile` sources are unaffected.
fn reads_pnpm_global_config() -> bool {
    aube_util::engine_context().read_pnpm_global_config
}

/// pnpm 11's `.npmrc` key allowlist (`isNpmrcReadableKey`, pnpm
/// `config/reader/src/localConfig.ts:189-198`): under a pnpm-11 incumbent a
/// project/user `.npmrc` contributes ONLY auth/registry/network keys to the
/// settings view; every layout/behavior key is dropped (its home is
/// `pnpm-workspace.yaml`/`config.yaml`). Matched on the key exactly as pnpm
/// spells it — note `no-proxy` (hyphen) is allowlisted while npm's `noproxy`
/// is not.
pub fn is_pnpm11_npmrc_readable_key(key: &str) -> bool {
    key.starts_with('@')
        || key.starts_with("//")
        || matches!(
            key,
            // NPM_AUTH_SETTINGS
            "ca" | "cafile" | "cert" | "key" | "registry" | "_auth" | "_authToken" | "_password"
            | "email" | "username"
            // NETWORK_INI_KEYS
            | "https-proxy" | "proxy" | "no-proxy" | "http-proxy" | "local-address" | "strict-ssl"
        )
}

/// Apply pnpm 11's `.npmrc` settings allowlist when the embedder profile
/// requests it ([`aube_util::EngineContext::npmrc_settings_allowlist`]), and leave
/// out [`aube_util::EngineContext::pnpm_only_settings`]; otherwise return the
/// entries untouched — the open key space that is standalone aube's default
/// (pnpm ≤10 / npm semantics). Gates the settings-facing `.npmrc` readers only;
/// the registry-client auth track walks `.npmrc` on its own path and keeps every
/// auth key regardless, so this never affects auth resolution.
fn apply_npmrc_settings_allowlist(mut entries: Vec<(String, String)>) -> Vec<(String, String)> {
    entries.retain(|(key, _)| npmrc_setting_counts(key));
    entries
}

/// Whether `key` counts in this project's `.npmrc` files, as
/// `aube_manifest::workspace::yaml_setting_counts` says it of the workspace yaml. What
/// writes a setting asks this too, so it never lands where nothing reads it.
pub fn npmrc_setting_counts(key: &str) -> bool {
    if aube_settings::is_pnpm_only_npmrc_key(key) {
        return false;
    }
    let ctx = aube_util::engine_context();
    // The allowlist drops layout keys only because pnpm 11 takes them from the
    // workspace YAML instead. An embedder that also refuses the YAML as a
    // layout source (`read_layout_from_workspace_yaml = false`) would otherwise
    // be left with no config file at all for its own layout axis, so the two
    // postures move together.
    !ctx.npmrc_settings_allowlist
        || is_read_from_pnpm11_npmrc(key, !ctx.read_layout_from_workspace_yaml)
        || is_npmrc_auth_file_key(key)
}

/// The registry client looks this one up in each `.npmrc` as it stands, under every pnpm.
fn is_npmrc_auth_file_key(key: &str) -> bool {
    matches!(key, "npmrcAuthFile" | "npmrc-auth-file")
}

/// Whether a pnpm 11 project's `.npmrc` sets `key`: one of pnpm's allowlist, a
/// setting that no pnpm has, which the allowlist has no say over, or the layout
/// where `keep_layout` holds.
pub fn is_read_from_pnpm11_npmrc(key: &str, keep_layout: bool) -> bool {
    is_pnpm11_npmrc_readable_key(key)
        || aube_settings::is_not_in_pnpm_npmrc_key(key)
        || (keep_layout && aube_settings::is_layout_npmrc_key(key))
}

impl NpmConfig {
    /// Load config by reading npmrc-style sources in priority order:
    /// builtin, global, user, project, auth sidecars, supported incumbent
    /// adapters, environment.
    ///
    /// Higher-precedence sources override lower-precedence values. Shares file
    /// discovery with [`load_npmrc_entries`] so the registry client and
    /// the generic settings resolver (`aube_cli::settings_values`) can
    /// never disagree on precedence.
    pub fn load(project_dir: &Path) -> Self {
        let env: Vec<(String, String)> = std::env::vars_os()
            .filter_map(|(k, v)| Some((k.into_string().ok()?, v.into_string().ok()?)))
            .collect();
        Self::load_with_env(project_dir, &env)
    }

    /// Test-only loader that reads `project_dir/.npmrc` with a
    /// tempdir pinned as the user's `$HOME` and no env-var merge, so
    /// the developer's real `~/.npmrc` and `NPM_CONFIG_*` vars can't
    /// bleed into assertions. Returns a config seeded the same way
    /// [`NpmConfig::load`] does (npmjs default registry, builtin `@jsr`
    /// scope), so assertions that pin `.registry` or scoped lookups
    /// behave the same as they would on a fresh user machine.
    ///
    /// Keep the `TempDir` binding alive inside the function scope:
    /// `load_npmrc_entries_with_home` reads the files synchronously
    /// and returns before the tempdir drops, so callers don't need to
    /// juggle the handle themselves.
    #[cfg(test)]
    pub(crate) fn load_isolated(project_dir: &Path) -> Self {
        let home = tempfile::tempdir().expect("tempdir for isolated config load");
        let mut config = Self {
            registry: "https://registry.npmjs.org/".to_string(),
            ..Default::default()
        };
        config.apply(load_npmrc_entries_with_home(
            Some(home.path()),
            None,
            project_dir,
            None,
        ));
        config.apply_builtin_scoped_defaults();
        config
    }

    /// Same as [`NpmConfig::load`] but takes a captured env snapshot
    /// instead of reading `std::env` directly. Tests that assert on
    /// file-only behavior pass an empty slice so `npm_config_*` vars
    /// leaking from the developer's shell can't perturb the result.
    pub(crate) fn load_with_env(project_dir: &Path, env: &[(String, String)]) -> Self {
        let mut config = Self {
            registry: "https://registry.npmjs.org/".to_string(),
            replace_registry_host: if aube_util::engine_context().replaces_registry_host {
                ReplaceRegistryHost::parse("npmjs")
            } else {
                ReplaceRegistryHost::Never
            },
            ..Default::default()
        };
        // Feed tagged entries so `apply_tagged` can reject
        // high-privilege settings sourced from untrusted locations.
        config.apply_tagged(Self::tagged_entries(project_dir, env));
        // Env vars fill in any proxy fields the .npmrc didn't set.
        // npm/pnpm/curl all check both the upper- and lowercase forms.
        config.apply_proxy_env();
        config.apply_builtin_scoped_defaults();
        config
    }

    /// Everything [`Self::load_with_env`] applies, lowest precedence first.
    fn tagged_entries(
        project_dir: &Path,
        env: &[(String, String)],
    ) -> Vec<(NpmrcSource, String, String)> {
        let auth_ini = pnpm_auth_ini(&PnpmConfigRoots::from_env());
        let home = npmrc_home();
        // `NPM_CONFIG_USERCONFIG` / `npm_config_userconfig` move the
        // user-level `.npmrc` off the default `$HOME/.npmrc`. npm and
        // pnpm both honor this for XDG layouts and CI secret mounts.
        // Resolve once from the captured env slice and pass it to the
        // loader so tests that drive `load_with_env` can exercise the
        // same code path without mutating process-wide env.
        let user_rc_override = userconfig_override_from_env(env, home.as_deref());
        // System/admin-scoped npmrc (builtin < global), resolved from the
        // same captured env slice so this stays hermetic for tests.
        let global_paths = resolve_global_npmrc_paths(|name| {
            env.iter().find(|(k, _)| k == name).map(|(_, v)| v.clone())
        });
        let tagged = load_npmrc_entries_tagged_with_globals(
            home.as_deref(),
            auth_ini.as_deref(),
            project_dir,
            user_rc_override.as_deref(),
            &global_paths,
        );
        let mut tagged = merge_yarnrc_tagged_entries(tagged, home.as_deref(), project_dir);
        // In pnpm both yamls beat every `.npmrc`. Only the user's own one expands
        // `${VAR}`: the other is committed, as a project's `.npmrc` is.
        let global_yaml = load_global_config_yaml();
        let users = |(key, value)| (NpmrcSource::PnpmConfigYaml, key, value);
        tagged.extend(yaml_entries(&global_yaml).into_iter().map(users));
        let workspace_yaml = workspace_yaml_entries(project_dir).into_iter();
        tagged.extend(workspace_yaml.map(|(k, v)| (NpmrcSource::WorkspaceYaml, k, v)));
        if aube_util::engine_context().read_yarn_config {
            tagged.extend(
                yarnrc::yarn_env_entries_from(env)
                    .into_iter()
                    .map(|(k, v)| (NpmrcSource::Env, k, v)),
            );
        }
        // `npm_config_*` / `NPM_CONFIG_*` env vars beat file config in
        // npm/pnpm. Apply them after `.npmrc` so last-write-wins gives
        // env the higher slot, and tag them as `Env` so
        // subprocess-settings gating still trusts them.
        tagged.extend(
            npm_config_env_entries_from(env)
                .into_iter()
                .map(|(k, v)| (NpmrcSource::Env, k, v)),
        );
        // Bun's `BUN_CONFIG_REGISTRY` / `BUN_CONFIG_TOKEN` outrank the
        // `npm_config_*` registry/token, so append them last (last-write-wins).
        if aube_util::engine_context().read_bun_config {
            tagged.extend(
                bun_env_entries_from(env)
                    .into_iter()
                    .map(|(k, v)| (NpmrcSource::Env, k, v)),
            );
        }
        let of_file = SavedLogins::from_yaml(&global_yaml).unwrap_or_default();
        let of_env = SavedLogins::from_env(env).unwrap_or_default();
        let set = (tagged.iter()).map(|(_, key, url)| (key.as_str(), url.as_str()));
        let registries = LoginRegistries::new(&of_file, &of_env, set);
        let envs = |(key, value)| (NpmrcSource::Env, key, value);
        tagged.splice(0..0, registries.beneath.into_iter().map(users));
        tagged.extend(registries.above.into_iter().map(envs));
        tagged.extend(of_file.tokens.into_iter().map(users));
        tagged.extend(of_env.tokens.into_iter().map(envs));
        tagged
    }

    /// Where a login for `registry` is read from, or one for `scope` there: the files, and
    /// "the environment". Each source goes through the reader by itself, so this names
    /// whatever a request would send.
    pub fn login_places(project_dir: &Path, registry: &str, scope: Option<&str>) -> Vec<String> {
        let env = aube_util::env::utf8_vars();
        let tagged = Self::tagged_entries(project_dir, &env);
        let has_login = |entries: Vec<(NpmrcSource, String, String)>| {
            let mut config = Self::default();
            // What the reader warns about here, it said when the command loaded its config.
            tracing::subscriber::with_default(tracing::subscriber::NoSubscriber::new(), || {
                config.apply_tagged(entries);
            });
            config.has_login(registry, scope)
        };
        let mut places = Vec::new();
        for same_source in tagged.chunk_by(|a, b| a.0 == b.0) {
            if !has_login(same_source.to_vec()) {
                continue;
            }
            let source = same_source[0].0;
            let mut files = match source_place(source, project_dir, &env, &tagged) {
                Place::Files(files) => files,
                Place::Named(name) => {
                    places.push(name.to_string());
                    continue;
                }
            };
            if files.len() > 1 {
                files.retain(|path| {
                    let entries = read_npmrc_like(source, path).into_iter();
                    has_login(entries.map(|(k, v)| (source, k, v)).collect())
                });
            }
            places.extend(files.iter().map(|path| path.display().to_string()));
        }
        let mut seen = std::collections::BTreeSet::new();
        places.retain(|place| seen.insert(place.clone()));
        places
    }
}

/// Where an [`NpmrcSource`] stands: the files it can be, or a name for what is none the
/// engine reads itself.
enum Place {
    Files(Vec<PathBuf>),
    Named(&'static str),
}

fn source_place(
    source: NpmrcSource,
    project_dir: &Path,
    env: &[(String, String)],
    tagged: &[(NpmrcSource, String, String)],
) -> Place {
    let home = npmrc_home();
    let home = home.as_deref();
    let global_paths =
        || resolve_global_npmrc_paths(|name| Some(env.iter().find(|(k, _)| k == name)?.1.clone()));
    let pnpm_roots = PnpmConfigRoots::from_env();
    let one = |file: Option<PathBuf>| Place::Files(file.into_iter().collect());
    match source {
        NpmrcSource::Builtin => one(global_paths().builtin),
        NpmrcSource::Global => one(global_paths().global),
        NpmrcSource::User => {
            let npmrc = userconfig_override_from_env(env, home);
            let npmrc = npmrc.or_else(|| Some(home?.join(".npmrc")));
            let yarnrcs = yarnrc::user_yarnrc_paths(home);
            Place::Files(npmrc.into_iter().chain(yarnrcs).collect())
        }
        NpmrcSource::PnpmAuth => one(pnpm_auth_ini(&pnpm_roots)),
        NpmrcSource::PnpmConfigYaml => one(pnpm_roots.dir().map(|dir| dir.join("config.yaml"))),
        NpmrcSource::Project => {
            let around = aube_manifest::workspace::enclosing_workspaces(project_dir);
            let npmrcs = around.into_iter().rev();
            let npmrcs = npmrcs.chain(project_npmrc_dirs(project_dir));
            let npmrcs = npmrcs.map(|dir| dir.join(".npmrc"));
            let yarnrcs = yarnrc::project_yarnrc_paths(home, project_dir);
            Place::Files(npmrcs.chain(yarnrcs).collect())
        }
        NpmrcSource::UserSynthetic => Place::Named(".bunfig.toml"),
        NpmrcSource::ProjectSynthetic => Place::Named("bunfig.toml"),
        NpmrcSource::WorkspaceYaml => {
            let root = aube_manifest::workspace::find_workspace_yaml_root(project_dir);
            let root = root.as_deref().unwrap_or(project_dir);
            one(aube_manifest::workspace::workspace_yaml_existing(root))
        }
        NpmrcSource::UserNpmrcAuthFile | NpmrcSource::ProjectNpmrcAuthFile => {
            let file = resolve_npmrc_auth_file_tagged(home, project_dir, tagged);
            one(file.map(|(path, _)| path))
        }
        NpmrcSource::Env => Place::Named("the environment"),
    }
}

fn read_npmrc_like(source: NpmrcSource, path: &Path) -> Vec<(String, String)> {
    let npmrc = if source.is_project_controlled() {
        parse_npmrc_untrusted
    } else {
        parse_npmrc
    };
    yarnrc::entries_if_yarnrc(path).unwrap_or_else(|| npmrc(path).unwrap_or_default())
}

/// What the workspace yaml, or pnpm's global `config.yaml`, says to the registry
/// client, spelled as `.npmrc` spells it. pnpm takes no certificate from either.
fn yaml_entries(raw: &BTreeMap<String, yaml_serde::Value>) -> Vec<(String, String)> {
    let mut entries = yaml_registries(raw);
    for key in [
        "httpsProxy",
        "httpProxy",
        "proxy",
        "noProxy",
        "noproxy",
        "strictSsl",
        "localAddress",
        "maxSockets",
        "maxsockets",
    ] {
        let value = match raw.get(key) {
            Some(yaml_serde::Value::String(value)) => value.clone(),
            Some(yaml_serde::Value::Number(value)) => value.to_string(),
            Some(yaml_serde::Value::Bool(value)) => value.to_string(),
            _ => continue,
        };
        let key = if key == "maxSockets" {
            "maxsockets"
        } else {
            key
        };
        entries.push((key.to_string(), value));
    }
    entries
}

/// What the workspace yaml says to the registry client of the project at `project_dir`,
/// spelled as `.npmrc` spells it. It outranks every `.npmrc`.
pub fn workspace_yaml_entries(project_dir: &Path) -> Vec<(String, String)> {
    from_workspace_yaml(project_dir, yaml_entries)
}

/// The registries the workspace yaml gives the project at `project_dir`, under
/// the `.npmrc` keys that name them: `registry` and `@scope:registry`.
pub fn workspace_yaml_registries(project_dir: &Path) -> Vec<(String, String)> {
    from_workspace_yaml(project_dir, yaml_registries)
}

/// pnpm's global `config.yaml`, which has the keys of a `pnpm-workspace.yaml`, with its
/// `${VAR}`s expanded. Empty where the engine context leaves pnpm's global files alone,
/// and where the file can't be read: it must never fail a command.
pub fn load_global_config_yaml() -> BTreeMap<String, yaml_serde::Value> {
    let read = || {
        let dir = PnpmConfigRoots::from_env().dir()?;
        let path = dir.join("config.yaml");
        let content = std::fs::read_to_string(&path).ok()?;
        aube_manifest::parse_yaml(&path, content).ok()
    };
    match reads_pnpm_global_config() {
        true => expand_yaml(read().unwrap_or_default()),
        false => BTreeMap::new(),
    }
}

/// `settings` with `${VAR}` expanded where pnpm does it: in each setting that is a
/// string and in the URLs of the registries, which pnpm 12's `<url>: { scopes: [] }`
/// has as keys. pnpm stops at an unset variable. It stays as written here, so a request
/// to such a registry fails instead of going to another one.
fn expand_yaml(
    settings: BTreeMap<String, yaml_serde::Value>,
) -> BTreeMap<String, yaml_serde::Value> {
    use yaml_serde::Value;
    let expand = |value: Value| match value {
        Value::String(text) => Value::String(aube_npmrc::expand(
            &text,
            aube_npmrc::Env::Pnpm11Yaml,
            |name| std::env::var(name).ok(),
        )),
        value => value,
    };
    let settings = settings.into_iter().map(|(key, value)| match value {
        Value::Mapping(urls) if matches!(key.as_str(), "registries" | "namedRegistries") => {
            let urls = urls.into_iter().map(|(key, value)| match value {
                Value::String(_) => (key, expand(value)),
                declaration => (expand(key), declaration),
            });
            (key, Value::Mapping(urls.collect()))
        }
        value => (key, expand(value)),
    });
    settings.collect()
}

/// What `entries` takes from the workspace yaml that answers for `project_dir`, the last
/// one for a key the strongest. Where a workspace doesn't list the project, its yaml
/// gives entries too, beneath any of the project's own.
fn from_workspace_yaml(
    project_dir: &Path,
    entries: impl Fn(&BTreeMap<String, yaml_serde::Value>) -> Vec<(String, String)>,
) -> Vec<(String, String)> {
    let root = aube_manifest::workspace::find_workspace_yaml_root(project_dir);
    let root = root.as_deref().unwrap_or(project_dir);
    let [own, inherited] = aube_manifest::workspace::load_raw_by_origin(root).unwrap_or_default();
    let mut all = beneath_own_npmrc(entries(&inherited), project_dir);
    all.extend(entries(&own));
    all
}

/// The registries a workspace yaml or pnpm's global `config.yaml` names, under the
/// `.npmrc` keys for them: `registry` and `@scope:registry`.
pub fn yaml_registries(raw: &BTreeMap<String, yaml_serde::Value>) -> Vec<(String, String)> {
    let mut entries = Vec::new();
    // pnpm 10 takes the default registry from `registries` alone.
    if aube_util::engine_context().npmrc_settings_allowlist
        && let Some(url) = raw.get("registry").and_then(|url| url.as_str())
    {
        entries.push(("registry".to_string(), url.to_string()));
    }
    // `<scope>: <url>`, or pnpm 11.23's `<url>: { scopes: [<scope>] }`.
    if let Some(yaml_serde::Value::Mapping(registries)) = raw.get("registries") {
        let registry_key = |scope: &str| match scope {
            "default" | "@" => "registry".to_string(),
            scope => format!("{scope}:registry"),
        };
        for (key, value) in registries {
            let Some(key) = key.as_str() else { continue };
            if let Some(url) = value.as_str() {
                entries.push((registry_key(key), url.to_string()));
            }
            let scopes = value.get("scopes").and_then(|scopes| scopes.as_sequence());
            for scope in scopes.into_iter().flatten().filter_map(|s| s.as_str()) {
                entries.push((registry_key(scope), key.to_string()));
            }
        }
    }
    entries
}

/// `entries` without what the `.npmrc` of the project at `project_dir` sets itself. They
/// come from a file that ranks above every `.npmrc`, but it is the workspace's, and the
/// project stands alone inside it: there its own file is the nearer one.
pub fn beneath_own_npmrc(
    mut entries: Vec<(String, String)>,
    project_dir: &Path,
) -> Vec<(String, String)> {
    let own = parse_npmrc_untrusted(&project_dir.join(".npmrc")).unwrap_or_default();
    entries.retain(|(key, _)| own.iter().all(|(set, _)| set != key));
    entries
}

/// Scope-split view of [`load_npmrc_entries`]. Returns user-scope
/// entries (user `~/.npmrc` + pnpm `auth.ini`) and project-scope entries
/// (project `<cwd>/.npmrc` + `npmrcAuthFile`) as separate slices so the
/// settings resolver can apply the locality principle (project beats
/// user) while interleaving aube's own config sources.
///
/// Concatenating `user` and `project` (in that order) yields the same
/// list as [`load_npmrc_entries`].
pub fn load_npmrc_entries_split(project_dir: &Path) -> SplitNpmrcEntries {
    type CacheMap = std::collections::HashMap<NpmrcCacheKey, SplitNpmrcEntries>;
    static CACHE: OnceLock<Mutex<CacheMap>> = OnceLock::new();
    let cache = CACHE.get_or_init(|| Mutex::new(std::collections::HashMap::new()));
    let key = npmrc_cache_key(project_dir);
    assert_unchanged(&key);
    if let Ok(map) = cache.lock()
        && let Some(hit) = map.get(&key)
    {
        return hit.clone();
    }
    let auth_ini = pnpm_auth_ini(&PnpmConfigRoots::from_env());
    let home = npmrc_home();
    let user_rc_override =
        userconfig_env_value().and_then(|raw| expand_userconfig_path(&raw, home.as_deref()));
    let global_paths = resolve_global_npmrc_paths_from_std_env();
    let tagged = load_npmrc_entries_tagged_with_globals(
        home.as_deref(),
        auth_ini.as_deref(),
        project_dir,
        user_rc_override.as_deref(),
        &global_paths,
    );
    let tagged = merge_yarnrc_tagged_entries(tagged, home.as_deref(), project_dir);
    let yarn_env = if aube_util::engine_context().read_yarn_config {
        yarnrc::yarn_env_entries_from_std()
    } else {
        Vec::new()
    };
    let bun_env = if aube_util::engine_context().read_bun_config {
        bun_env_entries_from_std()
    } else {
        Vec::new()
    };
    let synthetic_npmrc_wins = aube_util::engine_context().synthetic_npmrc_wins;
    let mut split = SplitNpmrcEntries::default();
    for (src, k, v) in tagged {
        match src {
            // The two lists keep the order the files have in `tagged`.
            NpmrcSource::UserSynthetic if !split.project.is_empty() => split.project.push((k, v)),
            NpmrcSource::ProjectSynthetic if !synthetic_npmrc_wins && !is_release_age(&k) => {
                split.user.push((k, v));
            }
            // Builtin + global sit below user in precedence but are
            // still non-project (locality: project wins over all of
            // them). They're emitted ahead of user by the walker, so
            // pushing them into the same bucket preserves
            // builtin < global < user order.
            NpmrcSource::Builtin
            | NpmrcSource::Global
            | NpmrcSource::User
            | NpmrcSource::UserSynthetic
            | NpmrcSource::PnpmAuth
            | NpmrcSource::UserNpmrcAuthFile => {
                split.user.push((k, v));
            }
            NpmrcSource::Project
            | NpmrcSource::ProjectSynthetic
            | NpmrcSource::ProjectNpmrcAuthFile => split.project.push((k, v)),
            // Entries from the environment and the yamls aren't loaded by the
            // tagged file walker, so this arm is unreachable here.
            NpmrcSource::Env | NpmrcSource::PnpmConfigYaml | NpmrcSource::WorkspaceYaml => {
                continue;
            }
        }
    }
    split.project.extend(yarn_env);
    split.project.extend(bun_env);
    // pnpm-11 incumbent: the settings view of `.npmrc` is the auth/registry
    // allowlist only (applied to BOTH user and project scope, matching pnpm 11,
    // which drops layout keys from `~/.npmrc` as well as the project file).
    split.user = apply_npmrc_settings_allowlist(split.user);
    split.project = apply_npmrc_settings_allowlist(split.project);
    if let Ok(mut map) = cache.lock() {
        map.insert(key, split.clone());
    }
    split
}

#[derive(Default, Clone)]
pub struct SplitNpmrcEntries {
    pub user: Vec<(String, String)>,
    pub project: Vec<(String, String)>,
}

/// Load only non-project npmrc-shaped sources: builtin/global npmrc,
/// synthetic user entries, user `.npmrc`/`NPM_CONFIG_USERCONFIG`,
/// pnpm `auth.ini`, user-scoped `npmrc-auth-file`, and user `.yarnrc.yml`
/// when Yarn mirroring is enabled. This is intentionally narrower than
/// [`load_npmrc_entries_split`]: scoped config commands must not touch
/// project files that can block or be attacker-controlled.
pub fn load_user_npmrc_entries(project_dir: &Path) -> Vec<(String, String)> {
    let auth_ini = pnpm_auth_ini(&PnpmConfigRoots::from_env());
    let home = npmrc_home();
    let user_rc_override =
        userconfig_env_value().and_then(|raw| expand_userconfig_path(&raw, home.as_deref()));
    let global_paths = resolve_global_npmrc_paths_from_std_env();
    let mut tagged = load_user_npmrc_entries_tagged(
        home.as_deref(),
        auth_ini.as_deref(),
        project_dir,
        user_rc_override.as_deref(),
        &global_paths,
    );
    tagged.extend(
        yarnrc::load_user_yarnrc_entries(home.as_deref())
            .into_iter()
            .map(|(k, v)| (NpmrcSource::User, k, v)),
    );
    tagged.into_iter().map(|(_, k, v)| (k, v)).collect()
}

/// [`load_user_npmrc_entries`] under the active settings allowlist, the user
/// half [`load_npmrc_entries_split`] gives a settings lookup.
pub fn load_user_npmrc_settings(project_dir: &Path) -> Vec<(String, String)> {
    apply_npmrc_settings_allowlist(load_user_npmrc_entries(project_dir))
}

/// Load only project-controlled npmrc-shaped sources: synthetic project
/// entries, project `.npmrc`, a project-scoped `npmrc-auth-file`, project
/// `.yarnrc.yml` files, and Yarn env entries when Yarn mirroring is enabled.
/// It deliberately skips user/global npmrc, user auth sidecars, and pnpm's
/// user/global `auth.ini`.
pub fn load_project_npmrc_entries(project_dir: &Path) -> Vec<(String, String)> {
    let home = npmrc_home();
    let mut tagged = load_project_npmrc_entries_tagged(home.as_deref(), project_dir);
    tagged.extend(
        yarnrc::load_project_yarnrc_entries(project_dir)
            .into_iter()
            .map(|(k, v)| (NpmrcSource::Project, k, v)),
    );
    if aube_util::engine_context().read_yarn_config {
        tagged.extend(
            yarnrc::yarn_env_entries_from_std()
                .into_iter()
                .map(|(k, v)| (NpmrcSource::Env, k, v)),
        );
    }
    if aube_util::engine_context().read_bun_config {
        tagged.extend(
            bun_env_entries_from_std()
                .into_iter()
                .map(|(k, v)| (NpmrcSource::Env, k, v)),
        );
    }
    tagged.into_iter().map(|(_, k, v)| (k, v)).collect()
}

/// Load raw `.npmrc` key/value pairs from the same file precedence as
/// [`NpmConfig::load`]: user-level (`~/.npmrc`) first, then project-level
/// (`<cwd>/.npmrc`). Returned in encounter order — a later duplicate key
/// overrides an earlier one, matching npm's own precedence rules.
///
/// Callers that want typed, per-setting values should consume this via
/// `aube_cli::settings_values`, which walks `settings_meta::SETTINGS` and
/// looks up each setting's declared `sources.npmrc` keys. That keeps the
/// registry of "which keys map to which setting" in `settings.toml`
/// instead of scattering it through a hand-rolled parser.
pub fn load_npmrc_entries(project_dir: &Path) -> Vec<(String, String)> {
    // Process-wide memoization keyed by project_dir. `.npmrc` files are
    // not expected to change mid-install, and callers on the hot path
    // (main startup, `with_settings_ctx`, install::run) invoke this
    // repeatedly with the same path. Same pattern as
    // `aube_lockfile::aube_lock_filename`.
    type CacheMap = std::collections::HashMap<NpmrcCacheKey, Vec<(String, String)>>;
    static CACHE: OnceLock<Mutex<CacheMap>> = OnceLock::new();
    let cache = CACHE.get_or_init(|| Mutex::new(std::collections::HashMap::new()));
    let key = npmrc_cache_key(project_dir);
    assert_unchanged(&key);
    if let Ok(map) = cache.lock()
        && let Some(hit) = map.get(&key)
    {
        return hit.clone();
    }
    // Read the environment only on the public entry points: the
    // `_with_home` helper takes the roots, so that no test picks up the
    // auth tokens in the developer's real pnpm config.
    let auth_ini = pnpm_auth_ini(&PnpmConfigRoots::from_env());
    let home = npmrc_home();
    // `*_CONFIG_USERCONFIG` relocates the user-level `.npmrc` (XDG
    // layouts, `~/.config/npm/npmrc`, etc.). Read directly rather than
    // collecting `std::env::vars()` — we only need these keys, and
    // confining the env read to the public entry point keeps
    // `_with_home` fully injectable for tests. See
    // [`userconfig_env_value`] for the spelling precedence and the
    // pnpm-incumbent gate on the `PNPM_CONFIG_*` forms.
    let user_rc_override =
        userconfig_env_value().and_then(|raw| expand_userconfig_path(&raw, home.as_deref()));
    let global_paths = resolve_global_npmrc_paths_from_std_env();
    let tagged = load_npmrc_entries_tagged_with_globals(
        home.as_deref(),
        auth_ini.as_deref(),
        project_dir,
        user_rc_override.as_deref(),
        &global_paths,
    );
    let mut tagged = merge_yarnrc_tagged_entries(tagged, home.as_deref(), project_dir);
    if aube_util::engine_context().read_yarn_config {
        tagged.extend(
            yarnrc::yarn_env_entries_from_std()
                .into_iter()
                .map(|(k, v)| (NpmrcSource::Env, k, v)),
        );
    }
    if aube_util::engine_context().read_bun_config {
        tagged.extend(
            bun_env_entries_from_std()
                .into_iter()
                .map(|(k, v)| (NpmrcSource::Env, k, v)),
        );
    }
    let entries = apply_npmrc_settings_allowlist(
        tagged
            .into_iter()
            .map(|(_, k, v)| (k, v))
            .collect::<Vec<_>>(),
    );
    if let Ok(mut map) = cache.lock() {
        map.insert(key, entries.clone());
    }
    entries
}

/// How often settings were to be read again.
static REREADS: AtomicUsize = AtomicUsize::new(0);

/// Read settings again from here on. A process reads a folder's once, so a command that
/// changes an `.npmrc` and goes on calls this.
pub fn reread_npmrc() {
    REREADS.fetch_add(1, Ordering::Relaxed);
}

/// Stop a debug build where a folder's `.npmrc` has changed since its settings were read.
/// What it says now wouldn't count, and no message would say so.
fn assert_unchanged(key: &NpmrcCacheKey) {
    type Read = BTreeMap<(PathBuf, usize), Option<Vec<u8>>>;
    static READ: Mutex<Read> = Mutex::new(BTreeMap::new());
    if !cfg!(debug_assertions) {
        return;
    }
    let file = key.project_dir.join(".npmrc");
    let now = std::fs::read(&file).ok();
    let is_same = {
        let mut read = READ.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let first = read.entry((file.clone(), key.rereads));
        *first.or_insert_with(|| now.clone()) == now
    };
    let file = file.display();
    assert!(
        is_same,
        "{file} changed after its settings were read: write it first, or call `reread_npmrc`"
    );
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct NpmrcCacheKey {
    project_dir: PathBuf,
    invocation_dir: Option<PathBuf>,
    read_branded_pnpm_config: bool,
    read_pnpm_config_env_registry: bool,
    npmrc_settings_allowlist: bool,
    pnpm_only_settings: &'static [&'static str],
    npmrc_lossy_env: bool,
    workspace_npmrc: aube_util::WorkspaceNpmrc,
    synthetic_npmrc_wins: bool,
    read_yarn_config: bool,
    synthetic_user_npmrc_entries: Vec<(String, String)>,
    synthetic_project_npmrc_entries: Vec<(String, String)>,
    yarn_env_entries: Vec<(String, String)>,
    bun_env_entries: Vec<(String, String)>,
    pnpm_auth_ini: Option<PathBuf>,
    npmrc_home: Option<PathBuf>,
    rereads: usize,
}

fn npmrc_cache_key(project_dir: &Path) -> NpmrcCacheKey {
    let ctx = aube_util::engine_context();
    let yarn_env_entries = if ctx.read_yarn_config {
        yarnrc::yarn_env_entries_from_std()
    } else {
        Vec::new()
    };
    let bun_env_entries = if ctx.read_bun_config {
        bun_env_entries_from_std()
    } else {
        Vec::new()
    };
    NpmrcCacheKey {
        project_dir: project_dir.to_path_buf(),
        invocation_dir: invocation_dir(&ctx),
        read_branded_pnpm_config: ctx.read_branded_pnpm_config,
        read_pnpm_config_env_registry: ctx.read_pnpm_config_env_registry,
        npmrc_settings_allowlist: ctx.npmrc_settings_allowlist,
        pnpm_only_settings: ctx.pnpm_only_settings,
        npmrc_lossy_env: ctx.npmrc_lossy_env,
        workspace_npmrc: ctx.workspace_npmrc,
        synthetic_npmrc_wins: ctx.synthetic_npmrc_wins,
        read_yarn_config: ctx.read_yarn_config,
        synthetic_user_npmrc_entries: ctx.synthetic_user_npmrc_entries.clone(),
        synthetic_project_npmrc_entries: ctx.synthetic_project_npmrc_entries.clone(),
        yarn_env_entries,
        bun_env_entries,
        pnpm_auth_ini: pnpm_auth_ini(&PnpmConfigRoots::from_env()),
        npmrc_home: ctx.npmrc_home.dir(),
        rereads: REREADS.load(Ordering::Relaxed),
    }
}

/// The two system/admin-scoped npmrc files that sit *below* the user
/// `.npmrc` in npm's config cascade: the builtin `npmrc` shipped next to
/// the npm CLI, and the global `npmrc` (`$PREFIX/etc/npmrc`). Both are
/// resolved from the environment ([`resolve_global_npmrc_paths`]) at the
/// public entry points and injected here so the walker stays testable.
/// Either may be `None` when the path can't be located — aube does not
/// fabricate a path, the scope is simply absent.
#[derive(Default, Clone)]
pub(super) struct GlobalNpmrcPaths {
    /// `resolve(npmPath, 'npmrc')` — the builtin layer.
    pub builtin: Option<PathBuf>,
    /// `$PREFIX/etc/npmrc` or `NPM_CONFIG_GLOBALCONFIG`.
    pub global: Option<PathBuf>,
}

/// Same as [`load_npmrc_entries_with_home`] but each entry is tagged
/// with the file it came from. `apply_tagged` uses the tag to refuse
/// high-privilege settings (currently `tokenHelper`) that originated
/// from a project-scope `.npmrc` a hostile repo can commit.
///
/// This entry point reads no global/builtin npmrc (passes
/// [`GlobalNpmrcPaths::default`]); the production loaders go through
/// [`load_npmrc_entries_tagged_with_globals`], which resolves those
/// system-scoped files from the environment. Test-only: every production
/// path resolves the global scopes, so this shim exists purely to keep the
/// many fixtures that don't exercise builtin/global terse.
#[cfg(test)]
pub(super) fn load_npmrc_entries_tagged_with_home(
    home: Option<&Path>,
    xdg_config_home: Option<&Path>,
    project_dir: &Path,
    user_rc_override: Option<&Path>,
) -> Vec<(NpmrcSource, String, String)> {
    load_npmrc_entries_tagged_with_globals(
        home,
        pnpm_auth_ini(&test_pnpm_config_roots(home, xdg_config_home)).as_deref(),
        project_dir,
        user_rc_override,
        &GlobalNpmrcPaths::default(),
    )
}

/// Tagged walker over the full npm config-file cascade, lowest → highest
/// precedence: **builtin < global < user < project** (env and CLI sit
/// above and are layered on by the caller). The builtin and global
/// `npmrc` are admin/system-controlled, so they parse as *trusted*
/// (`${VAR}` expansion on, `tokenHelper`/proxy/`strict-ssl` allowed) —
/// an admin who baked a setting into the installed toolchain or the
/// global config is at least as trusted as the user's own `.npmrc`. Only
/// the project `.npmrc` (and a project-pointed auth file) is untrusted.
pub(super) fn load_npmrc_entries_tagged_with_globals(
    home: Option<&Path>,
    pnpm_auth_ini: Option<&Path>,
    project_dir: &Path,
    user_rc_override: Option<&Path>,
    global_paths: &GlobalNpmrcPaths,
) -> Vec<(NpmrcSource, String, String)> {
    let mut out: Vec<(NpmrcSource, String, String)> = Vec::new();
    // Builtin npmrc (lowest precedence): the `npmrc` shipped next to the
    // npm CLI. System-controlled, so trusted (env expansion on).
    if let Some(builtin_rc) = global_paths.builtin.as_deref()
        && builtin_rc.exists()
        && let Ok(entries) = parse_npmrc(builtin_rc)
    {
        out.extend(
            entries
                .into_iter()
                .map(|(k, v)| (NpmrcSource::Builtin, k, v)),
        );
    }
    // Global npmrc (`$PREFIX/etc/npmrc` / `NPM_CONFIG_GLOBALCONFIG`):
    // admin-controlled corporate/CI config. Sits below user, above
    // builtin. Trusted.
    if let Some(global_rc) = global_paths.global.as_deref()
        && global_rc.exists()
        && let Ok(entries) = parse_npmrc(global_rc)
    {
        out.extend(
            entries
                .into_iter()
                .map(|(k, v)| (NpmrcSource::Global, k, v)),
        );
    }
    let synthetic = [NpmrcSource::UserSynthetic, NpmrcSource::ProjectSynthetic];
    out.extend(synthetic_entries(false, &synthetic));
    // User-level rc: explicit override (from `NPM_CONFIG_USERCONFIG`)
    // wins over `$HOME/.npmrc`. Keeps the `User` source tag either
    // way — the user chose the file location, so `apply_tagged`'s
    // trust level is unchanged. The pnpm `auth.ini` is a separate
    // file under `$HOME`/`XDG_CONFIG_HOME` and is not affected by
    // the userconfig override.
    let user_rc = user_rc_override
        .map(PathBuf::from)
        .or_else(|| home.map(|h| h.join(".npmrc")));
    if let Some(user_rc) = user_rc.as_deref()
        && user_rc.exists()
        && let Ok(entries) = parse_npmrc(user_rc)
    {
        out.extend(entries.into_iter().map(|(k, v)| (NpmrcSource::User, k, v)));
    }
    if let Some(auth_ini) = pnpm_auth_ini
        && auth_ini.exists()
        && let Ok(entries) = parse_npmrc(auth_ini)
    {
        out.extend(
            entries
                .into_iter()
                .map(|(k, v)| (NpmrcSource::PnpmAuth, k, v)),
        );
    }
    if let Some((auth_path, auth_source)) = resolve_npmrc_auth_file_tagged(home, project_dir, &out)
        && !auth_source.is_project_controlled()
        && auth_path.exists()
        && let Ok(entries) = parse_npmrc(&auth_path)
    {
        out.extend(
            entries
                .into_iter()
                .map(|(k, v)| (NpmrcSource::UserNpmrcAuthFile, k, v)),
        );
    }
    out.extend(
        read_project_npmrc_layers(project_dir, user_rc.as_deref())
            .into_iter()
            .map(|(k, v)| (NpmrcSource::Project, k, v)),
    );
    if let Some((auth_path, auth_source)) = resolve_npmrc_auth_file_tagged(home, project_dir, &out)
        && auth_source.is_project_controlled()
        && !is_same_npmrc_file(&auth_path, user_rc.as_deref())
        && auth_path.exists()
        && let Ok(entries) = parse_npmrc_untrusted(&auth_path)
    {
        out.extend(
            entries
                .into_iter()
                .map(|(k, v)| (NpmrcSource::ProjectNpmrcAuthFile, k, v)),
        );
    }
    out.extend(synthetic_entries(true, &synthetic));
    out
}

/// The embedder's entries of these sources, for the place below the user's
/// `.npmrc` or the one `above` the project's, whichever
/// [`synthetic_npmrc_wins`](aube_util::EngineContext::synthetic_npmrc_wins) picks.
fn synthetic_entries(above: bool, sources: &[NpmrcSource]) -> Vec<(NpmrcSource, String, String)> {
    let ctx = aube_util::engine_context();
    let wins = |key: &str| ctx.synthetic_npmrc_wins && !is_release_age(key);
    let tagged = |&source: &NpmrcSource| {
        let entries = match source {
            NpmrcSource::UserSynthetic => &ctx.synthetic_user_npmrc_entries,
            _ => &ctx.synthetic_project_npmrc_entries,
        };
        let entries = entries.iter().filter(|(key, _)| wins(key) == above);
        entries.map(move |(key, value)| (source, key.clone(), value.clone()))
    };
    sources.iter().flat_map(tagged).collect()
}

/// Bun knows no release age in `.npmrc`, so its order says nothing about one set
/// there: under either order that one keeps its rank.
fn is_release_age(key: &str) -> bool {
    key.starts_with("minimumReleaseAge")
}

fn load_user_npmrc_entries_tagged(
    home: Option<&Path>,
    pnpm_auth_ini: Option<&Path>,
    project_dir: &Path,
    user_rc_override: Option<&Path>,
    global_paths: &GlobalNpmrcPaths,
) -> Vec<(NpmrcSource, String, String)> {
    let mut out: Vec<(NpmrcSource, String, String)> = Vec::new();
    if let Some(builtin_rc) = global_paths.builtin.as_deref()
        && builtin_rc.exists()
        && let Ok(entries) = parse_npmrc(builtin_rc)
    {
        out.extend(
            entries
                .into_iter()
                .map(|(k, v)| (NpmrcSource::Builtin, k, v)),
        );
    }
    if let Some(global_rc) = global_paths.global.as_deref()
        && global_rc.exists()
        && let Ok(entries) = parse_npmrc(global_rc)
    {
        out.extend(
            entries
                .into_iter()
                .map(|(k, v)| (NpmrcSource::Global, k, v)),
        );
    }
    out.extend(synthetic_entries(false, &[NpmrcSource::UserSynthetic]));
    let user_rc = user_rc_override
        .map(PathBuf::from)
        .or_else(|| home.map(|h| h.join(".npmrc")));
    if let Some(user_rc) = user_rc
        && user_rc.exists()
        && let Ok(entries) = parse_npmrc(&user_rc)
    {
        out.extend(entries.into_iter().map(|(k, v)| (NpmrcSource::User, k, v)));
    }
    if let Some(auth_ini) = pnpm_auth_ini
        && auth_ini.exists()
        && let Ok(entries) = parse_npmrc(auth_ini)
    {
        out.extend(
            entries
                .into_iter()
                .map(|(k, v)| (NpmrcSource::PnpmAuth, k, v)),
        );
    }
    if let Some((auth_path, _auth_source)) = resolve_npmrc_auth_file_tagged(home, project_dir, &out)
        && auth_path.exists()
        && let Ok(entries) = parse_npmrc(&auth_path)
    {
        out.extend(
            entries
                .into_iter()
                .map(|(k, v)| (NpmrcSource::UserNpmrcAuthFile, k, v)),
        );
    }
    out.extend(synthetic_entries(true, &[NpmrcSource::UserSynthetic]));
    out
}

fn load_project_npmrc_entries_tagged(
    home: Option<&Path>,
    project_dir: &Path,
) -> Vec<(NpmrcSource, String, String)> {
    let mut out: Vec<(NpmrcSource, String, String)> = Vec::new();
    out.extend(synthetic_entries(false, &[NpmrcSource::ProjectSynthetic]));
    let user_rc = resolve_user_rc_path(home);
    out.extend(
        read_project_npmrc_layers(project_dir, user_rc.as_deref())
            .into_iter()
            .map(|(k, v)| (NpmrcSource::Project, k, v)),
    );
    if let Some((auth_path, _auth_source)) = resolve_npmrc_auth_file_tagged(home, project_dir, &out)
        && auth_path.exists()
        && !is_same_npmrc_file(&auth_path, user_rc.as_deref())
        && let Ok(entries) = parse_npmrc_untrusted(&auth_path)
    {
        out.extend(
            entries
                .into_iter()
                .map(|(k, v)| (NpmrcSource::ProjectNpmrcAuthFile, k, v)),
        );
    }
    out.extend(synthetic_entries(true, &[NpmrcSource::ProjectSynthetic]));
    out
}

/// The project-scope `.npmrc` directories for `project_dir`, lowest
/// precedence first.
///
/// Inside a workspace, project config belongs to the workspace and to the
/// invocation, not to whichever member a command happens to target: npm,
/// pnpm, Yarn 1 and Bun all read the workspace root's `.npmrc` (where a
/// monorepo declares its registry, scoped registries and auth), and none
/// reads a member's file when invoked from elsewhere (`--filter`, `-r`).
/// pnpm 10 and Yarn 1 additionally layer the `.npmrc` of the package the
/// command was run from on top; pnpm 11, npm and Bun do not. The embedder
/// picks that per incumbent ([`aube_util::WorkspaceNpmrc`]). A caller that
/// hands the engine a member path with no invocation inside the workspace
/// (no recorded invocation dir, and a process cwd elsewhere) gets the target
/// itself as the invoking package, the way `pnpm -C <dir>` makes `<dir>` the
/// local prefix. Outside a workspace this is just `project_dir`.
///
/// [`read_project_npmrc_layers`] puts an enclosing workspace's safeguards beneath
/// these.
fn project_npmrc_dirs(project_dir: &Path) -> Vec<PathBuf> {
    let Some(root) = aube_manifest::workspace::find_workspace_root(project_dir) else {
        return vec![project_dir.to_path_buf()];
    };
    let ctx = aube_util::engine_context();
    let invoked_from = match ctx.workspace_npmrc {
        aube_util::WorkspaceNpmrc::RootOnly => None,
        aube_util::WorkspaceNpmrc::RootBeneathMember => {
            match invocation_dir(&ctx).and_then(|dir| within(&dir, &root)) {
                Some((dir, root)) => package_dir_below_root(&dir, &root),
                None => within(project_dir, &root)
                    .filter(|(dir, root)| dir != root)
                    .map(|_| project_dir.to_path_buf()),
            }
        }
    };
    let mut dirs = vec![root];
    dirs.extend(invoked_from);
    dirs
}

fn invocation_dir(ctx: &aube_util::EngineContext) -> Option<PathBuf> {
    ctx.invocation_dir
        .clone()
        .or_else(|| std::env::current_dir().ok())
}

/// `dir` and `root` in one spelling, when `dir` is `root` or inside it.
fn within(dir: &Path, root: &Path) -> Option<(PathBuf, PathBuf)> {
    let (dir, root) = if dir.starts_with(root) {
        (dir.to_path_buf(), root.to_path_buf())
    } else {
        (dir.canonicalize().ok()?, root.canonicalize().ok()?)
    };
    dir.starts_with(&root).then_some((dir, root))
}

/// The nearest directory at or above `dir` holding a `package.json`, strictly
/// inside the workspace `root` (pnpm's "local prefix"). Both come from [`within`].
fn package_dir_below_root(dir: &Path, root: &Path) -> Option<PathBuf> {
    dir.ancestors()
        .take_while(|d| *d != root)
        .find(|d| d.join("package.json").is_file())
        .map(Path::to_path_buf)
}

/// Read every project-scope `.npmrc` from [`project_npmrc_dirs`], untrusted,
/// skipping one that is the user rc itself. A relative `npmrc-auth-file` in a
/// file outside `project_dir` is anchored to that file's directory here, since
/// the shared resolver anchors relative paths to `project_dir`.
///
/// A project alone inside a workspace that doesn't list it takes the registries and
/// safeguards of the workspace's file beneath its own. No package manager does. All of
/// them would ask the public registry for a private name there.
fn read_project_npmrc_layers(project_dir: &Path, user_rc: Option<&Path>) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let enclosing = aube_manifest::workspace::enclosing_workspaces(project_dir);
    let own = project_npmrc_dirs(project_dir);
    for dir in enclosing.iter().rev().chain(&own) {
        let rc = dir.join(".npmrc");
        if !rc.exists() || is_same_npmrc_file(&rc, user_rc) {
            continue;
        }
        let Ok(entries) = parse_npmrc_untrusted(&rc) else {
            continue;
        };
        let anchor_auth_file = dir != project_dir;
        out.extend(entries.into_iter().filter_map(|(k, v)| {
            if is_npmrc_auth_file_key(&k) {
                let anchor = anchor_auth_file && !v.starts_with('~') && Path::new(&v).is_relative();
                let path = anchor.then(|| dir.join(&v).to_string_lossy().into_owned());
                return Some((k, path.unwrap_or(v)));
            }
            let v = match enclosing.contains(dir) {
                true => inherited_npmrc_value(Heir::Enclosed, &k, v, dir)?,
                false => v,
            };
            Some((k, v))
        }));
    }
    out
}

pub(super) fn merge_yarnrc_tagged_entries(
    tagged: Vec<(NpmrcSource, String, String)>,
    home: Option<&Path>,
    project_dir: &Path,
) -> Vec<(NpmrcSource, String, String)> {
    let yarnrc = yarnrc::load_yarnrc_entries_split(home, project_dir);
    if yarnrc.user.is_empty() && yarnrc.project.is_empty() {
        return tagged;
    }
    let mut out = Vec::with_capacity(tagged.len() + yarnrc.user.len() + yarnrc.project.len());
    let mut inserted_user_yarn = false;
    for (source, key, value) in tagged {
        if !inserted_user_yarn && source.is_project_controlled() {
            out.extend(
                yarnrc
                    .user
                    .iter()
                    .cloned()
                    .map(|(k, v)| (NpmrcSource::User, k, v)),
            );
            inserted_user_yarn = true;
        }
        out.push((source, key, value));
    }
    if !inserted_user_yarn {
        out.extend(
            yarnrc
                .user
                .into_iter()
                .map(|(k, v)| (NpmrcSource::User, k, v)),
        );
    }
    out.extend(
        yarnrc
            .project
            .into_iter()
            .map(|(k, v)| (NpmrcSource::Project, k, v)),
    );
    out
}
/// Same as [`load_npmrc_entries`] but with an injectable user-home
/// directory and XDG config-home override. Used by tests that need to
/// isolate from the developer's real `~/.npmrc` and pnpm config dir
/// without mutating process-wide environment variables. Test-only — reads
/// no global/builtin scope.
#[cfg(test)]
pub(super) fn load_npmrc_entries_with_home(
    home: Option<&Path>,
    xdg_config_home: Option<&Path>,
    project_dir: &Path,
    user_rc_override: Option<&Path>,
) -> Vec<(String, String)> {
    merge_yarnrc_tagged_entries(
        load_npmrc_entries_tagged_with_home(home, xdg_config_home, project_dir, user_rc_override),
        home,
        project_dir,
    )
    .into_iter()
    .map(|(_, k, v)| (k, v))
    .collect()
}

/// Resolve an `npmrcAuthFile` / `npmrc-auth-file` value to an absolute
/// path. `~` expands against `home`; relative paths resolve against the
/// project root, matching the storeDir convention.
fn resolve_npmrc_auth_file_path(
    home: Option<&Path>,
    project_dir: &Path,
    raw: &str,
) -> Option<PathBuf> {
    let expanded = if let Some(rest) = raw.strip_prefix("~/") {
        home.map(|h| h.join(rest))?
    } else if raw == "~" {
        home.map(PathBuf::from)?
    } else {
        PathBuf::from(raw)
    };
    if expanded.is_absolute() {
        Some(expanded)
    } else {
        Some(project_dir.join(expanded))
    }
}

fn resolve_npmrc_auth_file_tagged(
    home: Option<&Path>,
    project_dir: &Path,
    entries: &[(NpmrcSource, String, String)],
) -> Option<(PathBuf, NpmrcSource)> {
    let (source, _, raw) = entries
        .iter()
        .rev()
        .find(|(_, k, _)| is_npmrc_auth_file_key(k))?;
    let path = resolve_npmrc_auth_file_path(home, project_dir, raw)?;
    Some((path, *source))
}

/// Expand a raw `userconfig` / `NPM_CONFIG_USERCONFIG` value into a
/// concrete path, applying the same tilde-expansion rules
/// `npmrc-auth-file` uses so both env-var and `.npmrc`-derived path
/// overrides behave the same way. Empty (after trim) returns
/// `None` so callers can skip a pointless file probe. Relative paths
/// are returned verbatim and resolve against the process cwd when
/// later fed to `exists()` / `parse_npmrc` — matching npm's behavior.
pub(super) fn expand_userconfig_path(raw: &str, home: Option<&Path>) -> Option<PathBuf> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(rest) = trimmed.strip_prefix("~/") {
        return home.map(|h| h.join(rest));
    }
    if trimmed == "~" {
        return home.map(PathBuf::from);
    }
    Some(PathBuf::from(trimmed))
}

/// Resolve the user-scope `.npmrc` path the same way the tagged loader
/// does: the `*_CONFIG_USERCONFIG` env override (highest precedence,
/// honoring the pnpm-incumbent gate) wins, else `$HOME/.npmrc`. Used to
/// recognize when a project-scope read would re-open the *same physical
/// file* as the user rc (e.g. `cwd == $HOME`).
fn resolve_user_rc_path(home: Option<&Path>) -> Option<PathBuf> {
    userconfig_env_value()
        .and_then(|raw| expand_userconfig_path(&raw, home))
        .or_else(|| home.map(|h| h.join(".npmrc")))
}

/// True when `candidate` is the SAME physical file as the user rc — so a
/// project-scope (untrusted) read of it would merely duplicate the
/// user-scope (trusted) read under a wrong trust tag. Compares canonical
/// paths so a symlinked home, a `~/`-spelled override, and the absolute
/// spelling all collapse to one identity; falls back to a lexical compare
/// when either path can't be canonicalized (e.g. it doesn't exist).
///
/// This is purely a same-file dedup: a genuine committed repo `.npmrc`
/// (a different inode from `~/.npmrc`) never matches, so the
/// untrusted-committed-`.npmrc` trust gate is fully preserved. The only
/// case it suppresses is `$HOME/.npmrc` being read twice when the project
/// dir IS the home dir — `$HOME/.npmrc` is npm's canonical user-config
/// path and is always user-trusted, never a project-committed source.
fn is_same_npmrc_file(candidate: &Path, user_rc: Option<&Path>) -> bool {
    let Some(user_rc) = user_rc else {
        return false;
    };
    match (candidate.canonicalize(), user_rc.canonicalize()) {
        (Ok(a), Ok(b)) => a == b,
        _ => candidate == user_rc,
    }
}

/// Spelling precedence for the `userconfig` relocation env var, highest
/// first. pnpm's branded `PNPM_CONFIG_USERCONFIG` / `pnpm_config_userconfig`
/// outrank the npm-compat `NPM_CONFIG_USERCONFIG` / `npm_config_userconfig`
/// (matching pnpm v11's `readEnvVar` > `readNpmEnvVar` order), and within
/// a family the SCREAMING form is canonical so it wins over the lowercase.
///
/// The pnpm-named entries carry an `incumbent_gated: true` flag: they
/// ride the existing `read_branded_pnpm_config` posture — on-by-default
/// for standalone aube (which IS a pnpm-compatible PM), gated to the
/// pnpm-incumbent check under the nub profile (the pnpm-named-paths hard
/// gate). The npm-compat entries are never gated.
const USERCONFIG_ENV_SPELLINGS: &[(&str, bool)] = &[
    ("PNPM_CONFIG_USERCONFIG", true),
    ("pnpm_config_userconfig", true),
    ("NPM_CONFIG_USERCONFIG", false),
    ("npm_config_userconfig", false),
];

/// Whether a pnpm-named, incumbent-gated env spelling may be read. A
/// pnpm-branded `userconfig` relocation is faithful mirroring of the
/// active PM only when pnpm IS the incumbent; under any other incumbent
/// it's another tool's state and is skipped.
fn pnpm_branded_env_enabled() -> bool {
    aube_util::engine_context().read_branded_pnpm_config
}

/// Read the highest-precedence `*_CONFIG_USERCONFIG` value from the
/// process environment, honoring [`USERCONFIG_ENV_SPELLINGS`] and the
/// pnpm-incumbent gate. Returns the raw (unexpanded) value.
fn userconfig_env_value() -> Option<String> {
    for (name, incumbent_gated) in USERCONFIG_ENV_SPELLINGS {
        if *incumbent_gated && !pnpm_branded_env_enabled() {
            continue;
        }
        if let Ok(v) = std::env::var(name) {
            return Some(v);
        }
    }
    None
}

/// Find the highest-precedence `*_CONFIG_USERCONFIG` value in a captured
/// env slice and expand it, honoring [`USERCONFIG_ENV_SPELLINGS`] and
/// the pnpm-incumbent gate. Positional ordering in the slice can't be
/// the tiebreaker — the typical caller builds it from
/// `std::env::vars()`, which iterates in HashMap order — so we pick by
/// the declared spelling precedence instead. This keeps
/// [`NpmConfig::load_with_env`] agreeing with the direct `std::env::var`
/// chain in [`load_npmrc_entries`], so generic settings and auth config
/// can't resolve to different files on the same host.
pub(super) fn userconfig_override_from_env(
    env: &[(String, String)],
    home: Option<&Path>,
) -> Option<PathBuf> {
    for (spelling, incumbent_gated) in USERCONFIG_ENV_SPELLINGS {
        if *incumbent_gated && !pnpm_branded_env_enabled() {
            continue;
        }
        if let Some((_, raw)) = env.iter().find(|(name, _)| name == spelling) {
            return expand_userconfig_path(raw, home);
        }
    }
    None
}

/// The folder of the user's `.npmrc`, by the rule of the project's package manager. `~/`
/// in that file means it too.
pub fn npmrc_home() -> Option<PathBuf> {
    aube_util::engine_context().npmrc_home.dir()
}

/// What npm's setting `key` is given for the project at `project_dir`: in the environment,
/// or else in the files as [`load_npmrc_entries`] orders them.
pub fn npm_setting(project_dir: &Path, key: &str) -> Option<String> {
    npm_setting_in(
        &aube_util::env::utf8_vars(),
        &load_npmrc_entries(project_dir),
        key,
    )
}

/// An empty variable is passed over, and the last line of the files wins.
pub(super) fn npm_setting_in(
    env: &[(String, String)],
    files: &[(String, String)],
    key: &str,
) -> Option<String> {
    let variable = format!("npm-config-{key}");
    let names_it = |name: &str| name.to_ascii_lowercase().replace('_', "-") == variable;
    let from_env = env
        .iter()
        .rfind(|(name, value)| names_it(name) && !value.is_empty());
    let set = from_env.or_else(|| files.iter().rfind(|(name, _)| name == key));
    set.map(|(_, value)| value.trim().to_string())
}

/// Whether npm takes a setting's `value` as off. One that isn't a boolean stays text, and any
/// text counts as on: `0`, `no`, and a `${VAR}`, whatever it holds.
pub fn npm_reads_as_off(value: &str) -> bool {
    matches!(value, "false" | "null" | "undefined")
}

/// The user-level `.npmrc` the engine reads: a `*_CONFIG_USERCONFIG` override,
/// else the one in [`npmrc_home`]. For an embedder that reads the user rc itself (Nub's
/// package-manager download) and must agree with the engine on which file it is.
pub fn user_npmrc_path() -> Option<PathBuf> {
    resolve_user_rc_path(npmrc_home().as_deref())
}

/// The registry-client settings the process environment sets, as `.npmrc`
/// entries in the engine's precedence order, lowest first (last write wins):
/// Yarn env (when Yarn mirroring is on), then `npm_config_*` / `NPM_CONFIG_*`
/// (and pnpm 11's `pnpm_config_*` when enabled), then Bun's env (when Bun
/// mirroring is on). Carries the default `registry` with the auth that goes
/// with it (`YARN_NPM_AUTH_TOKEN` arrives scoped to `YARN_NPM_REGISTRY_SERVER`),
/// for an embedder that reads `.npmrc` files itself and must layer the
/// environment on top the way the engine does.
pub fn env_config_entries() -> Vec<(String, String)> {
    let env = aube_util::env::utf8_vars();
    let mut entries = Vec::new();
    if aube_util::engine_context().read_yarn_config {
        entries.extend(yarnrc::yarn_env_entries_from(&env));
    }
    entries.extend(npm_config_env_entries_from(&env));
    if aube_util::engine_context().read_bun_config {
        entries.extend(bun_env_entries_from(&env));
    }
    entries
}

/// Resolve the builtin + global `npmrc` paths the way npm does, reading
/// only the npm-compat env vars (`NPM_CONFIG_GLOBALCONFIG`,
/// `NPM_CONFIG_PREFIX`/`PREFIX`) via the supplied lookup. npm's rules:
///
/// - **global** = `NPM_CONFIG_GLOBALCONFIG` if set, else
///   `$PREFIX/etc/npmrc`, where `$PREFIX` = `NPM_CONFIG_PREFIX` ?? `PREFIX`.
/// - **builtin** = `npmrc` shipped inside the npm install, at
///   `$PREFIX/lib/node_modules/npm/npmrc` (POSIX) or
///   `$PREFIX/node_modules/npm/npmrc` (Windows), overridable via
///   `NPM_CONFIG_BUILTIN_CONFIG`.
///
/// When the prefix can't be determined (no `NPM_CONFIG_PREFIX`/`PREFIX`
/// and no explicit override), the corresponding scope is `None` — aube is
/// embedded and has no reliable way to locate a foreign npm install, so it
/// declines to guess rather than fabricate a path. `existence` is *not*
/// probed here; the walker checks `.exists()` itself.
pub(super) fn resolve_global_npmrc_paths(
    lookup: impl Fn(&str) -> Option<String>,
) -> GlobalNpmrcPaths {
    let non_empty = |s: String| {
        let t = s.trim().to_string();
        if t.is_empty() { None } else { Some(t) }
    };
    let read = |name: &str| lookup(name).and_then(non_empty);

    let prefix = read("NPM_CONFIG_PREFIX")
        .or_else(|| read("npm_config_prefix"))
        .or_else(|| read("PREFIX"))
        .map(PathBuf::from);

    let global = read("NPM_CONFIG_GLOBALCONFIG")
        .or_else(|| read("npm_config_globalconfig"))
        .map(PathBuf::from)
        .or_else(|| prefix.as_ref().map(|p| p.join("etc").join("npmrc")));

    let builtin = read("NPM_CONFIG_BUILTIN_CONFIG")
        .or_else(|| read("npm_config_builtin_config"))
        .map(PathBuf::from)
        .or_else(|| prefix.as_ref().map(|p| p.join(builtin_npm_subpath())));

    GlobalNpmrcPaths { builtin, global }
}

/// Path from the npm install prefix to the bundled npm package's `npmrc`.
/// POSIX installs nest packages under `lib/node_modules`; Windows omits
/// the `lib` segment.
fn builtin_npm_subpath() -> PathBuf {
    if cfg!(windows) {
        PathBuf::from("node_modules").join("npm").join("npmrc")
    } else {
        PathBuf::from("lib")
            .join("node_modules")
            .join("npm")
            .join("npmrc")
    }
}

/// [`resolve_global_npmrc_paths`] reading the process environment.
fn resolve_global_npmrc_paths_from_std_env() -> GlobalNpmrcPaths {
    resolve_global_npmrc_paths(|name| std::env::var(name).ok())
}

/// pnpm's global auth file, `<configDir>/auth.ini`, for [`PnpmConfigRoots`], or
/// `None` where the engine context leaves it alone or there is no config
/// directory. The roots decide and not a home: pnpm finds the file on a machine
/// without one.
fn pnpm_auth_ini(roots: &PnpmConfigRoots) -> Option<PathBuf> {
    let dir = roots.dir().filter(|_| reads_pnpm_global_config());
    dir.map(|dir| dir.join("auth.ini"))
}

/// The roots that the `*_with_home` test loaders pin under a tempdir home. A real
/// Windows profile has `%LOCALAPPDATA%` at `<home>\AppData\Local`, so that branch
/// is under test too, and no fixture can forget to pin it and read the
/// developer's own (nub#605).
#[cfg(test)]
pub(super) fn test_pnpm_config_roots(
    home: Option<&Path>,
    xdg_config_home: Option<&Path>,
) -> PnpmConfigRoots {
    PnpmConfigRoots {
        config_home: None,
        xdg_config_home: xdg_config_home.map(PathBuf::from),
        home: home.map(PathBuf::from),
        local_app_data: home.map(|home| home.join("AppData").join("Local")),
    }
}

/// The `auth.ini` path the `*_with_home` test loaders read for a given
/// tempdir `$HOME` and no XDG override. Fixture writers compose their
/// path through this rather than by hand, so the write and the read can
/// never drift apart on a platform nobody ran the suite on (nub#605).
#[cfg(test)]
pub(super) fn test_pnpm_global_auth_ini_path(home: &Path) -> PathBuf {
    let dir = test_pnpm_config_roots(Some(home), None).dir();
    dir.expect("a home is given").join("auth.ini")
}
