//! How pnpm chooses among the versions a range admits, release by release.

use crate::EngineContext;

/// What pnpm's reasons to prefer a version weigh. A range takes the heaviest version it
/// admits, and the highest one where no reason applies.
///
/// Only what is on the way to a dependency counts as chosen: what its project depends on
/// and got, and what the siblings of each package above it got. A version that was
/// settled elsewhere in the tree is no reason.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VersionWeights {
    /// A specifier in a manifest, and the version that a project's own dependency got.
    pub declared: u64,
    /// A version the lockfile holds.
    pub locked: u64,
    /// The version that a sibling of a package above got.
    pub on_path: u64,
    /// Whether `locked` counts for a version that a manifest names exactly, too.
    pub locked_adds: bool,
    /// How much the versions chosen in this resolve count for.
    pub chosen: ChosenVersions,
    /// Whether the manifests of the other projects count. They always do for what a project
    /// has as a peer alone.
    pub every_project: bool,
    /// Whether a `catalog:` specifier counts as what it stands for. It says nothing otherwise.
    pub catalogs: bool,
    /// Who goes by the version that the lockfile records for the entry of a catalog.
    pub recorded_catalogs: RecordedCatalogs,
    /// Whether a deprecated version comes after one of the same weight that isn't.
    pub passes_deprecated: bool,
    /// Whether a dependency that stays locked is settled anew once a project got another
    /// version of the same package.
    pub weighs_locked: bool,
    /// To which higher versions it goes up, if it admits them.
    pub raises_locked: RaisesLocked,
    /// Whether a locked package keeps its dependencies where the lockfile didn't have it.
    /// They are settled anew otherwise.
    pub keeps_moved: bool,
    /// Whether a package keeps the dependencies of the version it replaces.
    pub keeps_replaced: bool,
    /// Whether a project's own dependency stays where the lockfile has it under another
    /// specifier, as long as that admits the version.
    pub keeps_respecified: bool,
    /// What loses its locked version along with an override that gave it everywhere.
    pub frees_overridden: FreesOverridden,
    /// Which locked packages keep all that is below them, whatever else leads there.
    pub whole_subtrees: WholeSubtrees,
    /// Whether an optional peer keeps the version that the lockfile has for it in the same
    /// project, instead of a higher one.
    pub keeps_peers: KeepsPeers,
    /// What keeps providing the peer of a package that stays where the lockfile has it, as
    /// long as something else brings it into the tree. Nothing on the package's path provides
    /// that peer, and what is hoisted for the others that miss it does otherwise.
    pub kept_providers: KeptProviders,
    /// Whether a required peer that the workspace root asks for in a range keeps the version
    /// that the lockfile has for it in the project, if all packages have the same one there.
    pub keeps_root_peers: bool,
    /// What a version that the lockfile has is to a required peer that keeps none.
    pub locked_providers: LockedProviders,
    /// Whether a missing required peer goes by the packages, too, that have it as an optional
    /// one.
    pub narrows_peers: NarrowsPeers,
    /// Whether all packages of a project take the version that is picked for a missing required
    /// peer, those included that the lockfile has another one for.
    pub aligns_locked_peers: bool,
    /// Whether a project that misses a required peer gets the version that the lockfile has
    /// for it there before the highest one that the lockfile has.
    pub recalls_peers: bool,
    /// Which of a project's dependencies tell what versions those are.
    pub peers_from: PeersFrom,
    /// What a version that only the lockfile still has is to an optional peer.
    pub locked_peers: LockedPeers,
    /// Whether pnpm looks once more for what a package asks for that is hoisted for an optional
    /// peer, by the range of that package alone. pnpm 12 minds those of the others as well.
    pub hoisted_ask_alone: bool,
    /// The missing peers that this is about where `auto-install-peers` is off.
    pub peers_without_install: PeersWithoutInstall,
    /// Whether a version that weighs the most gives way to a higher one of the project's
    /// own dependency.
    pub own_outranks: bool,
    /// Whether one project's tree is resolved after another. All of them take turns
    /// otherwise, level by level.
    pub one_project_at_a_time: bool,
}

/// The projects that take the version that the lockfile records for a catalog's entry, before
/// any other.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecordedCatalogs {
    NoUser,
    /// Those that didn't use the entry before.
    NewUsers,
    /// Also one that the lockfile has at another version, unless the entry is an alias.
    EveryUser,
    /// The same, also once the entry has another range that admits the version. What is
    /// recorded for an alias counts for nobody.
    EveryUserInRange,
}

