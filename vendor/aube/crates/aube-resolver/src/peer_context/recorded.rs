//! The versions that a lockfile has for a project's peers.
//!
//! A resolve has one copy of a package for the whole workspace until its peers are bound,
//! where a pnpm lockfile has one for each set of them. Two projects can stay on two
//! versions of an optional peer only if the lockfile is asked for each of them.

use super::{PickedPeers, canonical_tail};
use crate::local_source::dep_path_for;
use crate::locked_index::{is_same_package, kept_dependency};
use crate::{FxHashMap, FxHashSet, Resolver};
use aube_lockfile::{DepType, DirectDep, LockedPackage, LockfileGraph};
use aube_util::{KeepsPeers, KeptProviders, PeersFrom, VersionWeights};
use std::borrow::Cow;
use std::cell::{OnceCell, RefCell};
use std::sync::Arc;

/// Peer → the versions that provide it.
pub(crate) type PeerVersions<'g> = FxHashMap<&'g str, FxHashSet<&'g str>>;

/// See the module docs.
pub struct RecordedPeers<'g> {
    lockfile: &'g LockfileGraph,
    weights: VersionWeights,
    picked: Option<&'g PickedPeers>,
    of_all: OnceCell<PeerVersions<'g>>,
    children: RefCell<FxHashMap<&'g str, Arc<[&'g LockedPackage]>>>,
}

impl Resolver {
    /// The peers of the lockfile that this resolve starts from, if they keep their versions.
    pub(crate) fn recorded_peers<'g>(
        &'g self,
        existing: Option<&'g LockfileGraph>,
    ) -> Option<RecordedPeers<'g>> {
        RecordedPeers::of(
            existing.or(self.recorded_lockfile.as_deref()),
            self.version_weights?,
        )
    }
}

impl<'g> RecordedPeers<'g> {
    /// `None` for a pnpm that goes by the lockfile for no peer.
    pub(crate) fn of(lockfile: Option<&'g LockfileGraph>, weights: VersionWeights) -> Option<Self> {
        let keeps = weights.keeps_peers != KeepsPeers::Never
            || weights.kept_providers != KeptProviders::None;
        Some(Self {
            lockfile: lockfile.filter(|_| keeps)?,
            weights,
            picked: None,
            of_all: OnceCell::new(),
            children: RefCell::default(),
        })
    }

    /// The same beside what this resolve has `picked` for the projects.
    pub(crate) fn beside(self, picked: &'g PickedPeers) -> Self {
        Self {
            picked: Some(picked),
            ..self
        }
    }

