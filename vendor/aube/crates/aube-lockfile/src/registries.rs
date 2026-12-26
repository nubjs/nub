//! The registry in a package's key.
//!
//! A name and a version are one package only within one registry. So a package from one
//! of the registries that a pnpm project names has that registry in its key,
//! `tool@work:1.1.0`, and its edges and peer suffixes say `work:1.1.0` too. pnpm writes
//! its lockfile so from 11.20 on. An older pnpm writes `tool@1.1.0` and the address of
//! the archive, and can't tell two registries apart that have one version. Nub reads and
//! writes both, and a graph always has the first.

use crate::pnpm::{dep_path_tail, respell_reference};
use crate::{LockedPackage, LockfileGraph, without_peers};
use aube_util::named_registry::{aliased_version, split_registry_version, unaliased_version};
use aube_util::overrides::{Above, Blocks, Declared};
use aube_util::{NamedRegistries, NamedRegistry};
use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

/// The first pnpm that writes the registry into a key.
const NAMES_REGISTRIES: (u64, u64, u64) = (11, 20, 0);

/// Whether a key names a registry by its address: the same name whichever a dependency
/// says, also for a scope that the configuration sends there. Before pnpm 11.28.9 and
/// 12.16 it has the name that the dependency says, or none. Without a declared pnpm that
/// is the lockfile's to say, by the `registries_in_keys` that it has.
pub fn keys_go_by_address(registries_in_keys: bool) -> bool {
    let context = aube_util::engine_context();
    match &context.declared_pnpm {
        Some(_) => context.pnpm_has_change((28, 9), (16, 0)),
        None => registries_in_keys,
    }
}

/// A locked package that a dependency asks a named registry for.
#[derive(Debug, Clone)]
pub struct AskedPackage<'a> {
    pub dependency: &'a str,
    pub specifier: String,
    pub registry: Arc<NamedRegistry>,
    pub locked: &'a LockedPackage,
}

impl AskedPackage<'_> {
    /// Whether its key says that the registry gave it.
    pub fn is_answered(&self) -> bool {
        self.locked.named_registry() == Some(&self.registry.alias)
    }
}

/// Two packages of one name and version, and the one that a lockfile without
/// registries in its keys can have.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct MergedRegistries {
    /// `name@version`
    pub package: String,
    /// The registry it now comes from for every dependent.
    pub kept: String,
}

/// The registry that `key`, the one of a package called `name`, says it is from.
pub fn registry_in_key<'a>(name: &str, key: &'a str) -> Option<&'a str> {
    let version = key.strip_prefix(name)?.strip_prefix('@')?;
    split_registry_version(version).map(|(alias, _)| alias)
}

impl LockedPackage {
    /// The entry of `namedRegistries` that this package is from. `None` for one from the
    /// registry that the configuration has for its name.
    pub fn named_registry(&self) -> Option<&str> {
        registry_in_key(&self.name, &self.dep_path)
    }

    /// Whether this package says its own name in its key beside the one it's installed under,
    /// as an alias does that shares the latter and its version with another package.
    pub fn is_told_apart(&self) -> bool {
        let version = self.dep_path.strip_prefix(&self.name);
        let version = version.and_then(|it| it.strip_prefix('@'));
        version.is_some_and(|it| unaliased_version(it).len() < it.len())
    }

