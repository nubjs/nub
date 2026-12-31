use std::borrow::Cow;
use std::ops::Range;

/**
 * Redact bearer credentials from a URL before it lands in error
 * messages, trace logs, or diagnostic output.
 *
 * Three credential shapes are scrubbed:
 *   - `user:password@host` userinfo (Artifactory, Nexus, JFrog,
 *     GitHub Packages, scoped npm registries with embedded auth).
 *   - Query parameters that give access, by [`redact_query`] — values
 *     are replaced with `***`.
 *   - Returns the input unchanged when no credential pattern is
 *     present.
 */
pub fn redact_url(url: &str) -> String {
    let after_userinfo = redact_userinfo(url);
    redact_query(&after_userinfo)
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

/// `url` with nothing in it that gives access: no login ([`without_login`]), and
/// `***` for a token in the query.
pub fn without_credentials(url: &str) -> String {
    redact_query(&without_login(url))
}

/// The address of a proxy without the login in it. A proxy may have any scheme or none.
/// One whose password needs quoting is no URL, or names another host, so all that comes
/// before the last `@` is the login. In `http://a:80/b@c` that can be a host and a path
/// just as well, and `***` stands for it.
pub fn proxy_without_login(proxy: &str) -> Cow<'_, str> {
    let Some(login) = proxy.rfind('@') else {
        return Cow::Borrowed(proxy);
    };
    let is_scheme = |scheme: &&str| !scheme.contains([':', '@', '/']);
    let scheme = proxy.split_once("://").map(|(scheme, _)| scheme);
    let start = match scheme.filter(is_scheme) {
        Some(scheme) => scheme.len() + "://".len(),
        None if proxy.starts_with("//") => 2,
        None => 0,
    };
    let address = reqwest::Url::parse(&format!("http://{}", &proxy[start..]));
    let has_none = address.is_ok_and(|url| url.username().is_empty() && url.password().is_none());
    let hidden = if has_none { "***@" } else { "" };
    let (scheme, address) = (&proxy[..start], &proxy[login + 1..]);
    Cow::Owned(format!("{scheme}{hidden}{address}"))
}

/// The lowercased `host[:port]` key of a registry or tarball URL, or `None`
/// when the string can't be parsed as a URL with a host. Userinfo
/// (`user:pass@`) is dropped.
///
/// This is the ONE host-comparison key the resolver's tarball-URL persistence
/// gate and the frozen-install verify-skip gate must share, through
/// `RegistryClient::is_pinned_elsewhere`. They decide the
/// same question at different phases — "does this package's tarball host match
/// its config-derived registry host?" — and if they extracted the host
/// differently (case, userinfo, port) a mixed-case named-registry host
/// (`NPM.Work.net` vs `npm.work.net`) would make the writer persist the URL
/// while the frozen side re-verified against the default registry and 404'd.
pub fn registry_host_key(url: &str) -> Option<String> {
    let parsed = reqwest::Url::parse(url).ok()?;
    let host = parsed.host_str()?.to_ascii_lowercase();
    Some(match parsed.port() {
        Some(port) => format!("{host}:{port}"),
        None => host,
    })
}

/// How much of `url` is the address of `registry`, or `None` outside it. Where
/// registries share a host, each under its own path, `url` belongs to the one
/// that has the most of it.
pub fn registry_share(url: &str, registry: &str) -> Option<usize> {
    if registry_host_key(url)? != registry_host_key(registry)? {
        return None;
    }
    let (url, registry) = (
        reqwest::Url::parse(url).ok()?,
        reqwest::Url::parse(registry).ok()?,
    );
    let root = registry.path().trim_end_matches('/');
    let rest = url.path().strip_prefix(root)?;
    (rest.is_empty() || rest.starts_with('/')).then_some(root.len())
}

/// Whether two registries that a configuration spells are one: the scheme and the host in
/// either case, with or without the last slash.
pub fn is_same_registry(left: &str, right: &str) -> bool {
    let key = |url: &str| {
        let mut url = reqwest::Url::parse(url).ok()?;
        let path = format!("{}/", url.path().trim_end_matches('/'));
        url.set_path(&path);
        Some(url)
    };
    left == right || key(left).is_some_and(|left| Some(left) == key(right))
}

/// The address that npm derives for the archive of a package:
/// `{registry}/{name}/-/{name without its scope}-{version}.tgz`.
pub fn registry_tarball(registry: &str, name: &str, version: &str) -> String {
    let registry = registry.trim_end_matches('/');
    let (scope, unscoped) = name.split_once('/').unwrap_or_default();
    let unscoped = if scope.starts_with('@') {
        unscoped
    } else {
        name
    };
    format!("{registry}/{name}/-/{unscoped}-{version}.tgz")
}

