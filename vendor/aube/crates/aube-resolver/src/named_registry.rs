//! Which registry gives a package, and locked packages that another one gave.

use crate::{FxHashSet, Resolver};
use aube_lockfile::{AskedPackage, LockedPackage, LockfileGraph};
use aube_registry::RegistryPackage;
use aube_registry::client::RegistryClient;
use aube_util::NamedRegistry;
use aube_util::url::{is_same_registry, registry_tarball, registry_tarball_package};

impl Resolver {
    /// The package that a dependency on `name` with a plain range gets, as its key has it.
    /// `by_address` is what [`aube_lockfile::keys_go_by_address`] says.
    pub(crate) fn plain_package(&self, name: &str, by_address: bool) -> RegistryPackage {
        let package = RegistryPackage::configured(name);
        match by_address {
            true => self.client.in_key(package),
            false => package,
        }
    }

    /// [`RegistryClient::named_request`], with the package as its key has it.
    pub(crate) fn named_request(
        &self,
        name: &str,
        spec: &str,
        by_address: bool,
    ) -> Option<(RegistryPackage, String)> {
        let (package, range) = self.client.named_request(name, spec)?;
        match by_address {
            true => Some((self.client.in_key(package), range)),
            false => Some((package, range)),
        }
    }

    /// [`archived_version`], for a lockfile that has the version. See
    /// [`Self::with_archives_by_version`].
    pub(crate) fn archived_version(&self, name: &str, address: &str) -> Option<(String, String)> {
        let archived = || archived_version(&self.client, name, address);
        self.archives_by_version.then(archived).flatten()
    }
}

/// The package and version whose archive is at `address`, where that is on the registry
/// that a dependency on `name` goes to.
///
/// `None` for a package that goes to another registry by its own name: there it could be
/// somebody else's.
pub fn archived_version(
    client: &RegistryClient,
    name: &str,
    address: &str,
) -> Option<(String, String)> {
    if !address.starts_with("http") {
        return None;
    }
    let registry = client.config_registry_for(name);
    let address = address.split(['?', '#']).next()?;
    let address = address.replace("%2f", "/").replace("%2F", "/");
    let (package, version) = registry_tarball_package(&address)?;
    let is_there = registry_tarball(registry, &package, version) == address
        && client.config_registry_for(&package) == registry
        && node_semver::Version::parse(version).is_ok();
    is_there.then(|| (package, version.to_string()))
}

/// The packages of `graph` that an install takes from the configured registry, or from
/// another named one, although the dependency they are locked for asks one of the
/// `namedRegistries`. One can still be right, where the named registry hands out
/// addresses of the configured one.
pub fn misplaced_packages<'a>(
    graph: &'a LockfileGraph,
    client: &RegistryClient,
) -> Vec<AskedPackage<'a>> {
    let mut asked = graph.asked_packages(client.named_registries());
    asked.retain(|it| !is_from(client, it.locked, Some(&it.registry)));
    asked
}

/// The keys of the packages in `graph` that a resolve takes from somewhere else:
/// [`misplaced_packages`], and those of a registry that the project no longer declares.
pub(crate) fn abandoned_packages<'a>(
    graph: &'a LockfileGraph,
    client: &RegistryClient,
) -> FxHashSet<&'a str> {
    let undeclared = graph.undeclared_packages(client.named_registries());
    let misplaced = misplaced_packages(graph, client);
    let misplaced = misplaced.into_iter().map(|it| it.locked);
    let abandoned = undeclared.chain(misplaced);
    abandoned.map(|locked| locked.dep_path.as_str()).collect()
}

/// `graph` with the keys that a resolve gives its packages, or `None` if it has them. One
/// from an older pnpm, or from before the project gave the registry a name, can have others.
pub(crate) fn by_address(graph: &LockfileGraph, client: &RegistryClient) -> Option<LockfileGraph> {
    if !aube_lockfile::keys_go_by_address(graph.registries_in_keys) {
        return None;
    }
    graph.with_registries(|locked| {
        let alias = locked.named_registry();
        match client.package(locked.registry_name(), alias) {
            Ok(package) => client.in_key(package).registry().map(|it| it.alias.clone()),
            // The project doesn't declare it.
            Err(_) => alias.map(str::to_string),
        }
    })
}

/// Whether `locked` is from `registry`, or from the configured one with `None`.
pub(crate) fn is_from(
    client: &RegistryClient,
    locked: &LockedPackage,
    registry: Option<&NamedRegistry>,
) -> bool {
    match (locked.named_registry(), registry) {
        (Some(alias), Some(registry)) => {
            let named = client.named_registries().get(alias);
            alias == registry.alias
                || named.is_some_and(|it| is_same_registry(&it.url, &registry.url))
        }
        (None, Some(registry)) => {
            let address = locked.tarball_url.as_deref();
            client.may_be_from(locked.registry_name(), address, registry)
        }
        (alias, None) => alias.is_none(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use aube_registry::config::NpmConfig;
    use std::sync::Arc;

    /// An address that isn't exactly where the package's name leads could be anybody's.
    #[test]
    fn an_archive_where_its_name_leads_is_a_version() {
        let config = NpmConfig {
            registry: "https://npm.example.com/all/".to_string(),
            scoped_registries: [("@acme".to_string(), "https://acme.example.com/".to_string())]
                .into(),
            ..Default::default()
        };
        let client = Arc::new(RegistryClient::from_config(config));
        let resolver = Resolver::new(client.clone()).with_archives_by_version(true);
        let all = |rest: &str| format!("https://npm.example.com/all/{rest}");
        let acme = |rest: &str| format!("https://acme.example.com/{rest}");
        for (name, address, expected) in [
            ("a", all("a/-/a-1.0.0.tgz"), Some("a@1.0.0")),
            ("x", all("a/-/a-1.0.0.tgz"), Some("a@1.0.0")),
            ("a", all("a/-/a-1.0.0.tgz?x=1#y"), Some("a@1.0.0")),
            (
                "@acme/a",
                acme("@acme/a/-/a-1.0.0-rc.1.tgz"),
                Some("@acme/a@1.0.0-rc.1"),
            ),
            (
                "@acme/a",
                acme("@acme%2fa/-/a-1.0.0.tgz"),
                Some("@acme/a@1.0.0"),
            ),
            (
                "a",
                "https://npm.example.com/a/-/a-1.0.0.tgz".to_string(),
                None,
            ),
            (
                "a",
                "https://example.com/all/a/-/a-1.0.0.tgz".to_string(),
                None,
            ),
            ("a", all("a/-/b-1.0.0.tgz"), None),
            ("a", all("a/-/a-latest.tgz"), None),
            ("a", all("a/download/a-1.0.0.tgz"), None),
            ("a", "1.0.0".to_string(), None),
            // Each of these packages goes to the other registry by its own name.
            ("a", all("@acme/a/-/a-1.0.0.tgz"), None),
            ("a", acme("@acme/a/-/a-1.0.0.tgz"), None),
            ("@acme/a", acme("a/-/a-1.0.0.tgz"), None),
        ] {
            let found = resolver.archived_version(name, &address);
            let found = found.map(|(package, version)| format!("{package}@{version}"));
            assert_eq!(found.as_deref(), expected, "{name}: {address}");
        }
        let resolver = Resolver::new(client);
        assert_eq!(
            resolver.archived_version("a", &all("a/-/a-1.0.0.tgz")),
            None
        );
    }
}
