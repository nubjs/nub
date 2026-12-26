//! Optional dependencies that an install goes without though the lockfile could have them.

use crate::Error;
use crate::platform::{DeclaredBy, LeftOut, leave_out_what_needs};
use aube_lockfile::{LockedPackage, LockfileGraph, LockfileKind};
use std::collections::BTreeMap;

/// What a resolve does where the request for an optional dependency fails, or the registry
/// doesn't have one that is locked. A private registry says that to whoever isn't logged in.
/// One that nobody has had is no such case.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnfetchedOptionals {
    /// It goes without the package and says nothing. For a result that no lockfile is
    /// written from, or that only adds to one which lacked the package before.
    Ignored,
    /// It goes without the package and says so, or stops where the package manager whose
    /// lockfile gets written does. `None` if none is written.
    Reported(Option<LockfileKind>),
}

impl Default for UnfetchedOptionals {
    fn default() -> Self {
        Self::Reported(None)
    }
}

impl UnfetchedOptionals {
    /// Whether it stops at one that a project or a local package declares (`is_own`), or that
    /// the lockfile has a version of (`is_locked`).
    pub(crate) fn stops(self, is_own: bool, is_locked: bool) -> bool {
        matches!(
            self,
            Self::Reported(Some(LockfileKind::Pnpm | LockfileKind::Aube))
        ) && aube_util::engine_context().stops_without_optional(is_own, is_locked)
    }

    /// Whether it also goes without one that requires a package which can't be had. Bun stops.
    pub(crate) fn lacks_what_needs_missing(self) -> bool {
        !matches!(self, Self::Reported(Some(LockfileKind::Bun)))
            && aube_util::engine_context().lacks_what_needs_missing()
    }

    /// Whether the next install adds something of `unfetched` to the lockfile.
    pub(crate) fn adds_later(self, unfetched: &AllUnfetched) -> bool {
        match self {
            Self::Ignored => unfetched
                .values()
                .flat_map(BTreeMap::values)
                .any(|left_out| left_out.is_unanswered),
            Self::Reported(kind) => unfetched.keys().any(|gap| is_shown(kind, gap)),
        }
    }
}

/// What a resolve went without, each as `name@range` or `name@version`.
pub(crate) type AllUnfetched = BTreeMap<Gap, BTreeMap<String, Unfetched>>;

/// Where optional dependencies are missing for one reason.
#[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct Gap {
    /// The package that declares them, or `None` for a project.
    pub package: Option<String>,
    /// What they require and don't get, as `name@range`, unless they can't be had themselves.
    pub requires: Option<String>,
}

impl Gap {
    /// Where `left_out`, declared `by` one of `packages` or a project, is missing.
    pub(crate) fn of(
        by: &DeclaredBy,
        packages: &BTreeMap<String, LockedPackage>,
        requires: Option<String>,
    ) -> Self {
        let package = match by {
            DeclaredBy::Project(_) => None,
            DeclaredBy::Package(key) => packages.get(key).map(LockedPackage::spec_key),
        };
        Self { package, requires }
    }
}

/// Why a package wasn't fetched.
#[derive(Debug, Clone)]
pub struct Unfetched {
    /// The error of the request.
    why: String,
    /// Whether the registry didn't say if it has the package.
    is_unanswered: bool,
}

impl From<&aube_registry::Error> for Unfetched {
    fn from(error: &aube_registry::Error) -> Self {
        Self {
            why: error.to_string(),
            is_unanswered: !error.is_not_found(),
        }
    }
}

impl Unfetched {
    /// For a version that the registry's metadata doesn't have any more.
    pub fn unpublished(why: String) -> Self {
        Self {
            why,
            is_unanswered: false,
        }
    }

    pub(crate) fn of(error: &Error) -> Self {
        let why = match error {
            Error::Registry(_, why) | Error::Unpublished(_, why) => why.clone(),
            _ => error.to_string(),
        };
        let is_unanswered = matches!(error, Error::Registry(..));
        Self { why, is_unanswered }
    }
}

