//! `aube logout` — remove a registry auth token from the user's `.npmrc`.
//!
//! Inverse of `aube login`. Strips `//host/:_authToken` or
//! `//host/:@scope:_authToken` (and, when a `--scope` is passed, the
//! matching `@scope:registry` mapping) from the user-level `.npmrc` in
//! place, leaving every other entry untouched. A login for the registry can
//! stand in other places too, which belong to the project or to another
//! package manager: those are named and left alone.

use crate::commands::npmrc::{NpmrcEdit, registry_host_key, resolve_registry, user_npmrc_path};
use aube_registry::config::{NpmConfig, npmrc_token_key_scope};
use miette::miette;

#[derive(Debug, usage_rs::Args)]
pub struct LogoutArgs {
    /// Also remove this scope's registry.
    #[usage(long, value_name = "SCOPE")]
    pub scope: Option<String>,
    #[usage(flatten)]
    pub network: crate::cli_args::RegistryArgs,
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
    let had_npmrc = path.exists();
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

    let removed = removed_token || removed_scope;
    if removed {
        edit.save(&path)?;
    }
    let cwd = crate::dirs::project_root_or_cwd().unwrap_or_else(|_| ".".into());
    let places = NpmConfig::login_places(&cwd, &registry, args.scope.as_deref());
    match (removed, places.is_empty()) {
        (true, true) => eprintln!("Logged out of {registry}"),
        (true, false) => {
            eprintln!("Removed the login for {registry} from {}", path.display())
        }
        (false, true) if had_npmrc => {
            eprintln!("No credentials found for {registry}; nothing to do")
        }
        (false, true) => eprintln!("No {} to edit; nothing to do", path.display()),
        (false, false) => {}
    }
    for place in places {
        eprintln!("There is still a login for {registry} in {place}. Remove it there to log out.");
    }
    Ok(())
}
