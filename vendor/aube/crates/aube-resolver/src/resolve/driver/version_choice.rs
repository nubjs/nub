//! The version a range takes in a project that goes by pnpm's weights, see
//! [`VersionWeights`].
//!
//! The other package managers put a range onto any version of the tree that it admits,
//! which the driver does by itself.

use super::locked_places::LockedPlaces;
use super::{OwnDependency, ResolveDriver, peer_is_optional};
use crate::local_source::dep_path_for;
use crate::locked_index::{is_same_package, kept_dependency};
use crate::named_registry::is_from;
use crate::peer_context::keeps_provider;
use crate::resolve::vulnerable::is_vulnerable;
use crate::semver_util::{
    PublishTimes, is_newer, is_semver_range, peer_version_range, ranges_intersect,
    version_satisfies,
};
use crate::{Error, FxHashMap, PeerHoisting, ResolveTask, Resolver};
use aube_lockfile::{LockedPackage, declared_dependencies};
use aube_manifest::PackageJson;
use aube_registry::{Packument, RegistryPackage};
use aube_util::named_registry::{plain_version, unaliased_version};
use aube_util::overrides::{Above, Blocks, Declared, ancestor_frames};
use aube_util::pkg::{NpmSpec, parse_npm_spec};
use aube_util::{
    ChosenVersions, KeepsPeers, LockedPeers, LockedProviders, PeersWithoutInstall, RaisesLocked,
    RecordedCatalogs, VersionWeights, WholeSubtrees,
};
use std::collections::{BTreeMap, BTreeSet};

/// What a resolve keeps for its choices.
pub(super) struct VersionChoice<'a> {
    pub(super) weights: VersionWeights,
    /// Package name → what the projects' manifests ask for, by importer path.
    declared: FxHashMap<String, Vec<(String, String)>>,
    /// Package name → the projects that have it as a peer and nothing else.
    peer_of: FxHashMap<String, Vec<String>>,
    /// Package → where it was first reached. The siblings of the packages above are what
    /// counts as chosen.
    pub(super) reached: FxHashMap<String, Reached<'a>>,
    pub(super) places: LockedPlaces<'a>,
    /// See [`ResolveDriver::held`], for the task that is being resolved.
    held: Option<&'a LockedPackage>,
    /// Package name → the aliases it is installed under.
    aliases: FxHashMap<String, BTreeSet<String>>,
    /// What ranges took where nothing was preferred.
    unweighed: FxHashMap<(RegistryPackage, String), String>,
    /// See [`ResolveDriver::moved_dependencies`].
    pub(super) moved: Option<FxHashMap<String, Vec<(String, String)>>>,
    /// See [`reads_every_dependency`].
    reads_all: bool,
}

pub(super) struct Reached<'a> {
    /// The package whose dependency it is there, or `None` for a project's own.
    parent: Option<String>,
    /// See [`ResolveDriver::level`].
    pub(super) level: usize,
    /// What the lockfile has in that place.
    pub(super) held: Option<&'a LockedPackage>,
    /// Whether [`ResolveDriver::put_back`] has looked at it.
    pub(super) is_placed: bool,
    /// The project that has that place, if a new way in another one led there first.
    pub(super) project: Option<String>,
}

impl VersionChoice<'_> {
    pub(super) fn new(
        weights: VersionWeights,
        resolver: &Resolver,
        manifests: &[(String, PackageJson)],
        blocks: &BTreeMap<String, Blocks>,
        reads_all: bool,
    ) -> Self {
        let mut declared: FxHashMap<String, Vec<(String, String)>> = FxHashMap::default();
        let mut peer_of: FxHashMap<String, Vec<String>> = FxHashMap::default();
        let outside = Blocks::default();
        for (importer, manifest) in manifests {
            for peer in manifest.peer_dependencies.keys() {
                let is_more = manifest.dependencies.contains_key(peer)
                    || manifest.dev_dependencies.contains_key(peer)
                    || manifest.optional_dependencies.contains_key(peer);
                if !is_more {
                    let projects = peer_of.entry(peer.clone()).or_default();
                    projects.push(importer.clone());
                }
            }
            let ignored = &resolver.ignored_optional_dependencies;
            let precedence = resolver.section_precedence;
            let specs = declared_dependencies(manifest, ignored, precedence, |_| false);
            let blocks = blocks.get(importer).unwrap_or(&outside);
            for declaration in specs {
                let (name, spec) = (declaration.name, declaration.range);
                // pnpm takes its reasons from the manifests that the overrides have rewritten.
                let given = resolver.override_of((importer, manifest), blocks, name, spec);
                let entry = resolver.resolve_catalog_spec(name, given.unwrap_or(spec));
                let spec = match (entry, given) {
                    (_, Some("-")) => continue,
                    (Ok(Some((_, entry))), given) if given.is_some() || weights.catalogs => entry,
                    (Ok(None), given) => given.unwrap_or(spec).to_string(),
                    _ => continue,
                };
                let of_package = declared.entry(name.clone()).or_default();
                of_package.push((importer.clone(), spec));
            }
        }
        Self {
            weights,
            declared,
            peer_of,
            reached: FxHashMap::default(),
            places: LockedPlaces::default(),
            held: None,
            aliases: FxHashMap::default(),
            unweighed: FxHashMap::default(),
            moved: None,
            reads_all,
        }
    }

    /// Whether no package of the lockfile stays together with all that is below it.
    pub(super) fn takes_nothing_whole(&self) -> bool {
        self.reads_all || self.weights.whole_subtrees == WholeSubtrees::Never
    }

    /// Remember what `task` took where [`ResolveDriver::weigh`] had no reason for a version.
    pub(super) fn record_unweighed(&mut self, task: &ResolveTask, version: &str) {
        // Some resolution modes give a project's own dependency the lowest version.
        if !task.is_root {
            let range = (task.package(), task.range.clone());
            self.unweighed.insert(range, version.to_string());
        }
    }
}

#[derive(Clone, Copy, PartialEq)]
pub(super) enum Kind {
    Version,
    Range,
    Tag,
}

/// One entry of pnpm's `preferredVersions`.
struct Reason {
    selector: String,
    kind: Kind,
    weight: u64,
}

