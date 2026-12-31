//! Optional packages whose archives an install goes without.

use aube_lockfile::{LockedPackage, LockfileGraph, LockfileKind, resolve_dep_edge};
use aube_resolver::platform::optional_only_packages;
use aube_resolver::{AddedLater, Unfetched, leave_out_unfetched};
use miette::{MietteDiagnostic, miette};
use std::collections::BTreeMap;
use std::sync::Arc;

/// A package that wasn't fetched. A wrong archive is another error, since an install stops at
/// that, also for an optional package.
#[derive(Debug, miette::Diagnostic)]
#[diagnostic(forward(report))]
pub(super) struct FetchFailure {
    report: MietteDiagnostic,
    unfetched: Unfetched,
}

impl FetchFailure {
    pub(super) fn report(report: MietteDiagnostic, unfetched: Unfetched) -> miette::Report {
        Self { report, unfetched }.into()
    }
}

impl std::fmt::Display for FetchFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.report)
    }
}

impl std::error::Error for FetchFailure {}

/// The archives that an install didn't get and goes without. By default it goes without none.
#[derive(Default)]
pub(super) struct UnfetchedArchives {
    /// What the install links, or nothing if it needs every archive.
    graph: Arc<LockfileGraph>,
    is_bun: bool,
    resolves: bool,
    /// By [`LockedPackage::archive_key`].
    failed: BTreeMap<String, Unfetched>,
}

impl UnfetchedArchives {
    /// For an install that links `graph`, under the rules of the package manager whose lockfile
    /// is of this `kind`. `resolves` says that the lockfile isn't taken as it is.
    pub(super) fn of(graph: Arc<LockfileGraph>, kind: LockfileKind, resolves: bool) -> Self {
        let stops = match kind {
            LockfileKind::Yarn | LockfileKind::YarnBerry => true,
            LockfileKind::Pnpm | LockfileKind::Aube => {
                resolves && !aube_util::engine_context().resolves_without_archives()
            }
            LockfileKind::Npm | LockfileKind::NpmShrinkwrap | LockfileKind::Bun => false,
        };
        if stops {
            return Self::default();
        }
        Self {
            graph,
            is_bun: kind == LockfileKind::Bun,
            resolves,
            failed: BTreeMap::new(),
        }
    }

    /// Goes without the archive `key`, whose fetch came to `error`, or gives that back if the
    /// install can't.
    pub(super) fn go_without(&mut self, key: &str, error: miette::Report) -> miette::Result<()> {
        if !self.can_lack(key) {
            return Err(error);
        }
        let failure = error.downcast::<FetchFailure>()?;
        self.failed.insert(key.to_owned(), failure.unfetched);
        Ok(())
    }

    pub(super) fn contains(&self, package: &LockedPackage) -> bool {
        self.failed.contains_key(&package.archive_key())
    }

    fn can_lack(&self, key: &str) -> bool {
        let packages = &self.graph.packages;
        let is_it = |package: &LockedPackage| package.archive_key() == key;
        let requires_it = |package: &LockedPackage| {
            let required = package.dependencies.iter();
            required
                .filter(|(name, _)| !package.optional_dependencies.contains_key(*name))
                .filter_map(|(name, tail)| {
                    resolve_dep_edge(name, tail, |k| packages.contains_key(k))
                })
                .any(|child| is_it(&packages[&child]))
        };
        let optional = optional_only_packages(&self.graph);
        let mut entries = packages.iter().filter(|(_, package)| is_it(package));
        let mut found = self.graph.found_by_npm_copies().into_values().flatten();
        packages.values().any(is_it)
            // The lockfile entry gets its checksum from the archive if the registry has none.
            && entries.all(|(dep_path, package)| {
                optional.contains(dep_path) && !(self.resolves && package.integrity.is_none())
            })
            // The graph doesn't say whether these are required.
            && !found.any(|(_, dep_path)| packages.get(dep_path).is_some_and(is_it))
            && !(self.is_bun && packages.values().any(requires_it))
    }