    /// The versions that the peers of `project` have in the lockfile, by way of the
    /// dependencies that it had there and, but for [`PeersFrom::Lockfile`], has `now`. A
    /// project that is new takes any package's.
    pub(crate) fn of_project<'n>(
        &self,
        project: &str,
        now: impl Iterator<Item = (&'n DirectDep, &'n LockedPackage)>,
    ) -> Cow<'_, PeerVersions<'g>> {
        if let Some(deps) = self.lockfile.importers.get(project) {
            let from = self.weights.peers_from;
            let same_specifier = from == PeersFrom::SameSpecifier;
            return Cow::Owned(match from {
                PeersFrom::Lockfile => {
                    let packages = &self.lockfile.packages;
                    self.with_peers_of(deps.iter().filter_map(|dep| packages.get(&dep.dep_path)))
                }
                _ => self.with_peers_of(now.filter_map(|(dep, pkg)| {
                    kept_dependency(self.lockfile, project, dep, pkg, same_specifier)
                })),
            });
        }
        Cow::Borrowed(self.of_all.get_or_init(|| {
            let mut found = PeerVersions::default();
            for (peer, version) in self.lockfile.packages.values().flat_map(bound_peers) {
                found.entry(peer).or_default().insert(version);
            }
            found
        }))
    }

    /// [`Self::of_project`] for a project of `graph`.
    pub(crate) fn of_project_in(
        &self,
        graph: &LockfileGraph,
        project: &str,
    ) -> Cow<'_, PeerVersions<'g>> {
        let deps = graph.importers.get(project).into_iter().flatten();
        let deps = deps.filter_map(|dep| Some((dep, graph.packages.get(&dep.dep_path)?)));
        self.of_project(project, deps)
    }

    /// The version that the packages of `project` have for their `peer`, as long as that is
    /// one for all that have it from the registry in a version that is `admitted`. A package
    /// that the project links to counts with its own dependencies (`locked_peer_binding_key`
    /// in pnpm).
    pub(crate) fn only_provider(
        &self,
        project: &str,
        peer: &str,
        admitted: impl Fn(&str) -> bool,
    ) -> Option<Cow<'g, str>> {
        let deps_of = |project: &str, is_linked: bool| {
            let deps = self.lockfile.importers.get(project).into_iter().flatten();
            deps.filter(move |dep| !is_linked || dep.dep_type != DepType::Dev)
                .filter_map(|dep| self.lockfile.packages.get(&dep.dep_path))
        };
        let mut found = None;
        let mut seen = FxHashSet::default();
        let mut pending: Vec<_> = deps_of(project, false).collect();
        while let Some(pkg) = pending.pop() {
            if !seen.insert(pkg.dep_path.as_str()) {
                continue;
            }
            if let Some(project) = self.lockfile.linked_importer(pkg) {
                pending.extend(deps_of(project, true));
                continue;
            }
            let children = self.children(pkg);
            pending.extend(children.iter());
            let provider = children.iter().find(|child| child.name == peer);
            let Some(provider) = provider.filter(|_| bound_peers(pkg).any(|(it, _)| it == peer))
            else {
                continue;
            };
            let version = provider.version_in_key();
            if provider.alias_of.is_some() || !admitted(&version) {
                continue;
            }
            if found
                .replace(version.clone())
                .is_some_and(|it| it != version)
            {
                return None;
            }
        }
        found
    }

    /// Whether `version` of `peer` is an alias's in the lockfile, so that of another package.
    pub(crate) fn is_aliased(&self, peer: &str, version: &str) -> bool {
        let key = dep_path_for(peer, version);
        let copies = self.lockfile.packages.range(key.clone()..);
        let mut copies = copies.take_while(|(copy, _)| copy.starts_with(&key));
        copies.any(|(copy, pkg)| canonical_tail(copy) == key && pkg.alias_of.is_some())
    }

    /// Whether an optional peer is hoisted at one of those versions before a higher one.
    pub(crate) fn come_first(&self) -> bool {
        self.weights.keeps_peers != KeepsPeers::Never
    }

    /// See [`Pins`].
    pub(super) fn pins(&self) -> Option<Pins<'g>> {
        let providers = self.weights.kept_providers;
        (providers != KeptProviders::None).then_some(Pins {
            lockfile: self.lockfile,
            providers,
            same_specifier: self.weights.peers_from == PeersFrom::SameSpecifier,
            picked: self.picked,
        })
    }

    /// The versions in the peer suffixes of `packages`, those that a peer has in turn
    /// included.
    fn with_peers_of(&self, packages: impl Iterator<Item = &'g LockedPackage>) -> PeerVersions<'g> {
        let mut found = PeerVersions::default();
        let mut seen = FxHashSet::default();
        let mut pending: Vec<_> = packages.collect();
        while let Some(pkg) = pending.pop() {
            if !seen.insert(pkg.dep_path.as_str()) {
                continue;
            }
            let mut add = |peer: &'g str, version: &'g str| {
                found.entry(peer).or_default().insert(version);
            };
            for (peer, version) in bound_peers(pkg) {
                add(peer, version);
            }
            if let Some(named) = named_in_suffix(&pkg.dep_path) {
                named
                    .into_iter()
                    .for_each(|(peer, version)| add(peer, version));
                continue;
            }
            // Only the packages below tell what the hash of a long suffix stands for.
            pending.extend(self.children(pkg).iter().filter(|child| {
                let mut own = bound_peers(pkg);
                own.any(|(peer, version)| child.name == peer && child.version_in_key() == version)
            }));
            for peer in &pkg.transitive_peer_dependencies {
                for provider in self.providers_below(pkg, peer) {
                    if let Some(version) = provider.dep_path.get(provider.name.len() + 1..) {
                        add(peer, canonical_tail(version));
                    }
                    pending.push(provider);
                }
            }
        }
        found
    }

    /// What provides `peer` to the packages below `pkg` that have it from further up.
    fn providers_below(&self, pkg: &'g LockedPackage, peer: &str) -> Vec<&'g LockedPackage> {
        let mut providers = Vec::new();
        let mut seen = FxHashSet::default();
        let mut pending = vec![pkg];
        while let Some(pkg) = pending.pop() {
            for &child in self.children(pkg).iter() {
                if !seen.insert(child.dep_path.as_str()) {
                    continue;
                }
                if bound_peers(child).any(|(bound, _)| bound == peer) {
                    let below = self.children(child);
                    providers.extend(below.iter().filter(|provider| provider.name == peer));
                } else if child
                    .transitive_peer_dependencies
                    .iter()
                    .any(|it| it == peer)
                {
                    pending.push(child);
                }
            }
        }
        providers
    }

    fn children(&self, pkg: &'g LockedPackage) -> Arc<[&'g LockedPackage]> {
        let mut known = self.children.borrow_mut();
        let children = known.entry(pkg.dep_path.as_str()).or_insert_with(|| {
            let edges = pkg.dependencies.iter();
            let targets = edges.filter_map(|(name, edge)| self.lockfile.edge_target(name, edge));
            targets
                .filter_map(|key| self.lockfile.packages.get(&key))
                .collect()
        });
        children.clone()
    }
}

/// The lockfile as the packages that stay where it has them know it. Each goes on with what
/// provides its peer there, whatever is hoisted to the project now
/// (`pinLockedPeerProviders` in pnpm).
#[derive(Clone, Copy)]
pub(super) struct Pins<'g> {
    lockfile: &'g LockfileGraph,
    providers: KeptProviders,
    same_specifier: bool,
    picked: Option<&'g PickedPeers>,
}