/// The reasons to prefer one of the versions that a range admits.
#[derive(Default)]
struct Reasons {
    all: Vec<Reason>,
    /// The versions among them that the resolve or the lockfile has, so that they need no
    /// metadata.
    at_hand: BTreeSet<String>,
    /// Those of [`Self::at_hand`] that only a dedupe or an import would keep, which the limit
    /// for new versions holds for.
    unchecked: BTreeSet<String>,
}

impl Reasons {
    fn get(&mut self, selector: &str) -> Option<&mut Reason> {
        self.all.iter_mut().find(|it| it.selector == selector)
    }

    fn add(&mut self, selector: &str, kind: Kind, weight: u64, adds: bool) {
        match self.get(selector) {
            Some(known) if adds => known.weight += weight,
            Some(_) => {}
            None => self.all.push(Reason {
                selector: selector.to_string(),
                kind,
                weight,
            }),
        }
    }

    fn weight(&self, version: &str, tagged: impl Fn(&str) -> bool) -> u64 {
        let admitting = self.all.iter().filter(|it| match it.kind {
            Kind::Version => it.selector == version,
            Kind::Range => version_satisfies(version, &it.selector),
            Kind::Tag => tagged(&it.selector),
        });
        admitting.map(|it| it.weight).sum()
    }

    /// Whether another version at hand weighs as much as `best`.
    fn ties(&self, best: &(String, u64)) -> bool {
        let mut others = self.at_hand.iter().filter(|version| **version != best.0);
        others.any(|version| self.weight(version, |_| false) == best.1)
    }

    /// The most that a version could weigh that isn't at hand.
    fn weight_elsewhere(&self) -> u64 {
        let elsewhere = (self.all.iter())
            .filter(|it| it.kind != Kind::Version || !self.at_hand.contains(&it.selector));
        elsewhere.map(|it| it.weight).sum()
    }
}

/// What a specifier of a manifest is to pnpm, or `None` for one that names another place,
/// such as `workspace:` or `npm:`.
pub(super) fn kind_of(specifier: &str) -> Option<Kind> {
    let is_plain = |c: char| c.is_ascii_alphanumeric() || "-_.!~*'()".contains(c);
    if node_semver::Version::parse(specifier).is_ok() {
        Some(Kind::Version)
    } else if is_semver_range(specifier) {
        Some(Kind::Range)
    } else {
        specifier.chars().all(is_plain).then_some(Kind::Tag)
    }
}

impl<'a> ResolveDriver<'a> {
    /// Whether [`Self::weigh`] has to say which version `task` takes.
    pub(super) fn goes_by_weight(&self, task: &ResolveTask) -> bool {
        self.choice.is_some()
            && !task.auto_peer
            && kind_of(&task.range) == Some(Kind::Range)
            && self.importer_pin(task).is_none()
    }

    /// Whether what a project had for `task` under another specifier, the `recorded` one, is
    /// only one of the locked versions now.
    pub(super) fn forgets_respecified(&self, task: &ResolveTask, recorded: Option<&str>) -> bool {
        let keeps = |choice: &VersionChoice<'_>| choice.weights.keeps_respecified;
        self.choice.as_ref().is_some_and(|choice| !keeps(choice))
            && recorded.is_some_and(|it| task.lockfile_specifier().as_deref() != Some(it))
    }

    /// The version `task`'s range takes for one of pnpm's reasons, or for none the one it
    /// took before. `None` leaves it to the metadata.
    ///
    /// Mostly what is at hand settles it. Only a manifest's range can prefer a version that
    /// nothing has chosen yet.
    pub(super) async fn weigh(&mut self, task: &ResolveTask) -> Result<Option<String>, Error> {
        let version = self.heaviest_version(task).await?;
        let own_outranks = |choice: &VersionChoice<'_>| choice.weights.own_outranks;
        if !self.choice.as_ref().is_some_and(own_outranks) || !self.was_locked(task) {
            return Ok(version);
        }
        let own = self.own_versions(&task.importer, task.registry_name());
        let own = own.into_iter().filter(|own| {
            version_satisfies(own, &task.range)
                && version
                    .as_ref()
                    .is_some_and(|version| is_newer(own, version))
                && !self.is_affected(task, own)
        });
        Ok(own.reduce(higher).or(version))
    }

    /// Whether the lockfile that a dedupe starts from holds the package that `task` is a
    /// dependency of.
    fn was_locked(&self, task: &ResolveTask) -> bool {
        let parent = task.parent.as_ref().and_then(|it| self.resolved.get(it));
        parent.is_some_and(|parent| {
            let locked = self.resolver.preferred_versions.get(parent.registry_name());
            locked.is_some_and(|versions| {
                let version = parent.version_in_key();
                versions.iter().any(|locked| *locked == version)
            })
        })
    }

    async fn heaviest_version(&mut self, task: &ResolveTask) -> Result<Option<String>, Error> {
        let reasons = self.reasons(task, Some(&task.range));
        if reasons.all.is_empty() {
            return Ok(self.took_before(task).cloned());
        }
        let elsewhere = reasons.weight_elsewhere();
        let lowest = self.picks_lowest(task);
        let at_hand = reasons.at_hand.iter().map(String::as_str);
        let passes_deprecated =
            (self.choice.as_ref()).is_some_and(|it| it.weights.passes_deprecated);
        let order = Order {
            lowest,
            passes_deprecated,
        };
        let best = heaviest(&reasons, at_hand, None, order);
        // Which one comes first among equals is up to their metadata.
        let has_equal = best.as_ref().is_some_and(|best| reasons.ties(best));
        let is_settled = best
            .as_ref()
            .map_or(elsewhere == 0, |(_, weight)| *weight > elsewhere)
            && !has_equal;
        let is_checked = |(version, _): &(String, u64)| {
            !reasons.unchecked.contains(version) || self.cutoff_of(task, version).is_none()
        };
        if is_settled && best.as_ref().is_none_or(is_checked) {
            return Ok(best.map(|(version, _)| version));
        }
        let package = task.package();
        self.await_packument(&package).await?;
        let Some(packument) = self.resolver.cache.get(&package) else {
            return Ok(best.map(|(version, _)| version));
        };
        let times = PublishTimes::read(packument, self.undated_versions());
        // A cached copy can lack a version, so that it only confirms the one that is ahead.
        let is_ahead = |(version, _): &(String, u64)| {
            times.clear(version, self.cutoff_of(task, version))
                || !packument.versions.contains_key(version)
        };
        if is_settled && best.as_ref().is_some_and(is_ahead) {
            return Ok(best.map(|(version, _)| version));
        }
        let clears = |version: &str| times.clear(version, self.cutoff_of(task, version));
        let published = packument.versions.keys().map(String::as_str);
        let published = published.filter(|version| {
            version_satisfies(version, &task.range) && !self.is_affected(task, version)
        });
        // Where every version is too young, a limit that isn't strict gives way.
        let age = self.resolver.minimum_release_age.as_ref();
        let gives_way = age.is_some_and(|age| !age.strict) && !published.clone().any(clears);
        let published = published.filter(|version| {
            clears(version) || gives_way && times.clear(version, self.time_cutoff.as_deref())
        });
        let at_hand = reasons.at_hand.difference(&reasons.unchecked);
        let versions = published.chain(at_hand.map(String::as_str));
        let best = heaviest(&reasons, versions, Some(packument), order);
        Ok(best.map(|(version, _)| version))
    }

