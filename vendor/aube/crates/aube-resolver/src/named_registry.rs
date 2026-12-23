//! Locked packages that another registry gave than the one that is asked for them.

use crate::FxHashSet;
use aube_lockfile::{AskedPackage, LockedPackage, LockfileGraph};
use aube_registry::client::RegistryClient;
use aube_util::NamedRegistry;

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

/// Whether `locked` is from `registry`, or from the configured one with `None`.
pub(crate) fn is_from(
    client: &RegistryClient,
    locked: &LockedPackage,
    registry: Option<&NamedRegistry>,
) -> bool {
    match (locked.named_registry(), registry) {
        (Some(alias), Some(registry)) => alias == registry.alias,
        (None, Some(registry)) => {
            let address = locked.tarball_url.as_deref();
            client.may_be_from(locked.registry_name(), address, registry)
        }
        (alias, None) => alias.is_none(),
    }
}
