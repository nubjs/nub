use super::util::resolve_config_path;
use std::path::Path;

/// Parse a trusted .npmrc file into key=value pairs.
///
/// User/global config may use npm's environment variable substitution
/// (`${VAR}`) for dynamic registry hosts or tokens. Project-controlled
/// files must use [`parse_npmrc_untrusted`] so a cloned repository
/// cannot expand the caller's environment into registry destinations
/// or credentials.
pub(super) fn parse_npmrc(path: &Path) -> Result<Vec<(String, String)>, std::io::Error> {
    parse_npmrc_inner(path, true)
}

/// Parse a repository-controlled .npmrc file without `${VAR}` expansion.
pub(super) fn parse_npmrc_untrusted(path: &Path) -> Result<Vec<(String, String)>, std::io::Error> {
    parse_npmrc_inner(path, false)
}

/// Parse a .npmrc file into key=value pairs, decoded as npm decodes them
/// ([`aube_npmrc::entries`]) and, for a trusted file, with `${VAR}` expanded.
/// A relative certificate path comes back resolved against the file's own
/// directory, as pnpm 11 resolves it. npm and pnpm 10 use the working directory,
/// which finds the same file from the project root and nothing from anywhere
/// else.
fn parse_npmrc_inner(
    path: &Path,
    expand_env: bool,
) -> Result<Vec<(String, String)>, std::io::Error> {
    let content = std::fs::read_to_string(path)?;
    let entries = aube_npmrc::entries(&content)
        .into_iter()
        .map(|(key, value)| {
            if expand_env {
                (substitute_env(&key), substitute_env(&value))
            } else {
                (key, value)
            }
        })
        .map(|(key, value)| {
            let value = match path.parent() {
                Some(dir) if names_certificate_file(&key) => resolve_config_path(dir, value),
                _ => value,
            };
            (key, value)
        })
        .collect();
    Ok(aube_settings::values::fold_npmrc_lists(entries))
}

/// `cafile`, for every registry, or a per-registry `//host/:cafile`,
/// `:certfile` or `:keyfile`.
fn names_certificate_file(key: &str) -> bool {
    match key.rsplit_once(':') {
        Some((uri, field)) => {
            uri.starts_with("//") && matches!(field, "cafile" | "caFile" | "certfile" | "keyfile")
        }
        None => matches!(key, "cafile" | "caFile"),
    }
}

/// Substitute `${VAR}` references with environment variable values, as the
/// incumbent package manager reads them ([`aube_npmrc::Env`]).
pub(super) fn substitute_env(value: &str) -> String {
    substitute_env_as(value, aube_util::engine_context().npmrc_lossy_env)
}

/// [`substitute_env`] with the reading named, so tests need not flip the
/// process-wide engine context.
pub(super) fn substitute_env_as(value: &str, lossy: bool) -> String {
    let env = if lossy {
        aube_npmrc::Env::Pnpm11
    } else {
        aube_npmrc::Env::Npm
    };
    aube_npmrc::expand(value, env, |name| std::env::var(name).ok())
}
