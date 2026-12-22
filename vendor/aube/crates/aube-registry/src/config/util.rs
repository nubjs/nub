use super::load::expand_userconfig_path;
use std::path::Path;

/// Map an empty string to `None` so a blank `.npmrc` value like
/// `https-proxy=` reliably *unsets* the field instead of installing an
/// unparseable empty URL into the reqwest builder. Trimming matches
/// npm's own line handling.
pub(super) fn non_empty(s: String) -> Option<String> {
    let t = s.trim();
    if t.is_empty() {
        None
    } else {
        Some(t.to_string())
    }
}

/// Normalize the scheme-specific proxy settings. pnpm treats the
/// config-parser boolean/null spellings as unset instead of attempting
/// to parse them as proxy hostnames.
pub(super) fn proxy_url(s: String) -> Option<String> {
    non_empty(s).filter(|value| !matches!(value.as_str(), "false" | "null"))
}

pub(super) fn pem_value(s: String) -> String {
    s.replace("\\n", "\n")
}

/// Read a client certificate or key that the config names by path: `.npmrc`'s
/// `certfile` / `keyfile`, or Yarn's `httpsCertFilePath` / `httpsKeyFilePath`.
/// A file that can't be read is not fatal. The request goes out without the
/// identity, as npm sends it, and the warning names the path.
pub(super) fn read_pem(path: &str) -> Option<String> {
    let path = path.trim();
    if path.is_empty() {
        return None;
    }
    let reason = match std::fs::read_to_string(path) {
        Ok(content) if !content.trim().is_empty() => return Some(content),
        Ok(_) => "file is empty".to_string(),
        Err(e) => e.to_string(),
    };
    tracing::warn!(
        code = aube_codes::warnings::WARN_AUBE_INVALID_CLIENT_CERT,
        "ignoring client cert/key file {path:?}: {reason}"
    );
    None
}

/// Resolve a path written in a config file against that file's directory `dir`.
/// A rooted path is returned as written. A leading `~/` expands to `home`, and
/// is an ordinary relative path when the caller gives none.
pub(super) fn resolve_config_path(dir: &Path, value: String, home: Option<&Path>) -> String {
    if value.trim().is_empty() {
        return value;
    }
    let path = expand_userconfig_path(&value, home).unwrap_or_else(|| value.trim().into());
    if path.has_root() {
        path.to_string_lossy().into_owned()
    } else {
        dir.join(path).to_string_lossy().into_owned()
    }
}