/// See [`VersionWeights::peers_without_install`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PeersWithoutInstall {
    None,
    Optional,
    /// Required ones as well.
    All,
}

/// How a version that was chosen for several reasons weighs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChosenVersions {
    /// As the first reason alone, a manifest's or the lockfile's included.
    OnlyReason,
    /// Every level of the path adds its weight.
    EachLevel,
    /// The heaviest level adds its weight.
    HeaviestLevel,
}

/// The versions that a dependency goes up to although the lockfile holds it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RaisesLocked {
    Never,
    /// One that the lockfile doesn't have, if a manifest names it or the project got it.
    New,
    /// What the project itself depends on. Where it doesn't, one that a manifest names and
    /// the lockfile doesn't have.
    Own,
    /// What the project itself depends on, but not in a package that is taken
    /// [whole](WholeSubtrees), or below one.
    UnlessBelowWhole,
    /// The same, also below a package that is taken whole if the package itself isn't: a
    /// project changed one of its dependencies. Where the project has none, what the
    /// dependency of another project changed to.
    UnlessWhole,
}

/// See [`VersionWeights::frees_overridden`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FreesOverridden {
    Nothing,
    Dependencies,
    AlsoPeers,
}

/// The locked packages that are taken from the lockfile together with what is below them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WholeSubtrees {
    Never,
    /// All that come from a registry.
    Any,
    /// Those among them without a peer dependency anywhere below.
    WithoutPeers,
}

/// Whether an optional peer that nothing on its path provides stays at the version that the
/// lockfile has for it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeepsPeers {
    Never,
    /// As long as something else brings that version into the tree.
    InTree,
    Always,
}

/// See [`VersionWeights::kept_providers`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeptProviders {
    None,
    /// A package without dependencies and peers.
    Leaves,
    Any,
}

/// The dependencies of a project whose peers in the lockfile are those of the project.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PeersFrom {
    /// All that it has there.
    Lockfile,
    /// Those that are still the same package.
    SamePackage,
    /// Those that are still asked for in the same way, too.
    SameSpecifier,
}

/// Whether a required peer that nothing on its path provides takes a version that the
/// lockfile has.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LockedProviders {
    /// It counts like those of the tree. The highest one wins.
    Equal,
    /// Only where the tree has none in range.
    Last,
}

/// Whether a required peer that a project misses has to be in the range of the packages, too,
/// that have it as an optional one there, if one range is left then.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NarrowsPeers {
    Never,
    /// Unless the tree or the lockfile has a version for those that need it.
    UnlessThere,
    Always,
}

/// Whether an optional peer that nothing on its path provides takes a version that the
/// lockfile has and the tree doesn't.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LockedPeers {
    /// It counts like those of the tree. The highest one wins.
    Equal,
    /// Only where no version of the tree is in range.
    Last,
    /// Never, unless a project of the workspace has that version and another one links it.
    Dropped,
}

/// What the project's pnpm can do for a changed project without a resolve: rewrite the
/// lockfile, and go on with it if it passes for current. Nothing else moves then.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LockfileEdits {
    /// Under `--force` too.
    pub forced: bool,
    /// It resolves for a new dependency that some package has as a peer.
    pub minds_peer_names: bool,
    /// It resolves where a package with a peer comes or goes, at any depth.
    pub minds_peers_below: bool,
    /// A dependency that has peers bound to it can get another range that its version fits.
    /// Otherwise it resolves for a package that the lockfile has in such a form at all.
    pub respecifies_bound: bool,
    /// The range of a catalog can change in the same run as a project.
    pub catalogs_beside_projects: bool,
    /// A new project without dependencies can come with any other change. Otherwise pnpm
    /// resolves for that one. Alone the project is no change to it, and Nub lists it.
    pub lists_bare_projects: bool,
    /// An override can reach a project's own dependencies.
    pub takes_overridden: bool,
}

impl EngineContext {
    /// The weights an install goes by, or `None` where the project isn't pnpm's.
    pub fn install_weights(&self) -> Option<VersionWeights> {
        self.weighs_versions.then(|| self.version_weights(false))
    }

