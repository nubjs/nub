//! The logins that pnpm reads from `_auth`, apart from those in its `.npmrc` files.

use super::load::load_global_config_yaml;
use super::npmrc::substitute_env;
use super::url::{normalize_registry_url, registry_uri_key};
use std::collections::BTreeMap;

/// The logins in an `_auth` of pnpm 11.10 or later: `<registry>: { "@acme": { authToken:
/// <token> } }`, with `@` for one that all of the registry's packages take. pnpm reads none
/// from a committed file.
#[derive(Debug, Default)]
pub(super) struct SavedLogins {
    /// The registry with a login for a scope, under the `.npmrc` key for it.
    scoped: Vec<(String, String)>,
    /// The registries with a login for all their packages.
    whole: Vec<String>,
    /// The tokens, under `//host/:_authToken` and `//host/:@acme:_authToken`. They
    /// outrank those in every file.
    pub(super) tokens: Vec<(String, String)>,
}

impl SavedLogins {
    /// Those in pnpm's global `config.yaml`, where `pnpm login` of 12.1 to 12.15 saved them.
    pub(super) fn from_yaml(
        global_yaml: &BTreeMap<String, yaml_serde::Value>,
    ) -> Result<Self, String> {
        let auth = global_yaml.get("_auth").filter(|auth| !auth.is_null());
        match auth.filter(|_| aube_util::engine_context().pnpm_reaches((11, 10, 0))) {
            Some(auth) => {
                Self::read(auth).map_err(|why| format!("`_auth` in pnpm's config.yaml: {why}"))
            }
            None => Ok(Self::default()),
        }
    }

    /// Those in `pnpm_config__auth`, which the lowercase name gives first.
    pub(super) fn from_env(env: &[(String, String)]) -> Result<Self, String> {
        let context = aube_util::engine_context();
        let reads = context.read_pnpm_config_env_registry && context.pnpm_reaches((11, 10, 0));
        let value = |name: &str| {
            let mut set = env
                .iter()
                .filter(|(key, value)| key == name && !value.is_empty());
            set.next().map(|(_, value)| value)
        };
        let auth = value("pnpm_config__auth").or_else(|| value("PNPM_CONFIG__AUTH"));
        let Some(auth) = auth.filter(|_| reads) else {
            return Ok(Self::default());
        };
        let auth = serde_json::from_str::<serde_json::Value>(auth).ok();
        let auth = auth.and_then(|auth| yaml_serde::to_value(auth).ok());
        // The parser's own words could have a part of a token.
        let read = auth.ok_or_else(|| "it isn't JSON".to_string());
        let mut read = read
            .and_then(|auth| Self::read(&auth))
            .map_err(|why| format!("`pnpm_config__auth`: {why}"))?;
        // This one names the default registry itself.
        let registry = ["pnpm_config_registry", "PNPM_CONFIG_REGISTRY"].map(value);
        if registry.iter().any(Option::is_some) {
            read.whole.clear();
        }
        Ok(read)
    }

    /// Fails where pnpm does. The reason names a registry by its host alone, since the rest
    /// of an address can have a login.
    fn read(auth: &yaml_serde::Value) -> Result<Self, String> {
        let mut read = Self::default();
        let registries = auth.as_mapping().ok_or("it isn't an object")?;
        for (at, (url, logins)) in registries.iter().enumerate() {
            let mut entry = format!("entry {}", at + 1);
            let address = url.as_str().and_then(|url| reqwest::Url::parse(url).ok());
            if let Some(address) = &address {
                let host = address.host_str().unwrap_or_default();
                let port = address.port().map(|port| format!(":{port}"));
                let port = port.unwrap_or_default();
                entry += &format!(" ({}://{host}{port})", address.scheme());
            }
            if !address.is_some_and(|address| is_plain_registry_url(&address)) {
                return Err(format!(
                    "{entry} has to be a registry's http(s) address, without a login or query"
                ));
            }
            let url = normalize_registry_url(url.as_str().unwrap_or_default());
            let logins = logins.as_mapping();
            for (scope, login) in logins.ok_or_else(|| format!("{entry} has no scopes"))? {
                let scope = scope.as_str().unwrap_or_default();
                let token = login.get("authToken");
                if !scope.starts_with('@') && token.is_none() {
                    // A later pnpm's.
                    continue;
                }
                if !scope.starts_with('@') || scope.contains(['/', ':']) {
                    return Err(format!("`{scope}` in {entry} has to be `@` or a scope"));
                }
                let alone = login.as_mapping().is_some_and(|login| login.len() == 1);
                let token = token.and_then(|token| token.as_str()).filter(|_| alone);
                let token = token.ok_or_else(|| {
                    format!("`{scope}` in {entry} takes an `authToken` and nothing else")
                })?;
                let mut owner = String::new();
                if scope == "@" {
                    read.whole.push(url.clone());
                } else {
                    read.scoped.push((format!("{scope}:registry"), url.clone()));
                    owner = format!("{scope}:");
                }
                let token = substitute_env(token);
                if !token.is_empty() {
                    let key = format!("{}:{owner}_authToken", registry_uri_key(&url));
                    read.tokens.push((key, token));
                }
            }
        }
        Ok(read)
    }
}

