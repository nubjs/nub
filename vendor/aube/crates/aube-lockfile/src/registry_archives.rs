//! A dependency on the address of an archive that is on the registry. pnpm locks the
//! version of the package there, and every other package manager the address. And what a
//! package is from, where a lockfile names it in another way than the next one does.

use crate::{LocalSource, LockfileGraph, RemoteTarballSource};
use aube_util::url::registry_tarball_package;
use std::collections::{BTreeMap, BTreeSet};

impl LockfileGraph {
    /// Lock each archive as the package and version that `at` has for the name it is
    /// installed under and its address, as pnpm does.
    pub fn lock_archives_by_version(
        &mut self,
        at: impl Fn(&str, &str) -> Option<(String, String)>,
    ) {
        let mut renames = BTreeMap::new();
        for (key, pkg) in &mut self.packages {
            if let Some(LocalSource::RemoteTarball(archive)) = &pkg.local_source
                && let Some((package, version)) = at(&pkg.name, &archive.url)
            {
                renames.insert(key.clone(), format!("{}@{version}", pkg.name));
                pkg.alias_of = (package != pkg.name).then_some(package);
                pkg.version = version;
                pkg.version_unrecorded = false;
                pkg.local_source = None;
            }
        }
        // What the registry says of the package is more than what the archive's entry has.
        let doubles: BTreeSet<String> = renames
            .iter()
            .filter(|(_, key)| self.packages.contains_key(*key))
            .map(|(archive, _)| archive.clone())
            .collect();
        self.packages.retain(|key, _| !doubles.contains(key));
        self.rename_packages(renames);
    }

    /// Lock each version of a pnpm lockfile that a project or an override asks for by the
    /// address of its archive under that address. It stays one entry for whoever depends
    /// on it, also by a range, which npm, Bun, and Yarn install like that.
    pub fn lock_archives_by_address(&mut self) {
        let is_address = |spec: &String| LocalSource::looks_like_remote_tarball_url(spec);
        let mut addresses = BTreeMap::new();
        for dep in self.importers.values().flatten() {
            let Some(spec) = &dep.specifier else { continue };
            let entry = aube_util::pkg::catalog_name(spec)
                .and_then(|catalog| self.catalogs.get(catalog)?.get(&dep.name));
            let spec = entry.map_or(spec, |entry| &entry.specifier);
            if is_address(spec) {
                addresses.insert(dep.dep_path.clone(), spec.clone());
            }
        }
        for rule in aube_util::overrides::compile(&self.overrides) {
            let address = rule.replacement.filter(is_address);
            let locked = address.as_deref().and_then(registry_tarball_package);
            let (Some(address), Some((package, version))) = (&address, locked) else {
                continue;
            };
            for (key, pkg) in &self.packages {
                if rule.target.names(&pkg.name)
                    && pkg.registry_name() == package
                    && pkg.version == version
                {
                    addresses.insert(key.clone(), address.clone());
                }
            }
        }
        let mut renames = BTreeMap::new();
        for (key, address) in addresses {
            let pkg = self.packages.get_mut(&key);
            let Some(pkg) = pkg.filter(|pkg| pkg.local_source.is_none()) else {
                continue;
            };
            let source = LocalSource::RemoteTarball(RemoteTarballSource {
                url: address,
                integrity: pkg.integrity.clone().unwrap_or_default(),
                git_hosted: false,
            });
            let locked = key_from(&source, &pkg.name, &key);
            pkg.local_source = Some(source);
            pkg.tarball_url = None;
            renames.insert(key, locked);
        }
        self.rename_packages(renames);
    }

    /// Lock each package that has a key in `sources` from there.
    pub fn lock_from(&mut self, sources: impl IntoIterator<Item = (String, LocalSource)>) {
        let mut renames = BTreeMap::new();
        for (key, source) in sources {
            let Some(pkg) = self.packages.get_mut(&key) else {
                continue;
            };
            pkg.integrity = match &source {
                LocalSource::RemoteTarball(archive) => Some(archive.integrity.clone()),
                LocalSource::Git(git) => git.integrity.clone(),
                _ => None,
            };
            let locked = key_from(&source, &pkg.name, &key);
            pkg.local_source = Some(source);
            renames.insert(key, locked);
        }
        self.rename_packages(renames);
    }
}