    /// The weights of the project's pnpm, of the newest one where it declares none.
    /// `dedupe` has its own in some releases.
    pub fn version_weights(&self, dedupe: bool) -> VersionWeights {
        let is_11 = self.pnpm_reaches((11, 0, 0));
        let is_12 = self.pnpm_reaches((12, 0, 0));
        // The project outweighs the path since then, and the path the lockfile.
        let current = self.pnpm_has_change((28, 7), (15, 0));
        let adds = self.pnpm_has_change((28, 0), (7, 0));
        let dedupe_frees = dedupe && !is_12 && self.pnpm_reaches((11, 27, 1));
        let forgets_catalogs = self.pnpm_reaches((10, 14, 0)) && !self.pnpm_reaches((11, 18, 0));
        VersionWeights {
            declared: if current { 1_000_000 } else { 1000 },
            locked: if current || !is_11 || dedupe_frees {
                1
            } else {
                1_000_000
            },
            on_path: if current { 1000 } else { 1 },
            locked_adds: is_11,
            chosen: match adds {
                true if is_12 => ChosenVersions::HeaviestLevel,
                true => ChosenVersions::EachLevel,
                false => ChosenVersions::OnlyReason,
            },
            every_project: dedupe || !is_12 || !self.pnpm_reaches((12, 16, 0)),
            catalogs: adds,
            recorded_catalogs: match is_12 {
                true if !dedupe && self.pnpm_reaches((12, 29, 0)) => {
                    RecordedCatalogs::EveryUserInRange
                }
                false if !dedupe && self.pnpm_reaches((11, 22, 0)) => RecordedCatalogs::EveryUser,
                false if !(dedupe && forgets_catalogs) => RecordedCatalogs::NewUsers,
                _ => RecordedCatalogs::NoUser,
            },
            passes_deprecated: self.pnpm_passes_deprecated(),
            weighs_locked: !is_12,
            raises_locked: match is_12 {
                true if current => RaisesLocked::UnlessWhole,
                true => RaisesLocked::UnlessBelowWhole,
                false if adds => RaisesLocked::Own,
                false if self.pnpm_reaches((11, 8, 0)) => RaisesLocked::New,
                false => RaisesLocked::Never,
            },
            keeps_moved: !is_12 && adds,
            keeps_replaced: !is_12,
            keeps_respecified: is_12,
            frees_overridden: match adds {
                false => FreesOverridden::Nothing,
                true if is_12 => FreesOverridden::AlsoPeers,
                true => FreesOverridden::Dependencies,
            },
            whole_subtrees: match is_12 {
                true if self.pnpm_reaches((12, 16, 1)) => WholeSubtrees::WithoutPeers,
                true => WholeSubtrees::Any,
                false => WholeSubtrees::Never,
            },
            keeps_peers: match is_12 {
                true if !self.pnpm_reaches((12, 9, 0)) => KeepsPeers::Always,
                true => KeepsPeers::InTree,
                false if !dedupe && self.pnpm_reaches((11, 28, 7)) => KeepsPeers::InTree,
                false => KeepsPeers::Never,
            },
            kept_providers: if dedupe || !self.pnpm_has_change((5, 2), (21, 0)) {
                KeptProviders::None
            } else if self.pnpm_has_change((28, 12), (21, 0)) {
                KeptProviders::Leaves
            } else {
                KeptProviders::Any
            },
            keeps_root_peers: !dedupe && is_12 && self.pnpm_reaches((12, 30, 0)),
            locked_providers: match self.pnpm_has_change((28, 5), (10, 0)) {
                true => LockedProviders::Last,
                false => LockedProviders::Equal,
            },
            narrows_peers: match is_12 {
                true => NarrowsPeers::Never,
                false if self.pnpm_reaches((11, 14, 0)) => NarrowsPeers::Always,
                false => NarrowsPeers::UnlessThere,
            },
            aligns_locked_peers: self.pnpm_reaches((11, 14, 0)),
            recalls_peers: self.pnpm_has_change((28, 12), (21, 0)) && (is_12 || !dedupe),
            peers_from: match is_12 {
                true if !self.pnpm_reaches((12, 21, 0)) => PeersFrom::Lockfile,
                true if !dedupe => PeersFrom::SamePackage,
                _ => PeersFrom::SameSpecifier,
            },
            locked_peers: self.locked_peers(),
            hoisted_ask_alone: !is_12 && self.pnpm_reaches((9, 7, 0)),
            peers_without_install: match is_12 {
                true if self.pnpm_reaches((12, 21, 0)) => PeersWithoutInstall::Optional,
                true => PeersWithoutInstall::All,
                false => PeersWithoutInstall::None,
            },
            own_outranks: dedupe && is_12 && !self.pnpm_reaches((12, 7, 0)),
            one_project_at_a_time: is_12,
        }
    }

