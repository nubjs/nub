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

/// Parse a .npmrc file into key=value pairs, read as npm's `ini` reads it
/// (`aube_ini`). `${VAR}` expansion runs after decoding, as in npm, so a
/// commented-out reference is never expanded.
fn parse_npmrc_inner(
    path: &Path,
    expand_env: bool,
) -> Result<Vec<(String, String)>, std::io::Error> {
    let content = std::fs::read_to_string(path)?;
    let entries = aube_ini::entries(&content)
        .map(|(key, value)| {
            (
                maybe_substitute_env(&key, expand_env),
                maybe_substitute_env(&value, expand_env),
            )
        })
        .collect();
    Ok(aube_settings::values::fold_npmrc_lists(entries))
}

fn maybe_substitute_env(value: &str, expand_env: bool) -> String {
    if expand_env {
        substitute_env(value)
    } else {
        value.to_string()
    }
}

/// Substitute ${VAR} references with environment variable values.
pub(super) fn substitute_env(value: &str) -> String {
    let mut result = String::with_capacity(value.len());
    let mut chars = value.chars().peekable();

    while let Some(c) = chars.next() {
        if c == '$' && chars.peek() == Some(&'{') {
            chars.next(); // consume '{'
            let mut var_name = String::new();
            for c in chars.by_ref() {
                if c == '}' {
                    break;
                }
                var_name.push(c);
            }
            if let Ok(val) = std::env::var(&var_name) {
                result.push_str(&val);
            }
        } else {
            result.push(c);
        }
    }

    result
}