impl<'g> Pins<'g> {
    /// What the lockfile has for `dep` of `project`, as long as it is the package that is
    /// there `now`.
    pub fn direct(
        self,
        project: &str,
        dep: &DirectDep,
        now: &LockedPackage,
    ) -> Option<&'g LockedPackage> {
        kept_dependency(self.lockfile, project, dep, now, self.same_specifier)
    }

    /// What it has for the dependency `name` of `parent`, as long as that is there `now`.
    pub fn below(
        self,
        parent: &LockedPackage,
        name: &str,
        now: &LockedPackage,
    ) -> Option<&'g LockedPackage> {
        self.edge(parent, name)
            .filter(|locked| is_same_package(locked, now))
    }

    pub fn has_picks(self) -> bool {
        self.picked.is_some_and(|picked| !picked.is_empty())
    }

    /// Whether the resolve has picked a version of `peer` for `project`.
    pub fn is_picked(self, project: &str, peer: &str) -> bool {
        let picked = self.picked.and_then(|picked| picked.get(project));
        picked.is_some_and(|picked| picked.contains_key(peer))
    }

    /// What provides `peer` to `locked`, if that stays.
    pub fn provider(self, locked: &LockedPackage, peer: &str) -> Option<&'g LockedPackage> {
        self.edge(locked, peer)
            .filter(|it| !locked.is_own_dependency(peer) && keeps_provider(self.providers, it))
    }

    fn edge(self, package: &LockedPackage, name: &str) -> Option<&'g LockedPackage> {
        let tail = package.dependencies.get(name)?;
        let key = self.lockfile.edge_target(name, tail)?;
        self.lockfile.packages.get(&key)
    }
}

/// Whether `provider` is one of those that are `kept`.
pub(crate) fn keeps_provider(kept: KeptProviders, provider: &LockedPackage) -> bool {
    match kept {
        KeptProviders::None => false,
        KeptProviders::Leaves => {
            provider.dependencies.is_empty() && provider.peer_dependencies.is_empty()
        }
        KeptProviders::Any => true,
    }
}

/// The peers that something provides to `pkg`, each with the version.
fn bound_peers(pkg: &LockedPackage) -> impl Iterator<Item = (&str, &str)> {
    let peers = pkg.peer_dependencies.keys();
    let peers = peers.filter(|peer| !pkg.is_own_dependency(peer));
    peers.filter_map(|peer| Some((peer.as_str(), canonical_tail(pkg.dependencies.get(peer)?))))
}