    /// Leaves the packages out of `graph`, which the install links, with the optional
    /// dependencies that need them, and says so. Gives back whether there are any.
    pub(super) fn leave_out(
        self,
        graph: &mut LockfileGraph,
        later: AddedLater,
    ) -> miette::Result<bool> {
        let archives = graph.packages.iter();
        let archives = archives.map(|(key, package)| (key.clone(), package.archive_key()));
        let missing = archives.filter(|(_, archive)| self.failed.contains_key(archive));
        let missing: BTreeMap<String, String> = missing.collect();
        if missing.is_empty() {
            return Ok(false);
        }
        let why = |key: &str| &self.failed[&missing[key]];
        leave_out_unfetched(graph, missing.keys().cloned().collect(), why, later)
            .map_err(|key| miette!("failed to fetch {key}, which this install needs"))?;
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use aube_lockfile::{DepType, DirectDep};

    /// A project requires `needed` and `both(a)`. Its optional `tool` requires `part`, and can
    /// go without `both(b)` and `unsigned`, which has no checksum.
    fn graph() -> Arc<LockfileGraph> {
        let direct = |dep_path: &str, dep_type| DirectDep {
            name: dep_path.split('@').next().unwrap().to_string(),
            dep_path: dep_path.to_string(),
            dep_type,
            specifier: None,
        };
        let package = |dep_path: &str, dependencies: &[(&str, &str)], optional: &[&str]| {
            let (name, _) = dep_path.split_once('@').unwrap();
            let edges = dependencies.iter();
            let dependencies: BTreeMap<String, String> = edges
                .map(|(name, tail)| (name.to_string(), tail.to_string()))
                .collect();
            let mut optional_dependencies = dependencies.clone();
            optional_dependencies.retain(|name, _| optional.contains(&name.as_str()));
            let package = LockedPackage {
                name: name.to_string(),
                version: "1.0.0".to_string(),
                dep_path: dep_path.to_string(),
                integrity: (name != "unsigned").then(|| "sha512-".to_string()),
                dependencies,
                optional_dependencies,
                ..Default::default()
            };
            (dep_path.to_string(), package)
        };
        let of_tool = [
            ("part", "1.0.0"),
            ("both", "1.0.0(b@1.0.0)"),
            ("unsigned", "1.0.0"),
        ];
        let mut graph = LockfileGraph::default();
        graph.importers.insert(
            ".".to_string(),
            vec![
                direct("needed@1.0.0", DepType::Production),
                direct("both@1.0.0(a@1.0.0)", DepType::Dev),
                direct("tool@1.0.0", DepType::Optional),
            ],
        );
        graph.packages.extend([
            package("needed@1.0.0", &[], &[]),
            package("both@1.0.0(a@1.0.0)", &[], &[]),
            package("both@1.0.0(b@1.0.0)", &[], &[]),
            package("tool@1.0.0", &of_tool, &["both", "unsigned"]),
            package("part@1.0.0", &[], &[]),
            package("unsigned@1.0.0", &[], &[]),
        ]);
        Arc::new(graph)
    }

    #[test]
    fn an_install_goes_without_what_only_optional_dependencies_bring() {
        for (kind, resolves, can_lack) in [
            (LockfileKind::Npm, false, &["part", "tool", "unsigned"][..]),
            // The new lockfile would lack the checksum.
            (LockfileKind::Npm, true, &["part", "tool"]),
            // Bun wants all that a package requires.
            (LockfileKind::Bun, false, &["tool", "unsigned"]),
            (LockfileKind::Yarn, false, &[]),
        ] {
            let unfetched = UnfetchedArchives::of(graph(), kind, resolves);
            let names = ["both", "needed", "part", "tool", "unknown", "unsigned"];
            let lacking = names.map(|name| {
                (
                    name,
                    unfetched.can_lack(&format!("{name}@npm:{name}@1.0.0")),
                )
            });
            let lacking = lacking
                .into_iter()
                .filter_map(|(name, can)| can.then_some(name));
            assert_eq!(
                lacking.collect::<Vec<_>>(),
                can_lack,
                "{kind:?}, {resolves}"
            );
        }
    }
}