/// Whether a lockfile of this `kind` shows the `gap`, so that the next install fills it.
fn is_shown(kind: Option<LockfileKind>, gap: &Gap) -> bool {
    match kind {
        // An entry lists what its package declares, whether it's there or not.
        Some(LockfileKind::Npm | LockfileKind::NpmShrinkwrap) => true,
        // Bun takes a lockfile without an optional package of a project too.
        Some(LockfileKind::Bun) | None => false,
        Some(_) => gap.package.is_none(),
    }
}

/// What adds a package later that was left out.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AddedLater {
    /// The next install.
    ByInstall,
    /// The same command, since no lockfile is written.
    ByCommand,
    /// The same command with the lockfile from before, since the new one doesn't show that it
    /// lacks something.
    ByRestoring,
}

impl AddedLater {
    /// For a lockfile of this `kind` that gets written with the `gap`.
    pub(crate) fn to(kind: Option<LockfileKind>, gap: &Gap) -> Self {
        match kind {
            None => Self::ByCommand,
            Some(_) if is_shown(kind, gap) => Self::ByInstall,
            Some(_) => Self::ByRestoring,
        }
    }
}

/// Leaves `missing` out of `graph`, by their keys, with every optional dependency that needs
/// one of them, and names those. `why` tells what each request came to.
///
/// Gives back the one without which the graph can't be installed.
pub fn leave_out_unfetched<'a>(
    graph: &mut LockfileGraph,
    missing: Vec<String>,
    why: impl Fn(&str) -> &'a Unfetched,
    later: AddedLater,
) -> Result<(), String> {
    let spec_of = |key: &String| (key.clone(), graph.packages[key].spec_key());
    let specs: BTreeMap<String, String> = missing.iter().map(spec_of).collect();
    let mut unfetched = AllUnfetched::new();
    for left_out in leave_out_what_needs(graph, missing, |_| false)? {
        let LeftOut {
            by,
            package,
            missing,
            ..
        } = left_out;
        let requires = Some(&specs[&missing]).filter(|missing| **missing != package);
        let gap = Gap::of(&by, &graph.packages, requires.cloned());
        let of_gap = unfetched.entry(gap).or_default();
        of_gap.insert(package, why(&missing).clone());
    }
    warn(&unfetched, |_| later);
    Ok(())
}

/// Names what is `unfetched`, and what adds each `later`.
pub(crate) fn warn(unfetched: &AllUnfetched, later: impl Fn(&Gap) -> AddedLater) {
    for (gap, missing) in unfetched {
        let Some((wanted, Unfetched { why, is_unanswered })) = missing.first_key_value() else {
            continue;
        };
        let of = match &gap.package {
            Some(package) => format!(" of {package}"),
            None => String::new(),
        };
        let (left_out, they, them, requires) = match missing.len() {
            1 => (
                format!("{wanted}, an optional dependency{of}, was"),
                "it",
                "it",
                "requires",
            ),
            count => (
                format!("{count} optional dependencies{of}, such as {wanted}, were"),
                "they",
                "them",
                "require",
            ),
        };
        let (what, unfetched) = match &gap.requires {
            Some(required) => (format!("{required}, which {they} {requires},"), &**required),
            None => (they.to_string(), them),
        };
        let install = aube_util::cmd("install");
        let once = match is_unanswered {
            true => "once the registry answers".to_string(),
            false => format!("once the registry has {unfetched}"),
        };
        let then = match later(gap) {
            AddedLater::ByInstall => format!("`{install}` adds {them} {once}"),
            AddedLater::ByCommand => format!("Run the command again {once}"),
            AddedLater::ByRestoring => format!(
                "`{install}` won't add {them} to this lockfile. Put it back as it was and run \
                 the command again {once}"
            ),
        };
        tracing::warn!(
            code = aube_codes::warnings::WARN_AUBE_OPTIONAL_NOT_FETCHED,
            "{left_out} left out because {what} could not be fetched: {why}. {then}"
        );
    }
}