    /// Remember where the package at `dep_path` was reached, as it is visited.
    pub(super) fn record_parent(&mut self, task: &ResolveTask, dep_path: &str) {
        let level = self.level(task);
        let Some(choice) = &mut self.choice else {
            return;
        };
        let above = task.parent.as_ref().and_then(|it| choice.reached.get(it));
        let project = above.and_then(|above| above.project.clone());
        // A missing peer is installed as the project's own, and the lockfile doesn't say so.
        let here = Reached {
            parent: task.parent.clone().filter(|_| !task.auto_peer),
            level,
            held: choice.held.filter(|_| !task.auto_peer),
            is_placed: false,
            project,
        };
        choice.reached.entry(dep_path.to_string()).or_insert(here);
        if let Some(package) = task.alias_of() {
            let aliases = choice.aliases.entry(package).or_default();
            aliases.insert(task.name.clone());
        }
    }

    /// Resolve the dependencies of the package at `dep_path`, which was visited before, on
    /// the way that `task` took to it, where a later project was to do so. That one has the
    /// package higher up, so it goes ahead where that is an old place, and this one isn't.
    pub(super) fn take_over(&mut self, task: &ResolveTask, dep_path: &str) {
        if self.is_where_it_was(dep_path) {
            let choice = self.choice.as_ref();
            let there = choice.and_then(|it| it.reached.get(dep_path)?.held);
            let here = choice.and_then(|it| it.held);
            if here.map(|it| &it.dep_path) != there.map(|it| &it.dep_path) {
                return;
            }
        }
        let edges = self.queue.take_from_later(&task.importer, dep_path);
        if edges.is_empty() {
            return;
        }
        if let Some(choice) = &mut self.choice {
            choice.reached.remove(dep_path);
        }
        self.record_parent(task, dep_path);
        for mut edge in edges {
            let package = edge.ancestors.last().cloned();
            edge.ancestors = task.ancestors.iter().cloned().chain(package).collect();
            edge.importer = task.importer.clone();
            self.queue.push_back(edge);
        }
    }

    /// Hold `task` to the version that the lockfile has for it, or release it from that, as
    /// the project's pnpm does.
    ///
    /// A dependency stays as it is locked while the package it belongs to is reached where
    /// the lockfile has that package, too, and no project got another version of what it
    /// depends on.
    pub(super) async fn follow_lockfile(&mut self, task: &mut ResolveTask) -> Result<(), Error> {
        if self.choice.is_none() {
            return Ok(());
        }
        let is_locked = std::mem::take(&mut task.is_locked)
            && kind_of(plain_version(&task.range)) == Some(Kind::Version);
        self.put_back(task);
        let held = self.moved_by_override(task).or_else(|| self.held(task));
        if let Some(choice) = &mut self.choice {
            choice.held = held;
        }
        if self.existing.is_none() || self.leaves_locked(task) {
            return Ok(());
        }
        let stays = match &task.parent {
            Some(parent) => self.is_where_it_was(parent),
            None => task.is_root,
        };
        if task.parent.is_some() {
            self.hold_or_release(task, held, is_locked, stays).await?;
        }
        if let Some(held) = held
            .filter(|held| stays && (task.is_root || plain_version(&task.range) == held.version))
        {
            self.record_place(task, held);
        }
        Ok(())
    }

    async fn hold_or_release(
        &mut self,
        task: &mut ResolveTask,
        held: Option<&'a LockedPackage>,
        is_locked: bool,
        stays: bool,
    ) -> Result<(), Error> {
        let Some(weights) = self.choice.as_ref().map(|choice| choice.weights) else {
            return Ok(());
        };
        if is_locked && !stays {
            if !weights.keeps_moved
                && self.is_contested(task)
                && let Some(declared) = self.declared_range(task).await?
            {
                task.range = declared;
            }
            return Ok(());
        }
        if !is_locked {
            let holds =
                (stays || weights.keeps_replaced) && kind_of(&task.range) == Some(Kind::Range);
            let registry = task.registry.as_deref();
            let Some(held) = held.filter(|held| {
                holds
                    && is_version_of(held, task.registry_name())
                    && is_from(&self.resolver.client, held, registry)
                    && !self.abandoned.contains(held.dep_path.as_str())
                    && !self.is_affected(task, &held.version)
            }) else {
                return Ok(());
            };
            task.stand_in(held.version.clone());
        }
        let released = weights.weighs_locked && self.is_moved(task);
        let targets = match stays {
            true => self.raise_targets(task),
            false => Vec::new(),
        };
        if !released && targets.is_empty() {
            return Ok(());
        }
        // Another project's version can be a target without being a reason.
        let mut declared = task.declared.clone();
        if declared.is_none() && (!targets.is_empty() || self.is_contested(task)) {
            declared = self.declared_range(task).await?;
        }
        let Some(declared) = declared else {
            return Ok(());
        };
        let target = (targets.into_iter())
            .filter(|target| version_satisfies(target, &declared))
            .reduce(higher);
        if let Some(target) = target {
            task.range = target;
        } else if released {
            task.range = declared;
        }
        Ok(())
    }

