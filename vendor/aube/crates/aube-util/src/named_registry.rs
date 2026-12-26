//! The registries that a pnpm project gives names to (`namedRegistries`), the specifiers
//! that ask one of them for a package (`work:^1.0.0`), and the versions in the keys of a
//! lockfile that say which of them gave it (`tool@work:1.1.0`).

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

/// What a specifier or the version in a key can start with that is no registry's name.
const RESERVED: &[&str] = &[
    "bitbucket",
    "catalog",
    "custom",
    "exec",
    "file",
    "gist",
    "git",
    "github",
    "gitlab",
    "http",
    "https",
    "jsr",
    "link",
    "node",
    "npm",
    "portal",
    "runtime",
    "ssh",
    "workspace",
];

/// Whether a specifier that starts with `<alias>:` can only mean a registry of that name.
pub fn is_registry_alias(alias: &str) -> bool {
    alias.starts_with(|c: char| c.is_ascii_alphabetic())
        && alias
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "_.-".contains(c))
        && !RESERVED.contains(&alias)
}

/// `version`, the one in a key, for an alias of `package`, where another package has that
/// alias as its name at the same version: `npm:alt@1.1.0`. No lockfile has it.
pub fn aliased_version(package: &str, version: &str) -> String {
    format!("npm:{package}@{version}")
}

/// `version`, the one in a key or an edge, without the package that [`aliased_version`] put
/// there.
pub fn unaliased_version(version: &str) -> &str {
    let aliased = version.strip_prefix("npm:");
    let package_end = |it: &str| it.get(1..)?.find('@').map(|at| at + 2);
    aliased.map_or(version, |it| {
        package_end(it).map_or(version, |at| &it[at..])
    })
}

/// The registry in the version of a key, and what follows it: `work` and `1.1.0(p@1.0.0)`
/// of `work:1.1.0(p@1.0.0)`. pnpm writes it from 11.20 on.
pub fn split_registry_version(version: &str) -> Option<(&str, &str)> {
    let (alias, rest) = unaliased_version(version).split_once(':')?;
    let plain = rest.split('(').next()?;
    (is_registry_alias(alias) && node_semver::Version::parse(plain).is_ok())
        .then_some((alias, rest))
}

/// `version`, the one in a key or an edge, without its registry and the package behind an
/// alias.
pub fn plain_version(version: &str) -> &str {
    split_registry_version(version).map_or(unaliased_version(version), |(_, version)| version)
}

/// An entry of `namedRegistries`.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct NamedRegistry {
    pub alias: String,
    pub url: String,
}

impl NamedRegistry {
    /// Whether `address` is the address of a file in this registry.
    pub fn has(&self, address: &str) -> bool {
        crate::url::registry_share(address, &self.url).is_some()
    }

    /// Where this registry has the archive of a package, unless it says otherwise.
    pub fn address_of(&self, name: &str, version: &str) -> String {
        crate::url::registry_tarball(&self.url, name, version)
    }
}

/// What a specifier asks a named registry for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RegistryRequest {
    pub registry: Arc<NamedRegistry>,
    /// The package's name there, which needn't be the dependency's.
    pub package: String,
    /// A range or a tag.
    pub range: String,
}

/// The project's `namedRegistries` by their names. Empty where the project isn't pnpm's.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NamedRegistries {
    by_name: BTreeMap<String, Arc<NamedRegistry>>,
    /// The names that a project has without giving them to a registry.
    builtin: BTreeSet<String>,
}

impl<A: Into<String>, U: Into<String>> FromIterator<(A, U)> for NamedRegistries {
    fn from_iter<T: IntoIterator<Item = (A, U)>>(entries: T) -> Self {
        let entries = entries.into_iter().map(|(alias, url)| {
            let (alias, url) = (alias.into(), url.into());
            (alias.clone(), Arc::new(NamedRegistry { alias, url }))
        });
        Self {
            by_name: entries.collect(),
            builtin: BTreeSet::new(),
        }
    }
}

impl NamedRegistries {
    /// These, and each of `builtin` whose name none of them has.
    pub fn with_builtin(mut self, builtin: &[(&str, &str)]) -> Self {
        for (alias, url) in builtin {
            if !self.by_name.contains_key(*alias) {
                let (alias, url) = (alias.to_string(), url.to_string());
                self.builtin.insert(alias.clone());
                self.by_name
                    .insert(alias.clone(), Arc::new(NamedRegistry { alias, url }));
            }
        }
        self
    }

