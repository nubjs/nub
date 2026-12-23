//! Locked packages that another registry gave than the one that is asked for them.

use crate::{FxHashSet, Resolver};
use aube_lockfile::{AskedPackage, LockedPackage, LockfileGraph};
use aube_registry::RegistryPackage;
use aube_registry::client::RegistryClient;
use aube_util::NamedRegistry;
use aube_util::url::is_same_registry;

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
