//! Locked packages that a named registry was asked for and did not give.

use crate::parse_named_registry_spec;
use crate::semver_util::version_satisfies;
use aube_lockfile::{LockedPackage, LockfileGraph};
use aube_util::overrides::{Above, Blocks};
use std::collections::BTreeMap;

/// A locked package that an install takes from the configured registry, although
/// the dependency it is locked for asks one of the `namedRegistries`.
///
/// The lockfile keeps the address of every package from outside the configured
/// registry, pnpm's own files before 11.20 included. So a package without one
/// is the configured registry's, whoever wrote it there.
#[derive(Debug, Clone)]
pub struct MisplacedPackage<'a> {
    pub dependency: &'a str,
    pub specifier: String,
    /// The URL of the registry that `specifier` names.
    pub registry: String,
    pub locked: &'a LockedPackage,
}

/// The [`MisplacedPackage`]s of `graph`, by the specifiers and overrides that
/// it records. One can still be right, where the named registry hands out
/// addresses of the configured one. `is_pinned_elsewhere` is
/// [`aube_registry::client::RegistryClient::is_pinned_elsewhere`].
pub fn misplaced_packages<'a>(
    graph: &'a LockfileGraph,
    named_registries: &BTreeMap<String, String>,
    is_pinned_elsewhere: impl Fn(&str, Option<&str>) -> bool,
) -> Vec<MisplacedPackage<'a>> {
    let ask = |name: &str, spec: &str| {
        let entry = spec.strip_prefix("catalog:").and_then(|catalog| {
            let catalog = if catalog.is_empty() {
                "default"
            } else {
                catalog
            };
            graph.catalogs.get(catalog)?.get(name)
        });
        let spec = entry.map_or(spec, |entry| &entry.specifier);
        let (registry, _, range) = parse_named_registry_spec(spec, name, named_registries)?;
        Some((spec.to_string(), registry, range))
    };
    let mut found = Vec::new();
    for dep in graph.importers.values().flatten() {
        if let Some((specifier, registry, _)) =
            dep.specifier.as_deref().and_then(|it| ask(&dep.name, it))
            && let Some(locked) = graph.packages.get(&dep.dep_path)
        {
            found.push(MisplacedPackage {
                dependency: &dep.name,
                specifier,
                registry,
                locked,
            });
        }
    }
    let rules = aube_util::overrides::compile(&graph.overrides);
    if rules.iter().any(|rule| {
        let spec = rule.replacement.as_deref();
        spec.is_some_and(|spec| ask(&rule.target.name, spec).is_some())
    }) {
        let selection = aube_util::engine_context().override_selections[0];
        for parent in graph.packages.values() {
            let above = [(parent.registry_name().to_string(), parent.version.clone())];
            let above = Above {
                parents: &above,
                blocks: &Blocks::default(),
            };
            for (name, edge) in &parent.dependencies {
                let target = graph.edge_target(name, edge);
                // The lockfile doesn't say which range the parent declares.
                if !parent.peer_dependencies.contains_key(name)
                    && let Some(locked) = target.and_then(|key| graph.packages.get(&key))
                    && let version = &locked.version
                    && let Some(picked) = selection.pick(&rules, name, version, version, above)
                    && let Some((specifier, registry, range)) = ask(name, picked)
                    && version_satisfies(version, &range)
                {
                    found.push(MisplacedPackage {
                        dependency: name,
                        specifier,
                        registry,
                        locked,
                    });
                }
            }
        }
    }
    found.retain(|it| is_misplaced(&is_pinned_elsewhere, it.locked, &it.registry));
    let key = |it: &MisplacedPackage<'a>| (it.dependency, &it.locked.dep_path);
    found.sort_by(|a, b| key(a).cmp(&key(b)));
    found.dedup_by(|a, b| key(a) == key(b));
    found
}

/// Whether an install would take `locked` from the configured registry, and
/// `registry`, which was asked for it, is another one.
pub(crate) fn is_misplaced(
    is_pinned_elsewhere: impl Fn(&str, Option<&str>) -> bool,
    locked: &LockedPackage,
    registry: &str,
) -> bool {
    let name = locked.registry_name();
    locked.local_source.is_none()
        && is_pinned_elsewhere(name, Some(registry))
        && !is_pinned_elsewhere(name, locked.tarball_url.as_deref())
}