    /// What the lockfile has in the place of `task`: for a project's own dependency as long
    /// as the manifest asks for the same, and for any other as the dependency of what the
    /// package above was there.
    fn held(&self, task: &ResolveTask) -> Option<&'a LockedPackage> {
        let existing = self.existing?;
        let Some(parent) = &task.parent else {
            let mut own = existing.importers.get(&task.importer)?.iter();
            let dep = own.find(|dep| task.is_root && dep.name == task.name)?;
            let asked = task.lockfile_specifier();
            let is_asked = dep.specifier.is_none() || dep.specifier == asked;
            let admits = self.choice.as_ref()?.weights.keeps_respecified;
            return existing.packages.get(&dep.dep_path).filter(|locked| {
                is_asked
                    || admits
                        && is_version_of(locked, task.registry_name())
                        && version_satisfies(&locked.version, &task.range)
            });
        };
        let above = self.choice.as_ref()?.reached.get(parent)?.held?;
        let edge = above.dependencies.get(&task.name)?;
        let held = existing
            .packages
            .get(&existing.edge_target(&task.name, edge)?)?;
        version_satisfies(&held.version, plain_version(&task.range)).then_some(held)
    }

    /// What the lockfile has for `task` once pnpm 12 has put a new override into it, which it
    /// does before it resolves: the highest version there that the override admits.
    pub(super) fn moved_by_override(&self, task: &ResolveTask) -> Option<&'a LockedPackage> {
        let mut rules = self.overrides_in_lockfile.iter();
        let section = Some(task.section());
        let rule = rules.find(|rule| rule.names(&task.name, section))?;
        let parents = self.parents_in_selectors(task);
        if !rule.claims(
            &task.name,
            section,
            &ancestor_frames(&parents),
            &task.blocks,
        ) {
            return None;
        }
        self.locked_index.find_highest_satisfying(
            &task.name,
            &task.range,
            |locked| self.is_wanted(task, locked),
            &self.resolver.vulnerable_ranges,
        )
    }

    /// Whether the package at `dep_path` was reached where the lockfile has the same one.
    pub(super) fn is_where_it_was(&self, dep_path: &str) -> bool {
        let reached = self.choice.as_ref().and_then(|it| it.reached.get(dep_path));
        let held = reached.and_then(|reached| reached.held);
        held.zip(self.resolved.get(dep_path))
            .is_some_and(|(held, now)| is_same_package(held, now))
    }

    /// Whether some range could take another version for `task` than the locked one. Nothing
    /// outweighs that where every reason speaks for it, which spares most dependencies the
    /// request in [`Self::declared_range`].
    fn is_contested(&self, task: &ResolveTask) -> bool {
        let locked = plain_version(&task.range);
        let reasons = self.reasons(task, None);
        reasons.all.iter().any(|reason| match reason.kind {
            Kind::Version => reason.selector != locked,
            Kind::Range => !version_satisfies(locked, &reason.selector),
            Kind::Tag => true,
        })
    }

    /// The range that `task`'s package declares for it, from the package's manifest, or the
    /// one that an override gives it instead.
    async fn declared_range(&mut self, task: &ResolveTask) -> Result<Option<String>, Error> {
        let OwnDependency::Range(_, declared) = self.own_dependency(task).await? else {
            return Ok(None);
        };
        let above = Above {
            parents: &self.parents_in_selectors(task),
            blocks: &task.blocks,
        };
        let (given, _) = self.enter_override(
            Declared::new(&task.name, &declared, Some(task.section())),
            above,
        );
        let declared = given.map_or(declared, str::to_string);
        let declared = match parse_npm_spec(&declared) {
            Some(NpmSpec::Alias { range, .. }) => range.unwrap_or_default(),
            Some(NpmSpec::Range(range)) => range,
            None => &declared,
        };
        Ok((kind_of(declared) == Some(Kind::Range)).then(|| declared.to_string()))
    }

    /// Whether a project got another version of what `task` depends on.
    fn is_moved(&mut self, task: &ResolveTask) -> bool {
        let parent = task.parent.as_deref();
        let choice = self.choice.as_ref();
        let above = parent.and_then(|parent| choice?.reached.get(parent));
        // pnpm starts on the packages that a project depends on before it looks at the
        // projects after that one.
        let is_first_level = above.is_some_and(|above| above.parent.is_none());
        let mut moved = self.moved(task).iter();
        moved.any(|(importer, _)| !is_first_level || *importer <= task.importer)
    }

    /// The versions higher than the locked one that `task` goes up to, if its range admits
    /// them.
    fn raise_targets(&mut self, task: &ResolveTask) -> Vec<String> {
        let raises = self.choice.as_ref().map(|it| it.weights.raises_locked);
        let package = task.registry_name();
        let project = self.project_of_place(task);
        let mut targets = match raises {
            None | Some(RaisesLocked::Never) => return Vec::new(),
            Some(RaisesLocked::New) => {
                let own = self.own_versions(project, package).into_iter();
                let own = own.filter(|version| !self.is_in_lockfile(task, version));
                own.chain(self.named_versions(task)).collect()
            }
            Some(raises) => match self.own_versions(project, package) {
                own if !own.is_empty() => own,
                _ if raises == RaisesLocked::Own => self.named_versions(task),
                _ if raises == RaisesLocked::UnlessWhole => {
                    let moved = self.moved(task).iter();
                    moved.map(|(_, version)| version.clone()).collect()
                }
                _ => Vec::new(),
            },
        };
        let locked = plain_version(&task.range);
        targets.retain(|target| is_newer(target, locked) && !self.is_affected(task, target));
        if !targets.is_empty() && self.is_whole(task) {
            targets.clear();
        }
        targets
    }

    /// The project whose place in the lockfile the package above `task` has.
    pub(super) fn project_of_place<'t>(&'t self, task: &'t ResolveTask) -> &'t str {
        let choice = self.choice.as_ref().zip(task.parent.as_ref());
        let above = choice.and_then(|(choice, parent)| choice.reached.get(parent));
        let project = above.and_then(|above| above.project.as_deref());
        project.unwrap_or(&task.importer)
    }

    /// The versions of its package that a manifest names exactly and the lockfile lacks.
    fn named_versions(&self, task: &ResolveTask) -> Vec<String> {
        let choice = self.choice.as_ref();
        let declared = choice.and_then(|it| it.declared.get(task.registry_name()));
        let named = declared.into_iter().flatten().map(|(_, asked)| asked);
        let new = named.filter(|asked| {
            kind_of(asked) == Some(Kind::Version) && !self.is_in_lockfile(task, asked)
        });
        new.cloned().collect()
    }

    fn is_in_lockfile(&self, task: &ResolveTask, version: &str) -> bool {
        let mut locked = self.locked_index.of_package(task.registry_name());
        locked.any(|pkg| pkg.version == version)
    }

    /// The entries of [`Self::moved_dependencies`] for the package of `task`.
    fn moved(&mut self, task: &ResolveTask) -> &[(String, String)] {
        self.find_moved();
        let moved = self.choice.as_ref().and_then(|it| it.moved.as_ref());
        let of_package = moved.and_then(|moved| moved.get(task.registry_name()));
        of_package.map_or(&[], Vec::as_slice)
    }

    pub(super) fn find_moved(&mut self) {
        if self.choice.as_ref().is_some_and(|it| it.moved.is_none()) {
            let moved = self.moved_dependencies();
            self.choice.as_mut().expect("checked above").moved = Some(moved);
            self.find_dependents();
            // What tells whether a dependency may follow is asked for at once.
            let waiting = self.queue.iter().filter(|task| self.may_follow(task));
            let parents: Vec<_> = waiting.filter_map(|it| self.published_parent(it)).collect();
            for (package, version) in parents {
                self.ensure_manifest_fetch(&package, &version);
            }
        }
    }

    /// Whether a project has another version of what `task` is locked at that may count for
    /// it, too.
    fn may_follow(&self, task: &ResolveTask) -> bool {
        let locked = plain_version(&task.range);
        let choice = self.choice.as_ref().filter(|_| task.is_locked);
        let moved = choice.and_then(|it| it.moved.as_ref()?.get(task.registry_name()));
        let is_raised = || {
            let above = choice?.reached.get(task.parent.as_ref()?)?;
            Some(self.raises_dependencies_of(above.held?, &task.importer))
        };
        let own = || self.own_versions(&task.importer, task.registry_name());
        moved.is_some_and(|moved| moved.iter().any(|(_, version)| version != locked))
            || task.is_locked
                && is_raised() == Some(true)
                && own().iter().any(|own| is_newer(own, locked))
    }

    /// Ask ahead for the manifest of `locked`, just reused in `importer` as the package at
    /// `dep_path`, if one of its dependencies may need it in [`Self::declared_range`].
    pub(super) fn expect_release(
        &mut self,
        importer: &str,
        locked: &LockedPackage,
        dep_path: &str,
    ) {
        let Some(choice) = &self.choice else {
            return;
        };
        // What the projects depend on is settled then.
        let is_raised = choice.moved.is_some() && self.raises_dependencies_of(locked, importer);
        let stays = self.is_where_it_was(dep_path);
        if !stays && choice.weights.keeps_moved || locked.local_source.is_some() {
            return;
        }
        let contested = locked.dependencies.iter().any(|(name, edge)| {
            let version = plain_version(super::locked_version(edge));
            if stays {
                let moved = choice.moved.as_ref().and_then(|moved| moved.get(name));
                let own = self.own_versions(importer, name);
                return moved.is_some_and(|moved| moved.iter().any(|(_, it)| it != version))
                    || is_raised && own.iter().any(|own| is_newer(own, version));
            }
            let mut declared = choice.declared.get(name).into_iter().flatten();
            let mut locked = self.locked_index.of_package(name);
            declared.any(|(_, asked)| !version_satisfies(version, asked))
                || locked.any(|it| it.version != version)
        });
        let client = &self.resolver.client;
        let package = client.package(locked.registry_name(), locked.named_registry());
        if contested && let Ok(package) = package {
            self.ensure_manifest_fetch(&package, &locked.version);
        }
    }

    /// Whether the peer that `edge` was recorded for, `optional` or else required, is bound
    /// again.
    pub(super) fn leaves_recorded_peer(
        &self,
        edge: &ResolveTask,
        range: &str,
        optional: bool,
    ) -> bool {
        let Some(weights) = self.choice.as_ref().map(|choice| choice.weights) else {
            return false;
        };
        let in_range = |version: &str| version_satisfies(plain_version(version), range);
        if !self.tree_holds(edge, |version| version == edge.range) {
            // A required one that nothing else in the tree can provide is installed again.
            return optional || self.tree_holds(edge, in_range);
        }
        // The peer pass gives it back to the projects or packages that had it, and to no
        // others.
        let provider = self.resolved.get(&dep_path_for(&edge.name, &edge.range));
        let stays = optional && weights.keeps_peers != KeepsPeers::Never
            || provider.is_some_and(|it| keeps_provider(weights.kept_providers, it));
        let locked = plain_version(&edge.range);
        self.tree_holds(edge, |version| {
            let version = plain_version(version);
            is_newer(version, locked)
                && in_range(version)
                && (stays || !self.is_in_lockfile(edge, version))
        })
    }

    /// The versions of the registry's `package` that the tree has under other names. pnpm
    /// counts them where it looks for one to give a missing peer.
    pub(super) fn aliased_versions<'s>(
        &'s self,
        package: &'s str,
    ) -> impl Iterator<Item = &'s str> {
        let choice = self.choice.as_ref();
        let aliases = choice.and_then(|choice| choice.aliases.get(package));
        let held = aliases.into_iter().flatten().flat_map(|alias| {
            let versions = self.resolved_versions.get(alias).into_iter().flatten();
            versions.map(move |version| (alias, version))
        });
        let held = held.filter(move |(alias, version)| {
            let entry = self.resolved.get(&dep_path_for(alias, version));
            entry.is_some_and(|entry| is_version_of(entry, package))
        });
        held.map(|(_, version)| unaliased_version(version))
    }

    /// The versions of the registry's `package` that the tree has under its own name, where
    /// an alias can have settled as well.
    fn versions_by_name<'s>(
        &'s self,
        package: &'s str,
    ) -> impl Iterator<Item = &'s String> + Clone {
        let settled = self.resolved_versions.get(package).into_iter().flatten();
        settled.filter(move |keyed| {
            let entry = self.resolved.get(&dep_path_for(package, keyed));
            entry.is_none_or(|entry| is_version_of(entry, package))
        })
    }

    /// The highest version of `package` in `range` that the tree has, if it is there only under
    /// another name.
    pub(super) fn highest_aliased(&self, package: &str, range: &str) -> Option<String> {
        let in_range = |keyed: &&str| {
            let version = plain_version(keyed);
            version_satisfies(version, range)
                && !is_vulnerable(package, version, &self.resolver.vulnerable_ranges)
        };
        let highest = |versions: &mut dyn Iterator<Item = &str>| {
            versions.filter(in_range).map(str::to_string).reduce(higher)
        };
        let aliased = highest(&mut self.aliased_versions(package))?;
        let own = highest(&mut self.versions_by_name(package).map(String::as_str));
        own.is_none_or(|own| is_newer(plain_version(&aliased), plain_version(&own)))
            .then_some(aliased)
    }

    /// The versions that the tree has under another name only, or that only the lockfile still
    /// has, and that pnpm might give a peer that it doesn't install, by name. What the peer pass
    /// then hoists nowhere goes with it.
    pub(super) fn locked_peers(&self) -> BTreeSet<(String, String)> {
        let mut found = BTreeSet::new();
        let Some(weights) = self.choice.as_ref().map(|choice| choice.weights) else {
            return found;
        };
        let missed = match self.resolver.auto_install_peers {
            true => PeersWithoutInstall::Optional,
            false => weights.peers_without_install,
        };
        if missed == PeersWithoutInstall::None {
            return found;
        }
        let is_last = weights.locked_peers == LockedPeers::Last;
        let recorded = match is_last || weights.keeps_peers == KeepsPeers::Always {
            true => self.recorded_versions(),
            false => BTreeMap::new(),
        };
        let mut wanted = BTreeSet::new();
        let skips_meta_only = self.resolver.peer_hoisting == PeerHoisting::Pnpm10;
        for pkg in self.resolved.values() {
            for (peer, range) in &pkg.peer_dependencies {
                let is_missing = (missed == PeersWithoutInstall::All
                    || peer_is_optional(pkg, peer))
                    && !pkg.dependencies.contains_key(peer)
                    && !(skips_meta_only && pkg.meta_only_peers.contains(peer));
                if is_missing {
                    wanted.insert((peer.as_str(), range.as_str()));
                }
            }
        }
        for (peer, range) in wanted {
            let range = peer_version_range(range);
            let in_range = |keyed: &String| {
                let version = plain_version(keyed);
                version_satisfies(version, &range)
                    && !is_vulnerable(peer, version, &self.resolver.vulnerable_ranges)
            };
            let aliased = self.highest_aliased(peer, &range);
            found.extend(aliased.clone().map(|version| (peer.to_string(), version)));
            let all = self.versions_by_name(peer);
            let resolved = all.clone().filter(|keyed| in_range(keyed)).cloned();
            let resolved = resolved.chain(aliased).reduce(higher);
            if weights.locked_peers == LockedPeers::Dropped {
                // The version of a project that another one links is one of the tree's.
                let member = self.members.get(peer).filter(|_| self.is_linked(peer));
                let member = member.map(|member| &member.version).filter(|version| {
                    let locked = self.highest_locked(peer, version);
                    in_range(version) && locked.is_some_and(|locked| locked == **version)
                });
                let is_highest = |version: &&String| {
                    let resolved = resolved.as_deref();
                    resolved.is_none_or(|it| is_newer(version, plain_version(it)))
                };
                let member = member.filter(is_highest);
                found.extend(member.map(|version| (peer.to_string(), version.clone())));
                continue;
            }
            if resolved.is_some() && is_last {
                continue;
            }
            // Each project takes its own of these.
            let own = recorded.get(peer).into_iter().flatten();
            let own = own.filter(|keyed| in_range(keyed) && !all.clone().any(|it| it == *keyed));
            found.extend(own.map(|keyed| (peer.to_string(), keyed.clone())));
            let locked = self.highest_locked(peer, &range);
            let outranks = |resolved: String, locked: &str| {
                is_newer(plain_version(locked), plain_version(&resolved))
            };
            if let Some(locked) = locked
                && resolved.is_none_or(|resolved| outranks(resolved, &locked))
            {
                found.insert((peer.to_string(), locked));
            }
        }
        found
    }

    /// The highest version of `peer` in `range` that the lockfile has.
    pub(super) fn highest_locked(&self, peer: &str, range: &str) -> Option<String> {
        if self.is_freed(peer, true) {
            return None;
        }
        let locked = self.locked_peer(peer, range);
        let locked = locked.map(|locked| locked.version_in_key().into_owned());
        // A dedupe has no lockfile to reuse, only its versions.
        let preferred = self.resolver.preferred_versions.get(peer);
        let preferred = preferred.into_iter().flatten().filter(|keyed| {
            let version = plain_version(keyed);
            version_satisfies(version, range)
                && !self.project_peers.refuses(peer, keyed)
                && !is_vulnerable(peer, version, &self.resolver.vulnerable_ranges)
        });
        preferred.cloned().chain(locked).reduce(higher)
    }

    /// See [`VersionWeights::locked_providers`].
    pub(super) fn locked_providers(&self) -> LockedProviders {
        match &self.choice {
            Some(choice) => choice.weights.locked_providers,
            None if self.resolver.peer_hoisting == PeerHoisting::Pnpm10 => LockedProviders::Equal,
            None => LockedProviders::Last,
        }
    }

    /// Whether `version`, which the tree has, provides a peer before `locked`, the highest one
    /// that the lockfile has for it.
    pub(super) fn provides_before(&self, version: &str, locked: &str) -> bool {
        self.locked_providers() == LockedProviders::Last
            || !is_newer(plain_version(locked), plain_version(version))
    }

    /// Peer → the versions of its package that the lockfile has for it in the projects as they
    /// are now.
    fn recorded_versions(&self) -> BTreeMap<String, BTreeSet<String>> {
        let mut versions: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        let Some(recorded) = self.resolver.recorded_peers(self.existing) else {
            return versions;
        };
        for (project, deps) in &self.importers {
            let deps = deps.iter();
            let deps = deps.filter_map(|dep| Some((dep, self.resolved.get(&dep.dep_path)?)));
            let of_project = recorded.of_project(project, deps);
            for (peer, of_project) in (of_project.iter()).filter(|(it, _)| !self.is_freed(it, true))
            {
                let of_project = of_project.iter();
                let of_package = of_project.filter(|version| !recorded.is_aliased(peer, version));
                let of_peer = versions.entry(peer.to_string()).or_default();
                of_peer.extend(of_package.map(|version| version.to_string()));
            }
        }
        versions
    }

    /// Package name → the projects whose own dependency on it is new or got another version
    /// or specifier than the lockfile has for it, each with that version.
    fn moved_dependencies(&self) -> FxHashMap<String, Vec<(String, String)>> {
        let mut moved: FxHashMap<String, Vec<(String, String)>> = FxHashMap::default();
        let Some(existing) = self.existing else {
            return moved;
        };
        for (importer, deps) in &self.importers {
            let links = self.importer_member_links.get(importer);
            for dep in deps {
                if links.is_some_and(|links| links.contains_key(&dep.name)) {
                    continue;
                }
                let now = self.resolved.get(&dep.dep_path);
                let Some(now) = now.filter(|now| now.local_source.is_none()) else {
                    continue;
                };
                if kept_dependency(existing, importer, dep, now, true).is_none() {
                    let of_package = moved.entry(now.registry_name().to_string()).or_default();
                    of_package.push((importer.clone(), now.version.clone()));
                }
            }
        }
        moved
    }

    /// The versions of `package` that the project `importer` itself depends on.
    fn own_versions(&self, importer: &str, package: &str) -> Vec<String> {
        let own = self.importers.get(importer).into_iter().flatten();
        own.filter(|dep| self.installs(&dep.name, package))
            .filter_map(|dep| self.resolved.get(&dep.dep_path))
            .filter(|pkg| is_version_of(pkg, package))
            .map(|pkg| pkg.version.clone())
            .collect()
    }

    /// Whether `package` can be what is installed as `name`.
    fn installs(&self, name: &str, package: &str) -> bool {
        let aliases = |choice: &VersionChoice<'_>| {
            let aliases = choice.aliases.get(package);
            aliases.is_some_and(|aliases| aliases.contains(name))
        };
        name == package || self.choice.as_ref().is_some_and(aliases)
    }

    /// What a range that [`Self::weigh`] had no reason for took, if that is all there is of
    /// the package in the tree. Another version can be on the way to `task`.
    fn took_before(&self, task: &ResolveTask) -> Option<&String> {
        let choice = self.choice.as_ref()?;
        let package = (task.package(), task.range.clone());
        choice.unweighed.get(&package).filter(|_| !task.is_root)
    }

    /// The reasons to prefer a version for `task`, among those in `range` if that is known.
    fn reasons(&self, task: &ResolveTask, range: Option<&str>) -> Reasons {
        let mut reasons = Reasons::default();
        let Some(choice) = &self.choice else {
            return reasons;
        };
        let (weights, package) = (choice.weights, task.registry_name());
        let is_offered = |version: &str| {
            range.is_none_or(|range| version_satisfies(version, range))
                && !self.is_affected(task, version)
        };

        let is_only_peer = |projects: &Vec<String>| projects.contains(&task.importer);
        let is_only_peer = choice.peer_of.get(package).is_some_and(is_only_peer);
        let every_project =
            (weights.every_project || is_only_peer) && !self.resolver.lockfile_per_project;
        for (importer, specifier) in choice.declared.get(package).into_iter().flatten() {
            let is_same = Some(specifier.as_str()) == range;
            if !every_project && *importer != task.importer || is_same {
                continue;
            }
            let Some(kind) = kind_of(specifier) else {
                continue;
            };
            let matters = match kind {
                Kind::Version => is_offered(specifier),
                Kind::Range => range.is_none_or(|range| ranges_intersect(specifier, range)),
                Kind::Tag => true,
            };
            // Projects that agree count once.
            if matters {
                reasons.add(specifier, kind, weights.declared, false);
            }
        }

        let mut locked = BTreeSet::new();
        if !self.leaves_locked(task) {
            for pkg in self.locked_index.of_package(package) {
                if is_offered(&pkg.version) {
                    let from = is_from(&self.resolver.client, pkg, task.registry.as_deref());
                    locked.insert((pkg.version.as_str(), from));
                }
            }
        }
        // A dedupe has no lockfile to reuse, only its versions.
        let preferred = self.resolver.preferred_versions.get(package);
        let preferred = preferred.filter(|_| !self.is_freed(package, task.auto_peer));
        for keyed in preferred.into_iter().flatten() {
            let version = plain_version(keyed);
            if is_offered(version) {
                if !locked.iter().any(|(locked, _)| *locked == version) {
                    reasons.unchecked.insert(version.to_string());
                }
                locked.insert((version, task.version_of(keyed).is_some()));
            }
        }
        if let Some(recorded) = self.recorded_in_catalog(task)
            && locked.contains(&(recorded, true))
        {
            reasons.all.clear();
            reasons.add(recorded, Kind::Version, weights.locked, false);
            reasons.at_hand.insert(recorded.to_string());
            return reasons;
        }
        let mut last = None;
        for (version, from) in locked {
            if last.replace(version) != Some(version) {
                reasons.add(version, Kind::Version, weights.locked, weights.locked_adds);
            }
            if from {
                reasons.at_hand.insert(version.to_string());
            }
        }

        if reasons.all.is_empty() && range.is_some() && self.is_settled(task) {
            return reasons;
        }
        let mut chosen: Vec<(&str, u64)> = Vec::new();
        for (pkg, weight) in self.chosen(task, choice) {
            if is_offered(&pkg.version) {
                chosen.push((&pkg.version, weight));
                if is_from(&self.resolver.client, pkg, task.registry.as_deref()) {
                    reasons.at_hand.insert(pkg.version.clone());
                }
            }
        }
        if weights.chosen == ChosenVersions::HeaviestLevel {
            chosen.sort_by(|a, b| a.0.cmp(b.0).then(b.1.cmp(&a.1)));
            chosen.dedup_by_key(|(version, _)| *version);
        }
        let adds = weights.chosen != ChosenVersions::OnlyReason;
        for (version, weight) in chosen {
            reasons.add(version, Kind::Version, weight, adds);
        }
        reasons
    }

    /// The version that the lockfile records for the entry of a catalog that `task` goes by, if
    /// the project's pnpm looks at it.
    pub(super) fn recorded_in_catalog(&self, task: &ResolveTask) -> Option<&str> {
        let users = match &self.choice {
            Some(choice) => choice.weights.recorded_catalogs,
            // Nub's own projects.
            None if self.resolver.peer_hoisting.is_pnpm() => RecordedCatalogs::NewUsers,
            None => RecordedCatalogs::NoUser,
        };
        if users == RecordedCatalogs::NoUser || task.lockfile_override_specifier.is_some() {
            return None;
        }
        let declared = task.original_specifier.as_deref()?;
        let entry = self.resolver.resolve_catalog_spec(&task.name, declared);
        let (catalog, range) = entry.ok()??;
        let locked = self
            .existing
            .or(self.resolver.recorded_lockfile.as_deref())?;
        let recorded = locked.catalogs.get(&catalog)?.get(&task.name)?;
        let counts = match users {
            RecordedCatalogs::EveryUserInRange => task.real_name.is_none(),
            _ => recorded.specifier == range,
        };
        (counts && version_satisfies(&recorded.version, &task.range)).then_some(&recorded.version)
    }

    /// Whether `task` leaves `locked`, which its project has for it in the lockfile, for the
    /// version that is recorded for the entry of the catalog.
    pub(super) fn follows_catalog(&self, task: &ResolveTask, locked: &LockedPackage) -> bool {
        let choice = self.choice.as_ref();
        let users = choice.map(|it| it.weights.recorded_catalogs);
        let moves = matches!(
            users,
            Some(RecordedCatalogs::EveryUser | RecordedCatalogs::EveryUserInRange)
        );
        let recorded = self.recorded_in_catalog(task);
        moves && task.real_name.is_none() && recorded.is_some_and(|it| *it != locked.version)
    }

    /// Whether `task`'s range has been settled before, and on the only version of the tree
    /// that it admits. What is chosen on the way to it can't be another one then.
    fn is_settled(&self, task: &ResolveTask) -> bool {
        let (Some(choice), Some(before)) = (&self.choice, self.took_before(task)) else {
            return false;
        };
        let aliases = choice.aliases.get(task.registry_name());
        let names = aliases.into_iter().flatten().map(String::as_str);
        let mut settled = std::iter::once(task.registry_name())
            .chain(names)
            .filter_map(|name| self.resolved_versions.get(name))
            .flatten()
            .map(|keyed| plain_version(keyed));
        settled.all(|version| version == before || !version_satisfies(version, &task.range))
    }

    /// The versions of its package on the way to `task`, the project's own first.
    fn chosen<'s>(
        &'s self,
        task: &'s ResolveTask,
        choice: &'s VersionChoice<'_>,
    ) -> Vec<(&'s LockedPackage, u64)> {
        let package = task.registry_name();
        let mut chosen = Vec::new();
        // The project's own dependencies are resolved side by side.
        if !task.is_root {
            let own = self.importers.get(&task.importer).into_iter().flatten();
            let own = own
                .filter(|dep| self.installs(&dep.name, package))
                .filter_map(|dep| self.resolved.get(&dep.dep_path));
            chosen.extend(own.map(|pkg| (pkg, choice.weights.declared)));
        }
        let aliases = choice.aliases.get(package).into_iter().flatten();
        let names: Vec<&str> = std::iter::once(package)
            .chain(aliases.map(String::as_str))
            .collect();
        let mut below = task.parent.as_deref();
        let parent_of = |package: &str| choice.reached.get(package)?.parent.as_deref();
        while let Some(above) = below.and_then(parent_of) {
            let siblings = self.resolved.get(above).map(|above| &above.dependencies);
            let versions = names.iter().filter_map(|name| {
                let dep_path = dep_path_for(name, siblings?.get(*name)?);
                self.resolved.get(&dep_path)
            });
            chosen.extend(versions.map(|pkg| (pkg, choice.weights.on_path)));
            below = Some(above);
        }
        chosen.retain(|(pkg, _)| is_version_of(pkg, package));
        chosen
    }

    fn is_affected(&self, task: &ResolveTask, version: &str) -> bool {
        is_vulnerable(
            task.registry_name(),
            version,
            &self.resolver.vulnerable_ranges,
        )
    }

    /// Before when `version` has to be published for the pick that follows to take it.
    pub(super) fn cutoff_of(&self, task: &ResolveTask, version: &str) -> Option<&str> {
        let name = task.registry_name();
        let age = self.resolver.minimum_release_age.as_ref();
        let kept = self.resolver.kept_versions.get(name);
        let exempt = kept.is_some_and(|kept| kept.iter().any(|it| it == version))
            || age.is_some_and(|age| age.exempts(name, version, None));
        let cutoff = if exempt {
            &self.time_cutoff
        } else {
            &self.published_by
        };
        cutoff.as_deref()
    }
}