    /// `None` where every change of a project takes a resolve. pnpm 11.18 to 11.21 had parts
    /// of it.
    pub fn lockfile_edits(&self) -> Option<LockfileEdits> {
        let is_12 = self.pnpm_reaches((12, 0, 0));
        let edits = self.weighs_versions && self.pnpm_reaches((11, 22, 0));
        edits.then(|| LockfileEdits {
            forced: is_12,
            minds_peer_names: self.pnpm_has_change((28, 7), (15, 0)),
            minds_peers_below: self.pnpm_has_change((28, 12), (20, 0)),
            respecifies_bound: is_12,
            catalogs_beside_projects: !is_12,
            lists_bare_projects: self.pnpm_has_change((22, 0), (23, 0)),
            takes_overridden: self.pnpm_has_change((22, 0), (27, 0)),
        })
    }

    fn locked_peers(&self) -> LockedPeers {
        let is_11 = self.pnpm_reaches((11, 0, 0));
        if is_11 && !self.pnpm_reaches((11, 5, 1)) || self.pnpm_reaches((12, 25, 0)) {
            LockedPeers::Dropped
        } else if self.pnpm_has_change((28, 7), (9, 0)) {
            LockedPeers::Last
        } else {
            LockedPeers::Equal
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// (declared, locked, on the path), (locked adds, how chosen ones count, every project),
    /// (a locked dependency is weighed anew, what it goes up to).
    #[test]
    fn the_weights_follow_the_releases_of_pnpm() {
        use ChosenVersions::{EachLevel, HeaviestLevel, OnlyReason};
        use RaisesLocked::{Never, New, Own, UnlessBelowWhole, UnlessWhole};
        const MILLION: u64 = 1_000_000;
        for (pnpm, weights, counts, locked) in [
            (
                "9.15.9",
                (1000, 1, 1),
                (false, OnlyReason, true),
                (true, Never),
            ),
            (
                "10.34.10",
                (1000, 1, 1),
                (false, OnlyReason, true),
                (true, Never),
            ),
            (
                "11.0.0",
                (1000, MILLION, 1),
                (true, OnlyReason, true),
                (true, Never),
            ),
            (
                "11.8.0",
                (1000, MILLION, 1),
                (true, OnlyReason, true),
                (true, New),
            ),
            (
                "11.28.0",
                (1000, MILLION, 1),
                (true, EachLevel, true),
                (true, Own),
            ),
            (
                "11.28.7",
                (MILLION, 1, 1000),
                (true, EachLevel, true),
                (true, Own),
            ),
            (
                "12.0.0",
                (1000, MILLION, 1),
                (true, OnlyReason, true),
                (false, UnlessBelowWhole),
            ),
            (
                "12.7.0",
                (1000, MILLION, 1),
                (true, HeaviestLevel, true),
                (false, UnlessBelowWhole),
            ),
            (
                "12.15.0",
                (MILLION, 1, 1000),
                (true, HeaviestLevel, true),
                (false, UnlessWhole),
            ),
            (
                "12.16.0",
                (MILLION, 1, 1000),
                (true, HeaviestLevel, false),
                (false, UnlessWhole),
            ),
            (
                "^12.0.0",
                (MILLION, 1, 1000),
                (true, HeaviestLevel, false),
                (false, UnlessWhole),
            ),
            (
                "",
                (MILLION, 1, 1000),
                (true, HeaviestLevel, false),
                (false, UnlessWhole),
            ),
        ] {
            let context = EngineContext {
                declared_pnpm: aube_semver::Range::parse(pnpm).filter(|_| !pnpm.is_empty()),
                ..EngineContext::default()
            };
            let it = context.version_weights(false);
            assert_eq!((it.declared, it.locked, it.on_path), weights, "{pnpm}");
            assert_eq!(
                (it.locked_adds, it.chosen, it.every_project),
                counts,
                "{pnpm}"
            );
            assert_eq!((it.weighs_locked, it.raises_locked), locked, "{pnpm}");
            let dedupe = context.version_weights(true);
            assert!(dedupe.every_project, "{pnpm}");
        }
    }

    /// (the dependencies of a moved, of a replaced package stay, a project's own under a new
    /// specifier), what goes with its override, what stays with all that is below it.
    #[test]
    fn the_lockfile_holds_what_it_does_in_each_release_of_pnpm() {
        use FreesOverridden::{AlsoPeers, Dependencies, Nothing};
        use WholeSubtrees::{Any, Never, WithoutPeers};
        for (pnpm, keeps, frees, whole) in [
            ("10.34.10", (false, true, false), Nothing, Never),
            ("11.27.1", (false, true, false), Nothing, Never),
            ("11.28.0", (true, true, false), Dependencies, Never),
            ("12.0.0", (false, false, true), Nothing, Any),
            ("12.7.0", (false, false, true), AlsoPeers, Any),
            ("12.16.0", (false, false, true), AlsoPeers, Any),
            ("12.16.1", (false, false, true), AlsoPeers, WithoutPeers),
        ] {
            let context = EngineContext {
                declared_pnpm: aube_semver::Range::parse(pnpm),
                ..EngineContext::default()
            };
            let it = context.version_weights(false);
            let stays = (it.keeps_moved, it.keeps_replaced, it.keeps_respecified);
            assert_eq!(stays, keeps, "{pnpm}");
            assert_eq!(it.frees_overridden, frees, "{pnpm}");
            assert_eq!(it.whole_subtrees, whole, "{pnpm}");
        }
    }

    /// Whether an optional peer stays in an install and in a dedupe, whose peers count for a
    /// project in each, what a version that only the lockfile has is to it, and to which
    /// peers without `auto-install-peers`.
    #[test]
    fn optional_peers_stay_as_they_do_in_each_release_of_pnpm() {
        use KeepsPeers::{Always, InTree, Never};
        use LockedPeers::{Dropped, Equal, Last};
        use PeersFrom::{Lockfile, SamePackage, SameSpecifier};
        let specifier = (SameSpecifier, SameSpecifier);
        let lockfile = (Lockfile, Lockfile);
        let (none, optional, all) = (
            PeersWithoutInstall::None,
            PeersWithoutInstall::Optional,
            PeersWithoutInstall::All,
        );
        for (pnpm, keeps_peers, peers_from, locked, missed) in [
            ("10.34.10", (Never, Never), specifier, Equal, none),
            ("11.5.0", (Never, Never), specifier, Dropped, none),
            ("11.5.1", (Never, Never), specifier, Equal, none),
            ("11.28.6", (Never, Never), specifier, Equal, none),
            ("11.28.7", (InTree, Never), specifier, Last, none),
            ("12.0.0", (Always, Always), lockfile, Equal, all),
            ("12.9.0", (InTree, InTree), lockfile, Last, all),
            (
                "12.21.0",
                (InTree, InTree),
                (SamePackage, SameSpecifier),
                Last,
                optional,
            ),
            (
                "12.25.0",
                (InTree, InTree),
                (SamePackage, SameSpecifier),
                Dropped,
                optional,
            ),
        ] {
            let context = EngineContext {
                declared_pnpm: aube_semver::Range::parse(pnpm),
                ..EngineContext::default()
            };
            let it = context.version_weights(false);
            let dedupe = context.version_weights(true);
            assert_eq!((it.keeps_peers, dedupe.keeps_peers), keeps_peers, "{pnpm}");
            assert_eq!((it.peers_from, dedupe.peers_from), peers_from, "{pnpm}");
            assert_eq!(it.locked_peers, locked, "{pnpm}");
            assert_eq!(it.peers_without_install, missed, "{pnpm}");
        }
    }

    /// What keeps providing a required peer, whether one that the root asks for stays, and
    /// what a version of the lockfile is to the others.
    #[test]
    fn required_peers_stay_as_they_do_in_each_release_of_pnpm() {
        use KeptProviders::{Any, Leaves, None};
        use LockedProviders::{Equal, Last};
        for (pnpm, kept, of_root, locked) in [
            ("10.34.10", None, false, Equal),
            ("11.5.1", None, false, Equal),
            ("11.5.2", Any, false, Equal),
            ("11.28.4", Any, false, Equal),
            ("11.28.5", Any, false, Last),
            ("11.28.12", Leaves, false, Last),
            ("12.9.0", None, false, Equal),
            ("12.10.0", None, false, Last),
            ("12.21.0", Leaves, false, Last),
            ("12.29.0", Leaves, false, Last),
            ("12.30.0", Leaves, true, Last),
        ] {
            let context = EngineContext {
                declared_pnpm: aube_semver::Range::parse(pnpm),
                ..EngineContext::default()
            };
            let it = context.version_weights(false);
            let dedupe = context.version_weights(true);
            assert_eq!(
                (it.kept_providers, dedupe.kept_providers),
                (kept, None),
                "{pnpm}"
            );
            let keeps_root_peers = (it.keeps_root_peers, dedupe.keeps_root_peers);
            assert_eq!(keeps_root_peers, (of_root, false), "{pnpm}");
            let providers = (it.locked_providers, dedupe.locked_providers);
            assert_eq!(providers, (locked, locked), "{pnpm}");
        }
    }

    #[test]
    fn a_project_gets_its_own_locked_peer_from_pnpm_11_28_12_and_12_21_on() {
        for (pnpm, install, dedupe) in [
            ("10.34.10", false, false),
            ("11.28.11", false, false),
            ("11.28.12", true, false),
            ("12.20.0", false, false),
            ("12.21.0", true, true),
        ] {
            let context = EngineContext {
                declared_pnpm: aube_semver::Range::parse(pnpm),
                ..EngineContext::default()
            };
            let recalls = |dedupe| context.version_weights(dedupe).recalls_peers;
            assert_eq!((recalls(false), recalls(true)), (install, dedupe), "{pnpm}");
        }
    }

    #[test]
    fn optional_peers_narrow_a_required_one_up_to_pnpm_11() {
        use NarrowsPeers::{Always, Never, UnlessThere};
        for (pnpm, narrows) in [
            ("9.15.0", UnlessThere),
            ("11.13.0", UnlessThere),
            ("11.14.0", Always),
            ("11.29.1", Always),
            ("12.0.0", Never),
        ] {
            let context = EngineContext {
                declared_pnpm: aube_semver::Range::parse(pnpm),
                ..EngineContext::default()
            };
            for dedupe in [false, true] {
                let weights = context.version_weights(dedupe);
                assert_eq!(weights.narrows_peers, narrows, "{pnpm}, dedupe: {dedupe}");
                assert_eq!(
                    weights.aligns_locked_peers,
                    narrows != UnlessThere,
                    "{pnpm}"
                );
            }
        }
        let newest = EngineContext::default().version_weights(false);
        assert_eq!(newest.narrows_peers, Never);
    }

    /// (minds a peer's name, minds peers below), (respecifies bound ones, lists bare projects,
    /// takes overridden dependencies), and `None` for a release that resolves.
    #[test]
    fn the_lockfile_is_edited_from_pnpm_11_22_on() {
        for (pnpm, expected) in [
            ("10.34.10", None),
            ("11.21.0", None),
            ("11.22.0", Some(((false, false), (false, true, true)))),
            ("11.28.7", Some(((true, false), (false, true, true)))),
            ("11.28.12", Some(((true, true), (false, true, true)))),
            ("12.0.0", Some(((false, false), (true, false, false)))),
            ("12.15.0", Some(((true, false), (true, false, false)))),
            ("12.20.0", Some(((true, true), (true, false, false)))),
            ("12.23.0", Some(((true, true), (true, true, false)))),
            ("12.27.0", Some(((true, true), (true, true, true)))),
        ] {
            let context = EngineContext {
                declared_pnpm: aube_semver::Range::parse(pnpm),
                weighs_versions: true,
                ..EngineContext::default()
            };
            let edits = context.lockfile_edits();
            let minds = |it: LockfileEdits| {
                assert_eq!(it.forced, it.respecifies_bound, "{pnpm}");
                assert_eq!(it.catalogs_beside_projects, !it.forced, "{pnpm}");
                (
                    (it.minds_peer_names, it.minds_peers_below),
                    (
                        it.respecifies_bound,
                        it.lists_bare_projects,
                        it.takes_overridden,
                    ),
                )
            };
            assert_eq!(edits.map(minds), expected, "{pnpm}");
            let own = EngineContext {
                weighs_versions: false,
                ..context
            };
            assert_eq!(own.lockfile_edits(), None, "{pnpm}");
        }
    }

    #[test]
    fn a_dedupe_frees_the_locked_versions_from_pnpm_11_27_1_and_12_15_on() {
        for (pnpm, locked) in [
            ("10.34.10", 1),
            ("11.27.0", 1_000_000),
            ("11.27.1", 1),
            ("11.29.1", 1),
            ("12.14.0", 1_000_000),
            ("12.15.0", 1),
        ] {
            let context = EngineContext {
                declared_pnpm: aube_semver::Range::parse(pnpm),
                ..EngineContext::default()
            };
            assert_eq!(context.version_weights(true).locked, locked, "{pnpm}");
        }
    }
}