    /// [`Self::version`] as this package's key has it: `work:1.1.0`, or `1.1.0`, and
    /// `npm:alt@1.1.0` for an alias that [`LockfileGraph::tell_aliases_apart`] told from
    /// another package.
    pub fn version_in_key(&self) -> Cow<'_, str> {
        match self.is_told_apart() {
            true => aliased_version(self.registry_name(), &self.registry_version()).into(),
            false => self.registry_version(),
        }
    }

    /// [`Self::version`] with the registry that this package's key names.
    pub fn registry_version(&self) -> Cow<'_, str> {
        match self.named_registry() {
            Some(alias) => format!("{alias}:{}", self.version).into(),
            None => self.version.as_str().into(),
        }
    }

    /// What this package's files are found by. [`Self::spec_key`], which patches and
    /// other rules match, is the same for one version from two registries.
    pub fn source_key(&self) -> String {
        format!("{}@{}", self.name, self.version_in_key())
    }

    /// [`Self::source_key`] by the name that the registry has the package under.
    pub fn registry_key(&self) -> String {
        format!("{}@{}", self.registry_name(), self.registry_version())
    }

    /// What this package's archive goes by while an install fetches it. One from a registry
    /// always has its own name in there, unlike in its key: which one of two packages has the
    /// plain key is only known once all is resolved.
    pub fn archive_key(&self) -> String {
        let key = without_peers(&self.dep_path);
        if key != self.source_key() {
            return key.to_string();
        }
        let version = aliased_version(self.registry_name(), &self.registry_version());
        format!("{}@{version}", self.name)
    }

    /// What this package's key starts with, and what it does if it's from `registry`. A peer
    /// suffix names an aliased package by its own name, so that is there too.
    fn heads_from(&self, registry: Option<&str>) -> [(String, String); 2] {
        let version = match registry {
            Some(alias) => format!("{alias}:{}", self.version),
            None => self.version.clone(),
        };
        let of_package = format!("{}@{version}", self.registry_name());
        let version = match self.is_told_apart() {
            true => aliased_version(self.registry_name(), &version),
            false => version,
        };
        let own = format!("{}@{version}", self.name);
        [(self.registry_key(), of_package), (self.source_key(), own)]
    }

    /// Whether `other`, locked under the same key, is this package and not another of that
    /// version: a repository, an archive, or a folder in a registry's place, or what an
    /// alias names.
    pub(crate) fn is_same_package(&self, other: &Self) -> bool {
        let hashes = self.integrity.as_ref().zip(other.integrity.as_ref());
        self.registry_name() == other.registry_name()
            && self.local_source == other.local_source
            && hashes.is_none_or(|(ours, theirs)| ours == theirs)
    }

    /// The name and version that the registry has it under.
    fn identity(&self) -> (&str, &str) {
        (self.registry_name(), &self.version)
    }
}

impl LockfileGraph {
    /// Whether the lockfile of this project says in its keys which registry a package is
    /// from: what the project's pnpm does, or without a declared one what the file does.
    pub fn names_registries(&self) -> bool {
        let context = aube_util::engine_context();
        match &context.declared_pnpm {
            _ if context.named_registries.is_empty() => false,
            Some(_) => context.pnpm_reaches(NAMES_REGISTRIES),
            None => self.registries_in_keys,
        }
    }

    /// The packages of a registry that isn't among `registries`.
    pub fn undeclared_packages(
        &self,
        registries: &NamedRegistries,
    ) -> impl Iterator<Item = &LockedPackage> {
        self.packages.values().filter(|locked| {
            let alias = locked.named_registry();
            alias.is_some_and(|alias| registries.get(alias).is_none())
        })
    }