/// The name and the version in an address that [`registry_tarball`] makes. Registries
/// also spell the slash of a scoped name `%2f`.
pub fn registry_tarball_package(url: &str) -> Option<(String, &str)> {
    let (package, file) = url.split(['?', '#']).next()?.rsplit_once("/-/")?;
    let (above, last) = package.rsplit_once('/')?;
    let mut name = last.replace("%2f", "/").replace("%2F", "/");
    if let Some(scope) = above.rsplit('/').next().filter(|it| it.starts_with('@')) {
        name = format!("{scope}/{name}");
    }
    let unscoped = name.rsplit('/').next()?;
    // Artifactory repeats the scope in front of the file.
    let file = file.rsplit('/').next()?;
    let version = file.strip_prefix(unscoped)?.strip_prefix('-')?;
    let version = version.strip_suffix(".tgz")?;
    Some((name, version))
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
 * Replace the value of any query parameter that gives access with `***`.
 * The last word of its name tells, in either case: `token` covers
 * `access_token` and `X-Amz-Security-Token`, and `signature` those of the
 * addresses that S3, Google Cloud Storage and CloudFront sign. Azure calls
 * its own `sig`, and GitHub adds a `jwt`.
 */
pub fn redact_query(url: &str) -> String {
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
    const SENSITIVE: &[&str] = &[
        "token",
        "auth",
        "api_key",
        "apikey",
        "signature",
        "sig",
        "jwt",
    ];
    let gives_access = |name: &str| {
        let name = name.to_ascii_lowercase();
        let mut before = SENSITIVE.iter().filter_map(|word| name.strip_suffix(word));
        before.any(|before| before.is_empty() || before.ends_with(['-', '_']))
    };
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
            let k = &pair[..eq];
            if gives_access(k) {
                out.push_str(k);
                out.push_str("=***");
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
    use super::{
        proxy_without_login, redact_url, registry_tarball, registry_tarball_package, without_login,
    };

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
    fn a_proxys_address_loses_its_login_however_it_is_written() {
        for (proxy, without) in [
            (
                "http://me:p@ss/w@proxy.acme.dev:80/",
                "http://proxy.acme.dev:80/",
            ),
            (
                "socks5://me@proxy.acme.dev:1080",
                "socks5://proxy.acme.dev:1080",
            ),
            ("//me:pass@proxy.acme.dev", "//proxy.acme.dev"),
            ("me:pass@proxy.acme.dev:80", "proxy.acme.dev:80"),
            ("me:a://b@proxy.acme.dev:80", "proxy.acme.dev:80"),
            ("http://proxy.acme.dev:80/", "http://proxy.acme.dev:80/"),
            ("http://me:p/ss@proxy.acme.dev", "http://proxy.acme.dev"),
            // The start of a password, or a port and a path.
            (
                "http://me:12/ss@proxy.acme.dev",
                "http://***@proxy.acme.dev",
            ),
            ("me:12/ss@proxy.acme.dev:80", "***@proxy.acme.dev:80"),
            ("http://me/ss@proxy.acme.dev", "http://***@proxy.acme.dev"),
        ] {
            assert_eq!(proxy_without_login(proxy), without);
        }
    }

    #[test]
    fn a_registry_address_names_a_package_and_a_version() {
        let read = registry_tarball_package;
        for name in ["acorn", "@acme/tool-kit"] {
            let url = registry_tarball("https://npm.example.com/api/", name, "1.0.0-rc.1");
            assert_eq!(read(&url), Some((name.to_string(), "1.0.0-rc.1")));
        }
        let tool = Some(("@acme/tool".to_string(), "1.2.3"));
        let host = "https://npm.example.com";
        assert_eq!(
            read(&format!("{host}/@acme%2ftool/-/tool-1.2.3.tgz?a=b#c")),
            tool
        );
        assert_eq!(
            read(&format!("{host}/@acme/tool/-/@acme/tool-1.2.3.tgz")),
            tool
        );
        for other in [
            "tool-1.2.3.tgz",
            "tool/-/other-1.2.3.tgz",
            "tool/-/tool.tgz",
        ] {
            assert_eq!(read(&format!("{host}/{other}")), None, "{other}");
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
    fn redacts_what_a_signed_address_gives_access_with() {
        for (signed, redacted) in [
            (
                "X-Amz-Credential=id&X-Amz-Security-Token=abc&X-Amz-Signature=def",
                "X-Amz-Credential=id&X-Amz-Security-Token=***&X-Amz-Signature=***",
            ),
            (
                "AWSAccessKeyId=id&Signature=abc&Expires=1",
                "AWSAccessKeyId=id&Signature=***&Expires=1",
            ),
            (
                "X-Goog-Expires=1&X-Goog-Signature=abc",
                "X-Goog-Expires=1&X-Goog-Signature=***",
            ),
            ("sv=2024&sig=abc&jwt=def", "sv=2024&sig=***&jwt=***"),
            ("design=1&tokens=2&author=3", "design=1&tokens=2&author=3"),
        ] {
            let url = |query: &str| format!("https://files.example.com/dep.tgz?{query}");
            assert_eq!(redact_url(&url(signed)), url(redacted));
        }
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
