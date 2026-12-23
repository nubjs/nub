//! The packages named on the command line of `list`, `why` and `outdated`, read as
//! pnpm reads them.

use aube_lockfile::{LockedPackage, LockfileGraph};
use miette::miette;
use std::collections::{BTreeMap, BTreeSet, VecDeque};

/// Patterns over package names, taken in order: `*` stands for any characters, `?`
/// for one, and a leading `!` leaves out what matches. Patterns that all begin with
/// `!` start from every name.
pub(super) struct NamePatterns<'a>(&'a [String]);

impl<'a> NamePatterns<'a> {
    pub(super) fn new(patterns: &'a [String]) -> Self {
        Self(patterns)
    }

    pub(super) fn matches(&self, name: &str) -> bool {
        let mut matched = self.0.iter().all(|pattern| pattern.starts_with('!'));
        for pattern in self.0 {
            match pattern.strip_prefix('!') {
                Some(pattern) => matched &= !aube_workspace::selector::glob_match(pattern, name),
                None => matched |= aube_workspace::selector::glob_match(pattern, name),
            }
        }
        matched
    }
}

/// `<name>[@<version or range>]`, where the name is a pattern.
pub(super) struct PackageQuery {
    name: String,
    range: Option<aube_semver::Range>,
}

impl PackageQuery {
    pub(super) fn parse_all(args: &[String]) -> miette::Result<Vec<Self>> {
        args.iter().map(|arg| Self::parse(arg)).collect()
    }

    fn parse(arg: &str) -> miette::Result<Self> {
        let at = arg.bytes().enumerate().skip(1).find(|(_, b)| *b == b'@');
        let (name, range) = match at {
            Some((at, _)) => (&arg[..at], arg[at + 1..].trim()),
            None => (arg, ""),
        };
        let range = match range {
            "" => None,
            range => Some(aube_semver::parse_range(range).map_err(|_| {
                miette!("invalid package `{arg}`: only a version or a range can follow the `@`")
            })?),
        };
        Ok(Self {
            name: name.to_string(),
            range,
        })
    }

    /// Whether this names the package `pkg`, by its own name or the `alias` it is
    /// installed under. A linked folder has no version to compare.
    fn matches(&self, alias: &str, pkg: Option<&LockedPackage>) -> bool {
        let pattern = NamePatterns(std::slice::from_ref(&self.name));
        let named =
            pattern.matches(alias) || pkg.is_some_and(|pkg| pattern.matches(pkg.registry_name()));
        let Some(range) = &self.range else {
            return named;
        };
        named
            && pkg
                .filter(|pkg| pkg.local_source.is_none())
                .and_then(|pkg| node_semver::Version::parse(&pkg.version).ok())
                .is_some_and(|version| range.satisfies_node(&version))
    }
}

/// What a listing of the graph shows for a set of queries: each package one of them
/// names, and what leads to it from a direct dependency. No queries show everything.
pub(super) struct Search<'g> {
    graph: &'g LockfileGraph,
    queries: Vec<PackageQuery>,
    max_depth: usize,
    /// Edges from each package to the nearest one a query names.
    distance: BTreeMap<&'g str, usize>,
}

impl<'g> Search<'g> {
    pub(super) fn new(
        graph: &'g LockfileGraph,
        queries: Vec<PackageQuery>,
        max_depth: usize,
    ) -> Self {
        let mut search = Self {
            graph,
            queries,
            max_depth,
            distance: BTreeMap::new(),
        };
        if search.is_active() && max_depth > 0 {
            search.measure();
        }
        search
    }

    pub(super) fn is_active(&self) -> bool {
        !self.queries.is_empty()
    }

    fn measure(&mut self) {
        let mut dependents: BTreeMap<&str, Vec<&'g str>> = BTreeMap::new();
        let mut queue = VecDeque::new();
        for (dep_path, pkg) in &self.graph.packages {
            for (name, tail) in &pkg.dependencies {
                let child = self.child(name, tail);
                if let Some((child, _)) = self.graph.packages.get_key_value(&child) {
                    dependents.entry(child).or_default().push(dep_path);
                }
            }
            if self.matches(&pkg.name, Some(pkg)) {
                self.distance.insert(dep_path, 0);
                queue.push_back(dep_path.as_str());
            }
        }
        while let Some(dep_path) = queue.pop_front() {
            let next = self.distance[dep_path] + 1;
            for dependent in dependents.get(dep_path).into_iter().flatten() {
                if !self.distance.contains_key(dependent) {
                    self.distance.insert(dependent, next);
                    queue.push_back(dependent);
                }
            }
        }
    }

    /// The key of the package an edge leads to. One the lockfile has no entry for is
    /// still listed, under the key it would have.
    pub(super) fn child(&self, name: &str, tail: &str) -> String {
        self.graph
            .edge_target(name, tail)
            .unwrap_or_else(|| format!("{name}@{tail}"))
    }

