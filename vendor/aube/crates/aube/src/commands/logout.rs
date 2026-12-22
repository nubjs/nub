//! `aube logout` — remove a registry auth token from the user's `~/.npmrc`.
//!
//! Inverse of `aube login`. Strips `//host/:_authToken` or
//! `//host/:@scope:_authToken` (and, when a `--scope` is passed, the
//! matching `@scope:registry` mapping) from the user-level `.npmrc` in
//! place, leaving every other entry untouched.

use crate::commands::npmrc::{NpmrcEdit, registry_host_key, resolve_registry, user_npmrc_path};
use aube_registry::config::npmrc_token_key_scope;
use miette::miette;

#[derive(Debug, usage_rs::Args)]
pub struct LogoutArgs {
    /// Scope whose registry mapping should also be removed (e.g. `@myorg`).
    #[usage(long, value_name = "SCOPE")]
    pub scope: Option<String>,
    #[usage(flatten)]
    pub network: crate::cli_args::NetworkArgs,
}

pub async fn run(args: LogoutArgs) -> miette::Result<()> {
    args.network.install_overrides();
    if let Some(scope) = &args.scope
        && !scope.starts_with('@')
    {
        return Err(miette!("--scope must start with `@` (got `{scope}`)"));
    }

    let registry = resolve_registry(args.network.registry.as_deref(), args.scope.as_deref())?;
    let host_key = registry_host_key(&registry);

    let path = user_npmrc_path()?;
    if !path.exists() {
        eprintln!("No ~/.npmrc to edit; nothing to do");
        return Ok(());
    }

    let mut edit = NpmrcEdit::load(&path)?;
    // Stored keys match the way the config reader files them, so an entry
    // spelled `//Registry.Example.com/` or `//host:443/` goes too. Without
    // `--scope`, every token for the registry goes, scoped ones included.
    let removed_token = edit.remove_matching(|key| {
        npmrc_token_key_scope(key, &host_key).is_some_and(|stored| match &args.scope {
            Some(scope) => stored.is_some_and(|stored| stored.eq_ignore_ascii_case(scope)),
            None => true,
        })
    });
    let removed_scope = match &args.scope {
        Some(scope) => edit.remove_matching(|key| {
            key.strip_suffix(":registry")
                .is_some_and(|stored_scope| stored_scope.eq_ignore_ascii_case(scope))
        }),
        None => false,
    };

    if removed_token || removed_scope {
        edit.save(&path)?;
        eprintln!("Logged out of {registry}");
    } else {
        eprintln!("No credentials found for {registry}; nothing to do");
    }
    Ok(())
}