/// The registries that logins name, as `.npmrc` entries.
pub struct LoginRegistries {
    /// From pnpm's `config.yaml`. They only fill in what nothing else sets.
    pub beneath: Vec<(String, String)>,
    /// From the environment. They outrank every file.
    pub above: Vec<(String, String)>,
}

impl LoginRegistries {
    /// `set` has the settings of all other sources, lowest precedence first. A registry with
    /// a login for all its packages is the default, unless it is set for a scope. Of
    /// several, the last one counts, or in the environment the one that is set as the default.
    pub(super) fn new<'a>(
        file: &SavedLogins,
        env: &SavedLogins,
        set: impl Iterator<Item = (&'a str, &'a str)>,
    ) -> Self {
        let mut default = None;
        let mut of_scopes = BTreeMap::new();
        for (key, url) in set {
            if key == "registry" {
                default = Some(normalize_registry_url(url));
            } else if key.starts_with('@') && key.ends_with(":registry") {
                of_scopes.insert(key, normalize_registry_url(url));
            }
        }
        of_scopes.retain(|key, _| !env.scoped.iter().any(|(scope, _)| scope == key));
        let is_free = |url: &&String| !of_scopes.values().any(|it| it == *url);
        let of_file = file.whole.last().filter(is_free);
        let mut of_env: Vec<&String> = env.whole.iter().filter(is_free).collect();
        if let Some(default) = default.filter(|_| of_env.len() > 1) {
            of_env.retain(|url| **url == default);
        }
        let entries = |logins: &SavedLogins, default: Option<&String>| {
            let default = default.map(|url| ("registry".to_string(), url.clone()));
            logins.scoped.iter().cloned().chain(default).collect()
        };
        Self {
            beneath: entries(file, of_file),
            above: entries(env, of_env.last().copied()),
        }
    }
}

/// [`LoginRegistries`] of the logins in `global_yaml`, pnpm's `config.yaml`, and in this
/// process's environment. `set` is as in [`LoginRegistries::new`].
pub fn login_registries(
    global_yaml: &BTreeMap<String, yaml_serde::Value>,
    set: &[(String, String)],
) -> LoginRegistries {
    let file = SavedLogins::from_yaml(global_yaml).unwrap_or_default();
    let env = SavedLogins::from_env(&aube_util::env::utf8_vars()).unwrap_or_default();
    let set = set.iter().map(|(key, url)| (key.as_str(), url.as_str()));
    LoginRegistries::new(&file, &env, set)
}

/// Why the logins that pnpm would read here can't be, if they can't. pnpm stops then, since
/// a package would be asked for without one, or at another registry.
pub fn check_saved_logins() -> Result<(), String> {
    SavedLogins::from_yaml(&load_global_config_yaml())?;
    SavedLogins::from_env(&aube_util::env::utf8_vars()).map(drop)
}

/// Whether `url` is a registry's and nothing else: no login, query or fragment.
fn is_plain_registry_url(url: &reqwest::Url) -> bool {
    matches!(url.scheme(), "http" | "https")
        && url.username().is_empty()
        && url.password().is_none()
        && url.query().is_none()
        && url.fragment().is_none()
}