    /// Whether a query names the package at `dep_path` or one it leads to.
    pub(super) fn reaches(&self, dep_path: &str) -> bool {
        self.distance.contains_key(dep_path)
    }

    /// Whether a query names the package, which its dependent knows as `name`.
    pub(super) fn matches(&self, name: &str, pkg: Option<&LockedPackage>) -> bool {
        self.queries.iter().any(|query| query.matches(name, pkg))
    }

    /// Whether a listing shows `name`, resolved to `dep_path`, `depth` edges below a
    /// direct dependency. `ancestors` are the packages it is listed under, which a
    /// listing does not open again.
    pub(super) fn shows(
        &self,
        name: &str,
        dep_path: &str,
        depth: usize,
        ancestors: &mut BTreeSet<String>,
    ) -> bool {
        if !self.is_active() {
            return true;
        }
        let pkg = self.graph.get_package(dep_path);
        if self.matches(name, pkg) {
            return true;
        }
        let in_reach = |distance: &usize| depth.saturating_add(*distance) <= self.max_depth;
        let (Some(pkg), Some(true)) = (pkg, self.distance.get(dep_path).map(in_reach)) else {
            return false;
        };
        if !ancestors.insert(dep_path.to_string()) {
            return false;
        }
        let shown = pkg
            .dependencies
            .iter()
            .any(|(name, tail)| self.shows(name, &self.child(name, tail), depth + 1, ancestors));
        ancestors.remove(dep_path);
        shown
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn strings(args: &[&str]) -> Vec<String> {
        args.iter().map(|arg| arg.to_string()).collect()
    }

    /// Each row is what pnpm's matcher selects.
    #[test]
    fn names_are_matched_in_order() {
        let names = ["postcss", "postcss-import", "@babel/core", "num"];
        for (patterns, selected) in [
            (&["postcss"][..], &["postcss"][..]),
            (&["post"], &[]),
            (&["post*"], &["postcss", "postcss-import"]),
            (&["pos?css"], &["postcss"]),
            (&["@babel/*", "num"], &["@babel/core", "num"]),
            (&["*"], &names),
            (&["!post*"], &["@babel/core", "num"]),
            (&["!num", "!@babel/*"], &["postcss", "postcss-import"]),
            (&["post*", "!postcss"], &["postcss-import"]),
            (&["!postcss", "post*"], &["postcss", "postcss-import"]),
        ] {
            let args = strings(patterns);
            let patterns_of = NamePatterns::new(&args);
            let found = names.iter().filter(|name| patterns_of.matches(name));
            assert_eq!(found.copied().collect::<Vec<_>>(), selected, "{patterns:?}");
        }
    }

    #[test]
    fn a_query_names_a_package_by_either_name_and_its_version() {
        let pkg = LockedPackage {
            name: "num".into(),
            alias_of: Some("is-number".into()),
            version: "6.0.0".into(),
            ..Default::default()
        };
        for (query, matched) in [
            ("num", true),
            ("is-number", true),
            ("is-*", true),
            ("is-number@6", true),
            ("num@>=5 <7", true),
            ("num@6.0.0", true),
            ("num@^5", false),
            ("is", false),
        ] {
            let parsed = PackageQuery::parse(query).unwrap();
            assert_eq!(parsed.matches("num", Some(&pkg)), matched, "{query}");
        }
        assert!(PackageQuery::parse("num@latest").is_err());
    }

    /// `a` depends on `b`, and `b` on `a` again and on `found`.
    #[test]
    fn a_cycle_leads_nowhere() {
        let pkg = |name: &str, dependencies: &[&str]| {
            let dependencies = dependencies
                .iter()
                .map(|it| (it.to_string(), "1.0.0".into()));
            LockedPackage {
                name: name.into(),
                version: "1.0.0".into(),
                dependencies: dependencies.collect(),
                ..Default::default()
            }
        };
        let packages = [
            pkg("a", &["b"]),
            pkg("b", &["a", "found"]),
            pkg("found", &[]),
        ];
        let graph = LockfileGraph {
            packages: packages
                .into_iter()
                .map(|pkg| (format!("{}@1.0.0", pkg.name), pkg))
                .collect(),
            ..Default::default()
        };
        let query = || PackageQuery::parse_all(&strings(&["found"])).unwrap();
        let shows = |max_depth, name: &str, depth, ancestors: &[&str]| {
            let search = Search::new(&graph, query(), max_depth);
            let mut ancestors = ancestors.iter().map(|it| format!("{it}@1.0.0")).collect();
            search.shows(name, &format!("{name}@1.0.0"), depth, &mut ancestors)
        };
        assert!(shows(usize::MAX, "a", 0, &[]));
        assert!(shows(usize::MAX, "found", 2, &["a", "b"]));
        assert!(
            !shows(usize::MAX, "a", 2, &["a", "b"]),
            "already open above"
        );
        assert!(shows(2, "a", 0, &[]));
        assert!(!shows(1, "a", 0, &[]), "`found` is two levels below");
    }
}
