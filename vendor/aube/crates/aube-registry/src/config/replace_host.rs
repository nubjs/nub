//! npm's `replace-registry-host`: which addresses in a lockfile stand for the
//! configured registry. By default registry.npmjs.org's do, so a lockfile written
//! against it installs from a company's mirror.

use std::borrow::Cow;

use reqwest::Url;

use super::NpmConfig;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum ReplaceRegistryHost {
    #[default]
    Never,
    Always,
    /// Those on `host`, below `root` if it isn't empty.
    At {
        host: String,
        root: String,
    },
}

impl ReplaceRegistryHost {
    pub(super) fn parse(value: &str) -> Self {
        let place = match value {
            "never" => return Self::Never,
            "always" => return Self::Always,
            "npmjs" => "registry.npmjs.org",
            place => place,
        };
        let (host, root) = match Url::parse(place) {
            Ok(url) => (
                url.host_str().unwrap_or_default().to_string(),
                url.path().trim_end_matches('/').to_string(),
            ),
            Err(_) => (place.to_string(), String::new()),
        };
        Self::At { host, root }
    }
}

impl NpmConfig {
    /// Where to download what a lockfile records at `recorded`. As in npm, the default
    /// registry takes its place even for a scope that has a registry of its own. A user
    /// name and password in the address were for the old host, and would go ahead of what
    /// is configured for the new one.
    pub fn locked_tarball_url<'a>(&self, recorded: &'a str) -> Cow<'a, str> {
        self.in_configured_registry(recorded)
            .map_or(Cow::Borrowed(recorded), Cow::Owned)
    }

    fn in_configured_registry(&self, recorded: &str) -> Option<String> {
        if self.replace_registry_host == ReplaceRegistryHost::Never {
            return None;
        }
        let mut url = Url::parse(recorded).ok()?;
        let registry = Url::parse(&self.registry).ok()?;
        let root = registry.path().trim_end_matches('/');
        let path = match &self.replace_registry_host {
            ReplaceRegistryHost::At { host, .. } if url.host_str() != Some(host) => return None,
            ReplaceRegistryHost::At { root: old, .. } if !old.is_empty() => below(&url, old)?,
            // An address that has the registry's own path keeps it.
            _ => below(&url, root).unwrap_or(url.path()),
        };
        let path = format!("{root}{path}");
        if url.origin() != registry.origin() {
            url.set_username("").ok()?;
            url.set_password(None).ok()?;
        }
        url.set_scheme(registry.scheme()).ok()?;
        url.set_host(registry.host_str()).ok()?;
        url.set_port(registry.port()).ok()?;
        url.set_path(&path);
        Some(url.into())
    }
}

/// The rest of `url`'s path below `root`.
fn below<'a>(url: &'a Url, root: &str) -> Option<&'a str> {
    let rest = url.path().strip_prefix(root)?;
    (rest.is_empty() || rest.starts_with('/')).then_some(rest)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Measured on npm 10.9.4, 11.20.0 and 12.2.3, but for the path of a URL, which is
    /// from npm's source.
    #[test]
    fn a_locked_address_is_replaced_as_npm_does() {
        let npmjs = "https://registry.npmjs.org/@acme/lib/-/lib-1.0.0.tgz";
        let old = "https://old.example.com/npm/lib/-/lib-1.0.0.tgz";
        for (setting, registry, recorded, expected) in [
            ("npmjs", "https://registry.npmjs.org/", npmjs, npmjs),
            (
                "npmjs",
                "http://127.0.0.1:4873/",
                npmjs,
                "http://127.0.0.1:4873/@acme/lib/-/lib-1.0.0.tgz",
            ),
            (
                "npmjs",
                "https://npm.example.com/repo/npm/",
                npmjs,
                "https://npm.example.com/repo/npm/@acme/lib/-/lib-1.0.0.tgz",
            ),
            ("npmjs", "https://npm.example.com/", old, old),
            ("never", "https://npm.example.com/", npmjs, npmjs),
            (
                "always",
                "https://npm.example.com/",
                old,
                "https://npm.example.com/npm/lib/-/lib-1.0.0.tgz",
            ),
            (
                "always",
                "https://npm.example.com/npm/",
                old,
                "https://npm.example.com/npm/lib/-/lib-1.0.0.tgz",
            ),
            (
                "old.example.com",
                "https://npm.example.com/",
                old,
                "https://npm.example.com/npm/lib/-/lib-1.0.0.tgz",
            ),
            ("old.example.com", "https://npm.example.com/", npmjs, npmjs),
            (
                "https://old.example.com/npm",
                "https://npm.example.com/repo/",
                old,
                "https://npm.example.com/repo/lib/-/lib-1.0.0.tgz",
            ),
            (
                "npmjs",
                "https://npm.example.com/",
                "https://user:secret@registry.npmjs.org/lib/-/lib-1.0.0.tgz",
                "https://npm.example.com/lib/-/lib-1.0.0.tgz",
            ),
            (
                "always",
                "https://npm.example.com/",
                "https://user:secret@npm.example.com/lib/-/lib-1.0.0.tgz",
                "https://user:secret@npm.example.com/lib/-/lib-1.0.0.tgz",
            ),
            (
                "https://old.example.com/np",
                "https://npm.example.com/repo/",
                old,
                old,
            ),
        ] {
            let config = NpmConfig {
                registry: registry.to_string(),
                replace_registry_host: ReplaceRegistryHost::parse(setting),
                ..Default::default()
            };
            let url = config.locked_tarball_url(recorded);
            assert_eq!(url, expected, "{setting}, {registry}");
        }
    }
}
