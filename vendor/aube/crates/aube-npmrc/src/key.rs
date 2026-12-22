//! The `//host[:port]/path` keys `.npmrc` files per-registry settings under
//! (`//registry.example.com/:_authToken`). The install engine and the
//! launcher's own registry lookups both spell a key through here, so a token
//! reaches the same registries from either.
//!
//! A registry URL's key is npm's nerf-dart: the scheme is dropped and so is
//! its default port. The scheme and host are case-insensitive, as `new URL()`
//! reads them for npm and pnpm, so `HTTPS://Registry.Example.com/` keys as
//! `//registry.example.com/`. The host of an `.npmrc` key is lowercased too.
//! npm and pnpm compare that key as written, so `//Registry.Example.com/`
//! authenticates nothing there; a host names the same server in any case, so
//! matching it sends the token nowhere new. The userinfo and the path are
//! case-sensitive and stay as written.

/// The key `.npmrc` files `url`'s settings under: `https://Host:443/npm/`
/// keys as `//host/npm/`, `http://host:80/` as `//host/`, and a non-default
/// port stays. A URL with neither scheme is read as a key already.
pub fn registry_key(url: &str) -> String {
    match split_scheme(url) {
        Some((rest, port)) => credential_key(rest, &[port]),
        None => credential_key(url, &[]),
    }
}

/// `key` (`//[userinfo@]host[:port]/path`) with its host lowercased and the
/// first of `default_ports` (`":443"`) that ends its authority dropped. A key
/// without the leading `//` is returned as written.
pub fn credential_key(key: &str, default_ports: &[&str]) -> String {
    let Some(after) = key.strip_prefix("//") else {
        return key.to_string();
    };
    let (authority, path) = after.split_at(after.find('/').unwrap_or(after.len()));
    let authority = default_ports
        .iter()
        .find_map(|port| authority.strip_suffix(port))
        .unwrap_or(authority);
    let (userinfo, host) = authority.split_at(authority.rfind('@').map_or(0, |at| at + 1));
    format!("//{userinfo}{}{path}", host.to_ascii_lowercase())
}

/// The default port of `url`'s scheme as the suffix a key would carry
/// (`":443"` for `https:`), or `None` for any other scheme.
pub fn default_port(url: &str) -> Option<&'static str> {
    split_scheme(url).map(|(_, port)| port)
}

/// `url` after an `https:` or `http:` scheme (in any case), and that scheme's
/// default port.
fn split_scheme(url: &str) -> Option<(&str, &'static str)> {
    [("https:", ":443"), ("http:", ":80")]
        .into_iter()
        .find_map(|(scheme, port)| {
            let (head, rest) = url.split_at_checked(scheme.len())?;
            head.eq_ignore_ascii_case(scheme).then_some((rest, port))
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_key_reads_the_scheme_and_host_in_any_case_and_drops_the_default_port() {
        for (url, key) in [
            ("HTTPS://Reg.Example:443/npm/", "//reg.example/npm/"),
            ("http://Host:80/x/", "//host/x/"),
            ("https://host:80/x/", "//host:80/x/"),
            ("http://host:443/x/", "//host:443/x/"),
            (
                "https://u:Pass@Reg.Example/Repo/",
                "//u:Pass@reg.example/Repo/",
            ),
        ] {
            assert_eq!(registry_key(url), key, "{url}");
        }
        assert_eq!(
            credential_key("//Host.Example:80/Repo/", &[":443", ":80"]),
            "//host.example/Repo/"
        );
        assert_eq!(credential_key("//Host:8443/", &[":443"]), "//host:8443/");
        assert_eq!(registry_key("file:/Some/Dir"), "file:/Some/Dir");
    }
}
