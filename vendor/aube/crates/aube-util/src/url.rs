use std::borrow::Cow;
use std::ops::Range;

/**
 * Redact bearer credentials from a URL before it lands in error
 * messages, trace logs, or diagnostic output.
 *
 * Three credential shapes are scrubbed:
 *   - `user:password@host` userinfo (Artifactory, Nexus, JFrog,
 *     GitHub Packages, scoped npm registries with embedded auth).
 *   - Sensitive query parameters (`token`, `auth`, `api_key`,
 *     `apikey`, `access_token`) — values are replaced with `***`.
 *   - Returns the input unchanged when no credential pattern is
 *     present.
 */
pub fn redact_url(url: &str) -> String {
    let after_userinfo = redact_userinfo(url);
    redact_query_tokens(&after_userinfo)
}

/// An HTTP(S) `url` without the login in it, which says how to reach a resource
/// and not which one it is. SSH's `git@` is part of the address and stays.
pub fn without_login(url: &str) -> Cow<'_, str> {
    let scheme = url.strip_prefix("git+").unwrap_or(url);
    match userinfo(url) {
        Some(login) if scheme.starts_with("https:") || scheme.starts_with("http:") => {
            Cow::Owned(format!("{}{}", &url[..login.start], &url[login.end..]))
        }
        _ => Cow::Borrowed(url),
    }
}

/**
 * Redact only the `user:password@` portion of `url`, if any.
 */
fn redact_userinfo(url: &str) -> String {
    match userinfo(url) {
        Some(login) => format!("{}***@{}", &url[..login.start], &url[login.end..]),
        None => url.to_string(),
    }
}

/// Where `url` holds its `user:password@`, the `@` included, in both the
/// fully-qualified (`scheme://user:pw@host`) and scheme-relative
/// (`//user:pw@host`) forms.
fn userinfo(url: &str) -> Option<Range<usize>> {
    let start = match url.find("://") {
        Some(scheme_end) => scheme_end + 3,
        None if url.starts_with("//") => 2,
        None => return None,
    };
    let authority = url[start..].split(['/', '?', '#']).next()?;
    Some(start..start + authority.rfind('@')? + 1)
}

/**
 * Replace the value of any well-known credential query parameter with
 * `***`. Matching is case-insensitive on the parameter name.
 */
fn redact_query_tokens(url: &str) -> String {
    let Some(qpos) = url.find('?') else {
        return url.to_string();
    };
    let (head, query_full) = url.split_at(qpos);
    let query = &query_full[1..];
    // Keep the optional fragment intact.
    let (query_only, fragment) = match query.find('#') {
        Some(h) => (&query[..h], &query[h..]),
        None => (query, ""),
    };
    const SENSITIVE: &[&str] = &["token", "auth", "api_key", "apikey", "access_token"];
    let mut out = String::with_capacity(url.len());
    out.push_str(head);
    out.push('?');
    let mut first = true;
    for pair in query_only.split('&') {
        if !first {
            out.push('&');
        }
        first = false;
        if let Some(eq) = pair.find('=') {
            let (k, v) = pair.split_at(eq);
            let lower = k.to_ascii_lowercase();
            if SENSITIVE.iter().any(|s| lower == *s) {
                out.push_str(k);
                out.push_str("=***");
                let _ = v;
            } else {
                out.push_str(pair);
            }
        } else {
            out.push_str(pair);
        }
    }
    out.push_str(fragment);
    out
}

#[cfg(test)]
mod tests {
    use super::{redact_url, without_login};

    #[test]
    fn a_login_is_dropped_from_a_web_address_alone() {
        for (url, without) in [
            ("https://me:token@github.com/o/r", "https://github.com/o/r"),
            (
                "git+http://me:p@ss@git.acme.dev/r#v1",
                "git+http://git.acme.dev/r#v1",
            ),
            ("https://github.com/o/r@v1", "https://github.com/o/r@v1"),
            (
                "git+ssh://git@github.com/o/r",
                "git+ssh://git@github.com/o/r",
            ),
        ] {
            assert_eq!(without_login(url), without);
        }
    }

    #[test]
    fn passthrough_when_no_userinfo() {
        assert_eq!(
            redact_url("https://registry.example.com/foo"),
            "https://registry.example.com/foo"
        );
    }

    #[test]
    fn redacts_user_and_password() {
        let input = format!("https://user:hunter2{}host.example.com/x", '\u{40}');
        let expected = format!("https://***{}host.example.com/x", '\u{40}');
        assert_eq!(redact_url(&input), expected);
    }

    #[test]
    fn does_not_redact_at_in_path() {
        let input = format!("https://host/foo{}1.0.0/bar", '\u{40}');
        assert_eq!(redact_url(&input), input);
    }

    #[test]
    fn redacts_userinfo_with_ipv6_host() {
        let input = format!("https://tok{}[::1]:8443/x", '\u{40}');
        let expected = format!("https://***{}[::1]:8443/x", '\u{40}');
        assert_eq!(redact_url(&input), expected);
    }

    #[test]
    fn redacts_scheme_relative_userinfo() {
        let input = format!("//user:pw{}host.example.com/x", '\u{40}');
        let expected = format!("//***{}host.example.com/x", '\u{40}');
        assert_eq!(redact_url(&input), expected);
    }

    #[test]
    fn redacts_query_token() {
        assert_eq!(
            redact_url("https://reg.example.com/x?token=abc123&v=1"),
            "https://reg.example.com/x?token=***&v=1"
        );
    }

    #[test]
    fn redacts_query_auth_case_insensitive() {
        assert_eq!(
            redact_url("https://reg.example.com/x?Auth=secret"),
            "https://reg.example.com/x?Auth=***"
        );
    }

    #[test]
    fn redacts_query_apikey_alias() {
        assert_eq!(
            redact_url("https://reg.example.com/x?apikey=abc&api_key=def"),
            "https://reg.example.com/x?apikey=***&api_key=***"
        );
    }

    #[test]
    fn preserves_fragment_when_redacting_query() {
        assert_eq!(
            redact_url("https://reg.example.com/x?token=abc#section"),
            "https://reg.example.com/x?token=***#section"
        );
    }

    #[test]
    fn passthrough_when_query_has_no_sensitive_keys() {
        assert_eq!(
            redact_url("https://reg.example.com/x?foo=1&bar=2"),
            "https://reg.example.com/x?foo=1&bar=2"
        );
    }
}