/// The packages that the peer suffix of `key` names, each with its version. `None` where it
/// is a hash.
fn named_in_suffix(key: &str) -> Option<Vec<(&str, &str)>> {
    let suffix = &key[canonical_tail(key).len()..];
    let named = suffix.split(['(', ')']).filter(|it| !it.is_empty());
    named
        .map(|package| {
            let at = package.get(1..)?.find('@')? + 1;
            Some((&package[..at], &package[at + 1..]))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pkg(
        key: &str,
        peers: &[(&str, &str)],
        deps: &[(&str, &str)],
        transitive: &[&str],
    ) -> LockedPackage {
        let head = canonical_tail(key);
        let (name, version) = head.rsplit_once('@').unwrap();
        let edges = peers.iter().chain(deps);
        LockedPackage {
            name: name.to_string(),
            version: version.to_string(),
            dep_path: key.to_string(),
            peer_dependencies: (peers.iter())
                .map(|(peer, _)| (peer.to_string(), "*".to_string()))
                .collect(),
            optional_dependencies: (peers.iter())
                .map(|(peer, version)| (peer.to_string(), version.to_string()))
                .collect(),
            dependencies: edges
                .map(|(name, version)| (name.to_string(), version.to_string()))
                .collect(),
            transitive_peer_dependencies: transitive.iter().map(|it| it.to_string()).collect(),
            ..LockedPackage::default()
        }
    }

    fn lockfile(packages: Vec<LockedPackage>, projects: &[(&str, &str, &str)]) -> LockfileGraph {
        let mut lockfile = LockfileGraph::default();
        for (project, name, tail) in projects {
            let deps = lockfile.importers.entry(project.to_string()).or_default();
            deps.push(DirectDep {
                name: name.to_string(),
                dep_path: format!("{name}@{tail}"),
                dep_type: aube_lockfile::DepType::Production,
                specifier: Some("^1.0.0".to_string()),
            });
        }
        let packages = packages.into_iter().map(|pkg| (pkg.dep_path.clone(), pkg));
        lockfile.packages = packages.collect();
        lockfile
    }

    /// The versions `peer` has for `project` while it goes on with its dependencies.
    fn versions(lockfile: &LockfileGraph, project: &str, peer: &str) -> Vec<String> {
        let weights = aube_util::EngineContext::default().version_weights(true);
        assert_eq!(weights.peers_from, PeersFrom::SameSpecifier);
        let recorded = RecordedPeers::of(Some(lockfile), weights).unwrap();
        let deps = lockfile.importers.get(project).into_iter().flatten();
        let now = deps.map(|dep| (dep, &lockfile.packages[&dep.dep_path]));
        let of_project = recorded.of_project(project, now);
        let versions = of_project.get(peer).into_iter().flatten();
        let mut versions: Vec<_> = versions.map(|it| it.to_string()).collect();
        versions.sort();
        versions
    }

    #[test]
    fn each_project_has_the_peers_of_its_own_dependencies() {
        let lockfile = lockfile(
            vec![
                pkg("host@1.0.0(ui@1.0.0)", &[("ui", "1.0.0")], &[], &[]),
                pkg("host@1.0.0(ui@2.0.0)", &[("ui", "2.0.0")], &[], &[]),
                pkg(
                    "uses@1.0.0(kit@1.0.0(ui@2.0.0))",
                    &[],
                    &[("kit-user", "1.0.0(kit@1.0.0(ui@2.0.0))")],
                    &["kit", "ui"],
                ),
                pkg("ui@1.0.0", &[], &[], &[]),
                pkg("ui@2.0.0", &[], &[], &[]),
            ],
            &[
                ("a", "host", "1.0.0(ui@1.0.0)"),
                ("b", "host", "1.0.0(ui@2.0.0)"),
                ("c", "uses", "1.0.0(kit@1.0.0(ui@2.0.0))"),
            ],
        );
        assert_eq!(versions(&lockfile, "a", "ui"), ["1.0.0"]);
        assert_eq!(versions(&lockfile, "b", "ui"), ["2.0.0"]);
        assert_eq!(versions(&lockfile, "c", "ui"), ["2.0.0"]);
        assert_eq!(versions(&lockfile, "c", "kit"), ["1.0.0"]);
        assert_eq!(versions(&lockfile, "new", "ui"), ["1.0.0", "2.0.0"]);
    }

    #[test]
    fn what_a_hashed_suffix_stands_for_is_read_from_the_packages_below() {
        let hash = "0a1b2c3d4e";
        let lockfile = lockfile(
            vec![
                pkg(
                    &format!("top@1.0.0({hash})"),
                    &[("kit", "1.0.0(ui@2.0.0)")],
                    &[
                        ("mid", &format!("1.0.0({hash})")),
                        ("host", "1.0.0(ui@1.0.0)"),
                    ],
                    &["deep"],
                ),
                pkg(
                    &format!("mid@1.0.0({hash})"),
                    &[],
                    &[("low", "1.0.0(deep@3.0.0)")],
                    &["deep"],
                ),
                pkg("low@1.0.0(deep@3.0.0)", &[("deep", "3.0.0")], &[], &[]),
                // `top` provides this peer itself.
                pkg("host@1.0.0(ui@1.0.0)", &[("ui", "1.0.0")], &[], &[]),
                pkg("kit@1.0.0(ui@2.0.0)", &[("ui", "2.0.0")], &[], &[]),
                pkg("deep@3.0.0", &[], &[], &[]),
                pkg("ui@1.0.0", &[], &[], &[]),
                pkg("ui@2.0.0", &[], &[], &[]),
            ],
            &[("a", "top", &format!("1.0.0({hash})"))],
        );
        assert_eq!(versions(&lockfile, "a", "kit"), ["1.0.0"]);
        assert_eq!(versions(&lockfile, "a", "deep"), ["3.0.0"]);
        assert_eq!(versions(&lockfile, "a", "ui"), ["2.0.0"]);
    }

    #[test]
    fn a_package_goes_on_with_the_peer_it_has_itself() {
        // Beside its optional peer, `both` has the package as a dependency.
        let mut both = pkg("both@1.0.0", &[], &[("ui", "1.0.0")], &[]);
        both.peer_dependencies.insert("ui".into(), "*".into());
        let optional = aube_lockfile::PeerDepMeta { optional: true };
        both.peer_dependencies_meta.insert("ui".into(), optional);
        let host = pkg("host@1.0.0(ui@1.0.0)", &[("ui", "1.0.0")], &[], &[]);
        let below = &[("host", "1.0.0(ui@1.0.0)")];
        let uses = pkg("uses@1.0.0(ui@1.0.0)", &[], below, &["ui"]);
        let ui = pkg("ui@1.0.0", &[], &[], &[]);
        let lockfile = lockfile(vec![both.clone(), host.clone(), uses.clone(), ui], &[]);
        let pins = Pins {
            lockfile: &lockfile,
            providers: KeptProviders::Any,
            same_specifier: false,
            picked: None,
        };
        let key = |it: Option<&LockedPackage>| it.map(|it| it.dep_path.clone());

        let now = |key| pkg(key, &[], &[], &[]);
        let there = pins.below(&uses, "host", &now("host@1.0.0"));
        assert_eq!(key(there).as_deref(), Some("host@1.0.0(ui@1.0.0)"));
        assert_eq!(key(pins.below(&uses, "host", &now("host@1.1.0"))), None);

        assert_eq!(key(pins.provider(&host, "ui")).as_deref(), Some("ui@1.0.0"));
        assert_eq!(key(pins.provider(&both, "ui")), None);
    }

    /// pnpm 12.30 goes on with such a version for a peer that the workspace root asks for.
    #[test]
    fn a_projects_packages_agree_on_what_provides_their_peer() {
        let host = |ui: &str| pkg(&format!("host@1.0.0(ui@{ui})"), &[("ui", ui)], &[], &[]);
        let link = LockedPackage {
            local_source: Some(aube_lockfile::LocalSource::Link("app".into())),
            ..pkg("app@link:app", &[], &[], &[])
        };
        let tools = pkg("tools@1.0.0", &[], &[("host", "1.0.0(ui@1.1.0)")], &[]);
        let packages = vec![
            host("1.0.0"),
            host("1.1.0"),
            tools,
            link,
            pkg("own@1.0.0", &[], &[("ui", "1.1.0")], &[]),
            pkg("ui@1.0.0", &[], &[], &[]),
            pkg("ui@1.1.0", &[], &[], &[]),
        ];
        let rows = [
            ("app", "host", "1.0.0(ui@1.0.0)"),
            ("app", "own", "1.0.0"),
            ("app", "tools", "1.0.0"),
            ("below", "tools", "1.0.0"),
            ("beside", "app", "link:app"),
            ("beside", "ui", "1.1.0"),
        ];
        let mut lockfile = lockfile(packages, &rows);
        let app = lockfile.importers.get_mut("app").unwrap();
        app[2].dep_type = DepType::Dev;
        let weights = aube_util::EngineContext::default().version_weights(false);
        let recorded = RecordedPeers::of(Some(&lockfile), weights).unwrap();
        for (project, below, expected) in [
            ("app", "2.0.0", None),
            ("app", "1.1.0", Some("1.0.0")),
            ("below", "2.0.0", Some("1.1.0")),
            ("beside", "2.0.0", Some("1.0.0")),
            ("new", "2.0.0", None),
        ] {
            let provider = recorded.only_provider(project, "ui", |version| version < below);
            assert_eq!(provider.as_deref(), expected, "{project}, below {below}");
        }
    }
}
