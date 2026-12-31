mod apply;
mod env;
mod fetch;
mod load;
mod npmrc;
mod replace_host;
mod saved_logins;
mod token;
mod types;
mod url;
mod util;
mod yarnrc;

#[cfg(test)]
mod tests;

pub use apply::{inherited_npmrc_value, is_registry_npmrc_key};
pub use fetch::FetchPolicy;
pub use load::{
    SplitNpmrcEntries, beneath_own_npmrc, env_config_entries, is_pnpm11_npmrc_readable_key,
    is_read_from_pnpm11_npmrc, load_global_config_yaml, load_npmrc_entries,
    load_npmrc_entries_split, load_project_npmrc_entries, load_user_npmrc_entries,
    load_user_npmrc_settings, npm_reads_as_off, npm_setting, npmrc_home, npmrc_setting_counts,
    reread_npmrc, user_npmrc_path, workspace_yaml_entries, workspace_yaml_registries,
    yaml_registries,
};
pub use replace_host::ReplaceRegistryHost;
pub use saved_logins::{LoginRegistries, check_saved_logins, login_registries};
pub use types::{AuthConfig, NpmConfig, TlsConfig};
pub use url::{normalize_registry_url_pub, registry_uri_key_pub};

pub(crate) use token::run_token_helper;
pub(crate) use url::lookup_by_uri_prefix;
pub use url::npmrc_token_key_scope;

#[cfg(test)]
use env::npm_config_env_entries_from;
#[cfg(test)]
use load::{
    GlobalNpmrcPaths, expand_userconfig_path, load_npmrc_entries_tagged_with_globals,
    load_npmrc_entries_tagged_with_home, load_npmrc_entries_with_home, resolve_global_npmrc_paths,
    test_pnpm_global_auth_ini_path, userconfig_override_from_env,
};
#[cfg(test)]
use npmrc::{parse_npmrc, parse_npmrc_untrusted, substitute_env, substitute_env_as};
#[cfg(test)]
use token::sanitize_token_helper;
#[cfg(test)]
use url::{is_public_npmjs_url, normalize_registry_url, package_scope, registry_uri_key};
#[cfg(test)]
use yarnrc::{
    load_yarnrc_entries_split_with_home, translate_classic_yarnrc_content, yarn_env_entries_from,
};