/// Whether `pkg` is `package`, and from a registry.
fn is_version_of(pkg: &LockedPackage, package: &str) -> bool {
    pkg.registry_name() == package && pkg.local_source.is_none()
}

pub(super) fn higher(a: String, b: String) -> String {
    let is_higher = is_newer(plain_version(&b), plain_version(&a));
    if is_higher { b } else { a }
}

/// Which version comes first among those of the same weight.
#[derive(Clone, Copy)]
struct Order {
    /// Just the lowest, for some resolution modes.
    lowest: bool,
    /// See [`VersionWeights::passes_deprecated`].
    passes_deprecated: bool,
}

/// The heaviest of `versions` with its weight. Among equals pnpm takes the one tagged
/// `latest`, one that isn't deprecated, and the highest.
fn heaviest<'v>(
    reasons: &Reasons,
    versions: impl Iterator<Item = &'v str>,
    packument: Option<&Packument>,
    order: Order,
) -> Option<(String, u64)> {
    let tagged = |tag: &str, version: &str| {
        let named = packument.and_then(|packument| packument.dist_tags.get(tag));
        named.is_some_and(|named| named == version)
    };
    let rank = |version: &str| {
        let meta = packument.and_then(|packument| packument.versions.get(version));
        let is_live = meta.is_none_or(|meta| meta.deprecated.is_none());
        let live = is_live || !order.passes_deprecated;
        let parsed = node_semver::Version::parse(version).ok();
        (live && tagged("latest", version), live, parsed)
    };
    let weighed = versions.map(|version| {
        let weight = reasons.weight(version, |tag| tagged(tag, version));
        (version, weight)
    });
    weighed
        .filter(|(_, weight)| *weight > 0)
        .max_by(|(a, weight_a), (b, weight_b)| {
            weight_a.cmp(weight_b).then_with(|| match order.lowest {
                true => rank(b).2.cmp(&rank(a).2),
                false => rank(a).cmp(&rank(b)),
            })
        })
        .map(|(version, weight)| (version.to_string(), weight))
}