    pub fn is_empty(&self) -> bool {
        self.by_name.is_empty()
    }

    pub fn get(&self, alias: &str) -> Option<&Arc<NamedRegistry>> {
        self.by_name.get(alias)
    }

    pub fn iter(&self) -> impl Iterator<Item = &Arc<NamedRegistry>> {
        self.by_name.values()
    }

    /// The ones that the project itself gives a name to, in the order of their names.
    pub fn declared(&self) -> impl Iterator<Item = &Arc<NamedRegistry>> {
        self.iter().filter(|it| !self.builtin.contains(&it.alias))
    }

    /// What `spec`, the specifier of `dependency`, asks one of these registries for. As in
    /// pnpm that is `<alias>:` with a range, with `<name>[@<range>]`, or with a tag where
    /// `dependency` has a scope.
    pub fn request(&self, spec: &str, dependency: &str) -> Option<RegistryRequest> {
        let (alias, body) = spec.split_once(':')?;
        if !is_registry_alias(alias) {
            return None;
        }
        let registry = self.get(alias)?;
        let is_range = body.trim().is_empty() || aube_semver::parse_range(body).is_ok();
        let is_tag = dependency.starts_with('@') && !body.starts_with('@');
        let (package, range) = if is_range || is_tag {
            (dependency, body)
        } else {
            match body.rfind('@') {
                Some(at) if at > 0 => (&body[..at], &body[at + 1..]),
                _ => (body, ""),
            }
        };
        let scoped = package.starts_with('@');
        if package.is_empty() || scoped && (!package.contains('/') || package.ends_with('/')) {
            return None;
        }
        Some(RegistryRequest {
            registry: registry.clone(),
            package: package.to_string(),
            range: match range {
                "" => "latest".to_string(),
                range => range.to_string(),
            },
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_specifier_asks_the_registry_it_names() {
        let registries = NamedRegistries::from_iter([
            ("work", "https://npm.work.example/"),
            ("gh", "https://npm.pkg.github.com/"),
            // A scheme keeps its meaning.
            ("npm", "https://npm.work.example/"),
        ]);
        let asked = |dependency: &str, spec: &str| {
            let request = registries.request(spec, dependency)?;
            Some(format!(
                "{} {} {}",
                request.registry.alias, request.package, request.range
            ))
        };
        for (dependency, spec, wanted) in [
            ("@acme/tool", "work:1.x.x", Some("work @acme/tool 1.x.x")),
            ("tool", "work:", Some("work tool latest")),
            ("mine", "gh:@acme/tool@1.2.3", Some("gh @acme/tool 1.2.3")),
            ("mine", "gh:@acme/tool", Some("gh @acme/tool latest")),
            ("mine", "work:tool@2.0.0", Some("work tool 2.0.0")),
            ("mine", "work:tool", Some("work tool latest")),
            ("tool", "work:tool@^1.0.0", Some("work tool ^1.0.0")),
            ("@acme/tool", "gh:beta", Some("gh @acme/tool beta")),
            ("mine", "gh:@noslash", None),
            ("mine", "other:1.x", None),
            ("h3-v2", "npm:h3@2", None),
            ("tool", "^1.2.3", None),
        ] {
            assert_eq!(
                asked(dependency, spec).as_deref(),
                wanted,
                "{dependency}: {spec}"
            );
        }
    }

    #[test]
    fn the_version_in_a_key_can_name_its_registry() {
        for (version, split) in [
            ("work:1.1.0", Some(("work", "1.1.0"))),
            ("work:1.1.0(p@1.0.0)", Some(("work", "1.1.0(p@1.0.0)"))),
            ("npmjs:1.1.0-beta.1", Some(("npmjs", "1.1.0-beta.1"))),
            ("1.1.0", None),
            ("1.1.0(tool@work:1.0.0)", None),
            ("runtime:24.4.1", None),
            ("file:../tool", None),
            ("https://example.com/tool.tgz", None),
        ] {
            assert_eq!(split_registry_version(version), split, "{version}");
            let plain = split.map_or(version, |(_, plain)| plain);
            assert_eq!(plain_version(version), plain);
        }
    }
}