/// The key of the package `name` from `source`, with the peers that `key` has.
fn key_from(source: &LocalSource, name: &str, key: &str) -> String {
    let peers = key.find('(').map_or("", |at| &key[at..]);
    format!("{}{peers}", source.dep_path(name))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{DepType, DirectDep, LockedPackage, NpmNode};

    const ADDRESS: &str = "https://npm.example.com/a/-/a-1.0.0.tgz";

    /// `one` asks for the address under a name of its own, `two` for the range.
    fn pnpms() -> LockfileGraph {
        let package = |name: &str, dependencies: &[(&str, &str)]| LockedPackage {
            name: name.into(),
            version: "1.0.0".into(),
            dep_path: format!("{name}@1.0.0"),
            integrity: Some("sha512-a".into()),
            dependencies: dependencies
                .iter()
                .map(|(name, tail)| (name.to_string(), tail.to_string()))
                .collect(),
            ..Default::default()
        };
        let aliased = LockedPackage {
            alias_of: Some("a".into()),
            ..package("x", &[])
        };
        let packages = [
            aliased,
            package("a", &[]),
            package("other", &[("a", "1.0.0")]),
        ];
        let row = |name: &str, specifier: &str| DirectDep {
            name: name.into(),
            dep_path: format!("{name}@1.0.0"),
            dep_type: DepType::Production,
            specifier: Some(specifier.into()),
        };
        LockfileGraph {
            packages: packages.map(|pkg| (pkg.dep_path.clone(), pkg)).into(),
            importers: BTreeMap::from([
                ("one".into(), vec![row("x", ADDRESS)]),
                (
                    "two".into(),
                    vec![row("a", ADDRESS), row("other", "^1.0.0")],
                ),
                ("three".into(), vec![row("a", "^1.0.0")]),
            ]),
            ..Default::default()
        }
    }

    fn at(_: &str, address: &str) -> Option<(String, String)> {
        let (package, version) = registry_tarball_package(address)?;
        Some((package, version.to_string()))
    }

    #[test]
    fn an_archive_goes_from_its_version_to_its_address_and_back() {
        let before = pnpms();
        let mut graph = pnpms();
        graph.lock_archives_by_address();
        let source = |name: &str| graph.importers[name][0].dep_path.clone();
        let [x, a, by_range] = ["one", "two", "three"].map(source);
        assert!(
            x.starts_with("x@url+") && a.starts_with("a@url+"),
            "{x} {a}"
        );
        assert_eq!(a, by_range);
        assert_eq!(graph.packages.len(), 3);
        let other = &graph.packages["other@1.0.0"].dependencies["a"];
        assert_eq!(*other, a[2..]);
        for key in [&x, &a] {
            let Some(LocalSource::RemoteTarball(archive)) = &graph.packages[key].local_source
            else {
                panic!("{:?}", graph.packages[key]);
            };
            assert_eq!((&*archive.url, &*archive.integrity), (ADDRESS, "sha512-a"));
        }

        // npm's tree goes by the keys.
        graph.npm_tree = [("node_modules/a".to_string(), NpmNode::Package(a))].into();
        graph.lock_archives_by_version(at);
        let tree = std::mem::take(&mut graph.npm_tree);
        assert_eq!(tree["node_modules/a"], NpmNode::Package("a@1.0.0".into()));
        assert_eq!(format!("{graph:#?}"), format!("{before:#?}"));
    }

    #[test]
    fn an_overrides_address_counts_for_the_version_that_is_there() {
        for (address, is_that_one) in [
            (ADDRESS, true),
            ("https://npm.example.com/a/-/a-2.0.0.tgz", false),
        ] {
            let mut graph = pnpms();
            graph.importers.remove("two");
            graph.overrides = [("a".to_string(), address.to_string())].into();
            graph.lock_archives_by_address();
            let key = &graph.importers["three"][0].dep_path;
            assert_eq!(key.starts_with("a@url+"), is_that_one, "{address}: {key}");
        }
    }
}