    /// The packages that dependencies ask one of `registries` for, by the specifiers,
    /// catalogs and overrides that the lockfile records.
    pub fn asked_packages(&self, registries: &NamedRegistries) -> Vec<AskedPackage<'_>> {
        let mut asked = Vec::new();
        if registries.is_empty() {
            return asked;
        }
        let ask = |name: &str, spec: &str| {
            let entry = aube_util::pkg::catalog_name(spec)
                .and_then(|catalog| self.catalogs.get(catalog)?.get(name));
            let spec = entry.map_or(spec, |entry| &entry.specifier);
            let request = registries.request(spec, name)?;
            Some((spec.to_string(), request))
        };
        for dep in self.importers.values().flatten() {
            if let Some(spec) = &dep.specifier
                && let Some((specifier, request)) = ask(&dep.name, spec)
                && let Some(locked) = self.packages.get(&dep.dep_path)
            {
                asked.push(AskedPackage {
                    dependency: &dep.name,
                    specifier,
                    registry: request.registry,
                    locked,
                });
            }
        }
        let rules = aube_util::overrides::compile(&self.overrides);
        if rules.iter().any(|rule| {
            let spec = rule.replacement.as_deref();
            spec.is_some_and(|spec| ask(&rule.target.name, spec).is_some())
        }) {
            let selection = aube_util::engine_context().override_selections[0];
            for parent in self.packages.values() {
                let above = [(parent.registry_name().to_string(), parent.version.clone())];
                let above = Above {
                    parents: &above,
                    blocks: &Blocks::default(),
                };
                for (name, edge) in &parent.dependencies {
                    let target = self.edge_target(name, edge);
                    // The lockfile doesn't say which range the parent declares.
                    if parent.is_own_dependency(name)
                        && let Some(locked) = target.and_then(|key| self.packages.get(&key))
                        && let version = &locked.version
                        && let declared =
                            Declared::new(name, version, Some(parent.section_of(name)))
                        && let Some(picked) = selection.pick(&rules, declared, above)
                        && let Some((specifier, request)) = ask(name, picked)
                        && aube_semver::satisfies(version, &request.range)
                    {
                        asked.push(AskedPackage {
                            dependency: name,
                            specifier,
                            registry: request.registry,
                            locked,
                        });
                    }
                }
            }
        }
        asked.retain(|it| it.locked.local_source.is_none());
        let key = |it: &AskedPackage<'_>| (it.dependency.to_string(), it.locked.dep_path.clone());
        asked.sort_by_key(key);
        asked.dedup_by_key(|it| key(it));
        asked
    }

    /// Give the packages of an older pnpm's lockfile the registry they are from: the one
    /// that a dependency asks for them, if it has the address of the archive. The
    /// address alone doesn't say it, since a registry can hand out another one's. The
    /// lockfile of a newer pnpm leaves the address out, which other formats need.
    pub fn read_registries(&mut self, registries: &NamedRegistries) {
        let asked = self.asked_packages(registries);
        let from = asked.iter().filter(|it| {
            let address = it.locked.tarball_url.as_deref();
            it.locked.named_registry().is_none() && address.is_some_and(|url| it.registry.has(url))
        });
        let from = from.map(|it| {
            let (name, version) = it.locked.identity();
            let package = (name.to_string(), version.to_string());
            (package, it.registry.alias.clone())
        });
        let from = from.collect();
        self.take_from(&from);
        for pkg in self.packages.values_mut() {
            if pkg.tarball_url.is_none()
                && let Some(registry) = pkg.named_registry().and_then(|it| registries.get(it))
            {
                pkg.tarball_url = Some(registry.address_of(pkg.registry_name(), &pkg.version));
            }
        }
    }

    /// Put the registry that `from` has for a name and version into the key of each such
    /// package that has none there.
    pub fn take_from(&mut self, from: &BTreeMap<(String, String), String>) {
        let heads = self.heads_from(|pkg| {
            let (name, version) = pkg.identity();
            let named = || from.get(&(name.to_string(), version.to_string()));
            let has = pkg.named_registry().map(str::to_string);
            has.or_else(|| named().cloned())
        });
        self.respell_heads(&heads);
    }

    /// This graph with the registry that `named` has for each package in its key. `None`
    /// if each has it there already.
    pub fn with_registries(
        &self,
        named: impl Fn(&LockedPackage) -> Option<String>,
    ) -> Option<LockfileGraph> {
        let heads = self.heads_from(named);
        (!heads.is_empty()).then(|| {
            let mut graph = self.clone();
            graph.respell_heads(&heads);
            graph
        })
    }

    /// The `name@version` of each package that isn't from the registry `named` has for it,
    /// and what it is with that one.
    fn heads_from(
        &self,
        named: impl Fn(&LockedPackage) -> Option<String>,
    ) -> BTreeMap<String, String> {
        let mut heads = BTreeMap::new();
        let registry = self
            .packages
            .values()
            .filter(|it| it.local_source.is_none());
        for (pkg, registry) in registry.map(|pkg| (pkg, named(pkg))) {
            if registry.as_deref() == pkg.named_registry() {
                continue;
            }
            heads.extend(pkg.heads_from(registry.as_deref()));
        }
        heads
    }

    /// Tell the packages apart that have one name and version: an alias and the package of
    /// that name, or two aliases. Such an alias says in its key what it stands for,
    /// `inner@npm:alt@1.1.0`. Anything else has the plain one, `inner@1.1.0`.
    pub fn tell_aliases_apart(&mut self) {
        self.tell_aliases_apart_beside(None);
    }

    /// The same for a graph that is compared with the lockfile `before` it. A key that is in
    /// both means one package: which one has the plain key stays as it was there, even if that
    /// is an alias. [`Self::tell_aliases_apart`] follows once nothing is compared any more.
    /// Returns the keys that changed.
    pub fn tell_aliases_apart_beside(
        &mut self,
        before: Option<&LockfileGraph>,
    ) -> BTreeMap<String, String> {
        let before = || before.into_iter().flat_map(|it| it.packages.values());
        let mut all = self.packages.values().chain(before());
        if all.all(|it| it.alias_of.is_none() && !it.is_told_apart()) {
            return BTreeMap::new();
        }
        fn plain(pkg: &LockedPackage) -> &str {
            unaliased_version(dep_path_tail(&pkg.dep_path, &pkg.name))
        }
        let source = |pkg: &LockedPackage| format!("{}@{}", pkg.name, without_peers(plain(pkg)));
        let mut packages: BTreeMap<String, BTreeSet<&str>> = BTreeMap::new();
        for pkg in self.packages.values().chain(before()) {
            let packages = packages.entry(source(pkg)).or_default();
            packages.insert(pkg.registry_name());
        }
        let had_plain = before().filter(|it| !it.is_told_apart());
        let had_plain: BTreeMap<String, &str> = had_plain
            .map(|it| (source(it), it.registry_name()))
            .collect();
        let keys = self.packages.iter().map(|(key, pkg)| {
            let (source, package) = (source(pkg), pkg.registry_name());
            let is_shared = packages[&source].len() > 1 && pkg.local_source.is_none();
            let has_plain = match had_plain.get(&source) {
                Some(had_plain) => *had_plain == package,
                None => pkg.alias_of.is_none(),
            };
            let version = match is_shared && !has_plain {
                true => aliased_version(package, plain(pkg)),
                false => plain(pkg).to_string(),
            };
            (key.clone(), format!("{}@{version}", pkg.name))
        });
        let keys: BTreeMap<_, _> = keys.filter(|(old, new)| old != new).collect();
        self.rename_packages(keys.clone());
        keys
    }

    /// Let one package stand for each name and version, as a lockfile without registries
    /// in its keys has it. One from a named registry does, since the other one is what
    /// the project asked not to get. Warns of what that changes, and returns it.
    pub fn merge_registries(&mut self) -> Vec<MergedRegistries> {
        let mut kept: BTreeMap<(&str, &str), &LockedPackage> = BTreeMap::new();
        for pkg in self.packages.values() {
            if pkg.named_registry().is_some() {
                kept.entry(pkg.identity()).or_insert(pkg);
            }
        }
        if kept.is_empty() {
            return Vec::new();
        }
        let mut merged = Vec::new();
        let mut heads = BTreeMap::new();
        let mut content = Vec::new();
        for (key, pkg) in &self.packages {
            let Some(kept) = kept.get(&pkg.identity()) else {
                continue;
            };
            if pkg.local_source.is_some() || pkg.named_registry() == kept.named_registry() {
                continue;
            }
            heads.extend(pkg.heads_from(kept.named_registry()));
            let mut same = LockedPackage {
                name: pkg.name.clone(),
                alias_of: pkg.alias_of.clone(),
                dep_path: key.clone(),
                ..(*kept).clone()
            };
            // Its peers are bound already.
            if key.contains('(') {
                same.dependencies.clone_from(&pkg.dependencies);
            }
            content.push((key.clone(), same));
            merged.push(MergedRegistries {
                package: format!("{}@{}", pkg.registry_name(), pkg.version),
                kept: kept.named_registry().unwrap_or_default().to_string(),
            });
        }
        self.packages.extend(content);
        self.respell_heads(&heads);
        merged.sort();
        merged.dedup();
        for MergedRegistries { package, kept } in &merged {
            tracing::warn!(
                code = aube_codes::warnings::WARN_AUBE_NAMED_REGISTRIES_MERGED,
                "{package} comes from the registry {kept} for every package that depends on it, \
                 though not all of them ask {kept}: only a lockfile for pnpm 11.20 or later can \
                 hold it from two registries"
            );
        }
        merged
    }

    /// This graph with the keys that an older pnpm and every other package manager
    /// read, and the key that each had here.
    /// `None` if none changes. Without a registry in the key, the address says where a
    /// package is from.
    pub(crate) fn without_registries(&self) -> Option<(LockfileGraph, BTreeMap<String, String>)> {
        // One whose registry the project doesn't declare has no address either, and with
        // neither it would be another package.
        let named =
            |pkg: &&LockedPackage| pkg.named_registry().is_some() && pkg.tarball_url.is_some();
        let heads = self.packages.values().filter(named);
        let heads = heads.flat_map(|pkg| pkg.heads_from(None));
        let heads: BTreeMap<_, _> = heads.collect();
        if heads.is_empty() {
            return None;
        }
        let mut plain = self.clone();
        plain.merge_registries();
        for pkg in plain.packages.values_mut() {
            pkg.force_tarball_url |= pkg.named_registry().is_some();
        }
        plain.respell_heads(&heads);
        // In their order the one from a named registry comes last, which is the one kept.
        let keys = self.packages.keys().map(|key| {
            let respelled = respell_reference(key, &|head| heads.get(head).cloned());
            (respelled, key.clone())
        });
        Some((plain, keys.collect()))
    }

    /// Spell every `name@version` that `heads` has another spelling for that way: at the
    /// start of a key, in its peer suffix, in the edges that lead to it, and among the
    /// direct dependencies and publish times. Where that makes one key of two, the
    /// package that had it stays.
    fn respell_heads(&mut self, heads: &BTreeMap<String, String>) {
        if heads.is_empty() {
            return;
        }
        let respell =
            |reference: &str| respell_reference(reference, &|head| heads.get(head).cloned());
        let has = |key: &str| self.packages.contains_key(key);
        let edge = |name: &str, value: &str| {
            if has(value) {
                return respell(value);
            }
            let respelled = respell(&format!("{name}@{value}"));
            let tail = respelled
                .strip_prefix(name)
                .and_then(|it| it.strip_prefix('@'));
            tail.unwrap_or(value).to_string()
        };
        let mut packages = BTreeMap::new();
        let mut moved = Vec::new();
        for (key, pkg) in &self.packages {
            let mut pkg = pkg.clone();
            for edges in [&mut pkg.dependencies, &mut pkg.optional_dependencies] {
                for (name, value) in edges {
                    *value = edge(name, value);
                }
            }
            let respelled = respell(key);
            if respelled == *key {
                packages.insert(respelled, pkg);
            } else {
                pkg.dep_path.clone_from(&respelled);
                moved.push((respelled, pkg));
            }
        }
        for (key, pkg) in moved {
            packages.entry(key).or_insert(pkg);
        }
        self.packages = packages;
        for dep in self.importers.values_mut().flatten() {
            dep.dep_path = respell(&dep.dep_path);
        }
        for (key, time) in std::mem::take(&mut self.times) {
            self.times.entry(respell(&key)).or_insert(time);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use aube_util::named_registry::plain_version;

    /// `mine` and `tool` ask `work` for `tool`, which is a peer of `page` too.
    const OLD: &str = "\
lockfileVersion: '9.0'
importers:
  .:
    dependencies:
      mine:
        specifier: work:tool@^1.0.0
        version: tool@1.1.0
      page:
        specifier: ^1.0.0
        version: 1.0.0(tool@1.1.0)
      tool:
        specifier: 'catalog:'
        version: 1.1.0
catalogs:
  default:
    tool:
      specifier: work:^1.0.0
      version: 1.1.0
packages:
  page@1.0.0:
    resolution: {integrity: sha512-page}
    peerDependencies:
      tool: ^1.0.0
  tool@1.1.0:
    resolution: {integrity: sha512-tool, tarball: https://npm.work.example/tool/-/tool-1.1.0.tgz}
snapshots:
  page@1.0.0(tool@1.1.0):
    dependencies:
      tool: 1.1.0
  tool@1.1.0: {}
";

    fn as_pnpm_11_20_writes(old: &str) -> String {
        old.replace("tool@1.1.0", "tool@work:1.1.0")
            .replace(" 1.1.0", " work:1.1.0")
            .replace(
                ", tarball: https://npm.work.example/tool/-/tool-1.1.0.tgz",
                "",
            )
    }

    fn read(content: &str) -> LockfileGraph {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pnpm-lock.yaml");
        std::fs::write(&path, content).unwrap();
        crate::pnpm::parse(&path).unwrap()
    }

    fn registries() -> NamedRegistries {
        NamedRegistries::from_iter([("work", "https://npm.work.example/")])
    }

    fn keys(graph: &LockfileGraph) -> Vec<&str> {
        graph.packages.keys().map(String::as_str).collect()
    }

    #[test]
    fn both_forms_of_a_lockfile_say_which_registry_a_package_is_from() {
        let mut old = read(OLD);
        old.read_registries(&registries());
        let mut new = read(&as_pnpm_11_20_writes(OLD));
        new.read_registries(&registries());
        assert_eq!(
            (old.registries_in_keys, new.registries_in_keys),
            (false, true)
        );

        for graph in [&old, &new] {
            let page = "page@1.0.0(tool@work:1.1.0)";
            assert_eq!(keys(graph), ["mine@work:1.1.0", page, "tool@work:1.1.0"]);
            let paths = graph.importers["."].iter().map(|dep| dep.dep_path.as_str());
            assert_eq!(
                paths.collect::<Vec<_>>(),
                ["mine@work:1.1.0", page, "tool@work:1.1.0"]
            );
            assert_eq!(graph.packages[page].dependencies["tool"], "work:1.1.0");
            assert_eq!(graph.catalogs["default"]["tool"].version, "1.1.0");
            for name in ["mine", "tool"] {
                let pkg = &graph.packages[&format!("{name}@work:1.1.0")];
                assert_eq!(
                    (pkg.registry_name(), pkg.version.as_str()),
                    ("tool", "1.1.0")
                );
                assert_eq!(pkg.named_registry(), Some("work"));
                let address = "https://npm.work.example/tool/-/tool-1.1.0.tgz";
                assert_eq!(pkg.tarball_url.as_deref(), Some(address));
            }
            let (plain, by_key) = graph.without_registries().unwrap();
            assert_eq!(keys(&plain), keys(&read(OLD)));
            assert_eq!(by_key["mine@1.1.0"], "mine@work:1.1.0");
        }
    }

    /// Only a dependency that asks for it makes a package a named registry's, and only
    /// if its archive is from there.
    #[test]
    fn an_address_alone_names_no_registry() {
        let plain = OLD
            .replace("work:tool@^1.0.0", "npm:tool@^1.0.0")
            .replace("work:^1.0.0", "^1.0.0");
        let elsewhere = OLD.replace("npm.work.example", "npm.example");
        for lockfile in [plain, elsewhere] {
            let mut graph = read(&lockfile);
            graph.read_registries(&registries());
            assert_eq!(keys(&graph), keys(&read(OLD)));
        }
    }

    /// A package of an undeclared registry isn't mistaken for the public one.
    #[test]
    fn a_missing_registry_stays_in_the_key() {
        let mut graph = read(&as_pnpm_11_20_writes(OLD));
        graph.read_registries(&NamedRegistries::default());
        assert!(graph.packages["tool@work:1.1.0"].tarball_url.is_none());
        assert!(graph.without_registries().is_none());
    }

    #[test]
    fn one_version_from_two_registries_becomes_the_named_ones() {
        let both = as_pnpm_11_20_writes(OLD)
            .replace(
                "      page:\n",
                "      other:\n        specifier: npm:tool@^1.0.0\n        version: tool@1.1.0\n      page:\n",
            )
            .replace(
                "  tool@work:1.1.0:\n",
                "  tool@1.1.0:\n    resolution: {integrity: sha512-public}\n  tool@work:1.1.0:\n",
            )
            .replace("  tool@work:1.1.0: {}\n", "  tool@1.1.0: {}\n  tool@work:1.1.0: {}\n");
        let mut graph = read(&both);
        graph.read_registries(&registries());
        assert_eq!(
            graph.packages["other@1.1.0"].integrity.as_deref(),
            Some("sha512-public")
        );

        let merged = graph.merge_registries();
        let tool = MergedRegistries {
            package: "tool@1.1.0".to_string(),
            kept: "work".to_string(),
        };
        assert_eq!(merged, [tool]);
        assert!(!graph.packages.contains_key("tool@1.1.0"));
        let other = &graph.packages["other@work:1.1.0"];
        assert_eq!(other.integrity.as_deref(), Some("sha512-tool"));
        assert_eq!(
            (other.name.as_str(), other.registry_name()),
            ("other", "tool")
        );
        assert!(graph.merge_registries().is_empty());
    }

    /// Packages as `inner@<their version in a key>`, with what an alias stands for. Whichever
    /// has the plain key before, only one that shares its name and version says what it is.
    #[test]
    fn an_alias_says_what_it_is_beside_another_package_of_its_name_and_version() {
        for (packages, expected) in [
            (&[("alt", "1.1.0")][..], &["1.1.0"][..]),
            (
                &[("inner", "1.1.0"), ("alt", "1.1.0")],
                &["1.1.0", "npm:alt@1.1.0"],
            ),
            (&[("inner", "1.0.0"), ("alt", "1.1.0")], &["1.0.0", "1.1.0"]),
            (
                &[("alt", "1.1.0"), ("@s/beta", "1.1.0")],
                &["npm:alt@1.1.0", "npm:@s/beta@1.1.0"],
            ),
            (
                &[("inner", "1.1.0(p@1.0.0)"), ("alt", "1.1.0(p@2.0.0)")],
                &["1.1.0(p@1.0.0)", "npm:alt@1.1.0(p@2.0.0)"],
            ),
            (
                &[("inner", "work:1.1.0"), ("alt", "1.1.0")],
                &["work:1.1.0", "1.1.0"],
            ),
            (
                &[("inner", "work:1.1.0"), ("alt", "work:1.1.0")],
                &["work:1.1.0", "npm:alt@work:1.1.0"],
            ),
        ] {
            for plain in 0..=packages.len() {
                let case = format!("{packages:?}, {plain} plain");
                let mut graph = LockfileGraph::default();
                for (at, (package, version)) in packages.iter().enumerate() {
                    let tail = match at == plain {
                        true => version.to_string(),
                        false => aliased_version(package, version),
                    };
                    let key = format!("inner@{tail}");
                    let numbers = plain_version(without_peers(version)).to_string();
                    let own = LockedPackage {
                        name: "inner".into(),
                        version: numbers,
                        alias_of: Some(package.to_string()).filter(|it| it != "inner"),
                        dep_path: key.clone(),
                        ..Default::default()
                    };
                    let time = without_peers(&key).to_string();
                    graph.times.insert(time, package.to_string());
                    let place = crate::BunPlace {
                        dep_path: key.clone(),
                        entry: Vec::new(),
                    };
                    graph.bun_file.places.insert(package.to_string(), place);
                    graph.unlocked_resolutions.push(crate::UnlockedResolution {
                        entry: None,
                        name: "leaf".into(),
                        range: "1.0.0".into(),
                        projects: Default::default(),
                        packages: [key.clone()].into(),
                    });
                    graph.packages.insert(key, own);
                    let dependent = LockedPackage {
                        name: format!("of-{package}"),
                        dep_path: format!("of-{package}@1.0.0"),
                        dependencies: [("inner".to_string(), tail)].into(),
                        ..Default::default()
                    };
                    let key = dependent.dep_path.clone();
                    graph.packages.insert(key, dependent);
                }

                graph.tell_aliases_apart();
                for (at, ((package, _), tail)) in packages.iter().zip(expected).enumerate() {
                    let dependent = &graph.packages[&format!("of-{package}@1.0.0")];
                    let edge = &dependent.dependencies["inner"];
                    assert_eq!(edge, tail, "{case}");
                    let place = &graph.bun_file.places[*package];
                    assert_eq!(place.dep_path, format!("inner@{tail}"), "{case}");
                    let unlocked = &graph.unlocked_resolutions[at].packages;
                    assert_eq!(unlocked, &[place.dep_path.clone()].into(), "{case}");
                    let locked = &graph.packages[&place.dep_path];
                    assert_eq!(locked.registry_name(), *package, "{case}");
                    assert_eq!(graph.times[&locked.source_key()], *package, "{case}");
                }
            }
        }
    }
}
