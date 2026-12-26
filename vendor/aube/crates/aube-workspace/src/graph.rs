//! Which workspace project depends on which, and the order that gives.
//!
//! One graph serves `--filter`'s `...` walks, `run -r`, recursive publishes
//! and the order members' install scripts run in. It follows pnpm's
//! `createProjectsGraph` (11 and 12): a dependency is an edge when its spec
//! resolves to a sibling, by a path or by name and version, and not merely
//! because the names agree. So `"ui": "npm:other@1"`, a git URL or a range the
//! sibling does not meet point at nothing in the workspace.
//!
//! Whether a plain range (`"ui": "^1.0.0"`) links the sibling that meets it is
//! up to `linkWorkspacePackages`, and without it to the package manager the
//! project uses. The edge follows the link: [`PlainRanges`] and
//! [`range_binds_member`] are the resolver's own rule.

use aube_manifest::PackageJson;
use aube_util::overrides::{Above, Blocks, Declared, OverrideRule, OverrideSelection, Section};
use aube_util::pkg::{
    NpmSpec, PlainRanges, WorkspaceSpec, parse_npm_spec, parse_workspace_spec, range_binds_member,
};
use std::cell::LazyCell;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Component, Path, PathBuf};

/// Catalog name (`default` for the unnamed one) → package → spec.
pub type Catalogs = BTreeMap<String, BTreeMap<String, String>>;

/// How an install links the projects of a workspace to each other.
#[derive(Clone, Debug, Default)]
pub struct Linking {
    /// What a `catalog:` dependency on a sibling resolves through.
    pub catalogs: Catalogs,
    pub plain_ranges: PlainRanges,
    pub overrides: Overrides,
    /// The root's manifest in a Bun workspace, whose projects take their peers from it:
    /// see [`PackageJson::bun_peer_range`].
    pub bun_root: Option<PackageJson>,
}

/// What an install replaces the spec of a dependency with. `ui: workspace:*`
/// makes every project that asks for `ui` depend on the sibling, whatever it
/// asks for.
#[derive(Clone, Debug)]
pub struct Overrides {
    pub rules: Vec<OverrideRule>,
    pub selection: OverrideSelection,
    /// The directory of the root project, where a relative `link:` or `file:`
    /// value starts.
    pub root: PathBuf,
}

impl Default for Overrides {
    fn default() -> Self {
        Overrides {
            rules: Vec::new(),
            selection: OverrideSelection::CURRENT,
            root: PathBuf::new(),
        }
    }
}

/// The dependency sections a graph follows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Sections {
    All,
    /// `--filter-prod`: everything but `devDependencies`.
    Production,
}

/// `dependencies(i)` are the projects project `i` depends on, by position in
/// the list the graph was built from. A project that depends on itself is in its
/// own, as in pnpm, so that `a^...` selects it.
#[derive(Clone, Debug)]
pub struct ProjectGraph {
    dependencies: Vec<BTreeSet<usize>>,
}

/// The projects of a workspace, to look up which one a dependency is linked to.
pub struct Siblings<'a> {
    projects: &'a [(&'a Path, &'a PackageJson)],
    by_name: HashMap<&'a str, Vec<usize>>,
    by_dir: HashMap<PathBuf, usize>,
    linking: &'a Linking,
}

impl ProjectGraph {
    pub fn new(projects: &[(&Path, &PackageJson)], linking: &Linking, sections: Sections) -> Self {
        let siblings = Siblings::new(projects, linking);
        let dependencies = projects
            .iter()
            .map(|(dir, manifest)| {
                declared(manifest, sections)
                    .into_iter()
                    .map(|(name, spec)| (name, siblings.peer_range(dir, manifest, name, spec)))
                    .filter_map(|(name, spec)| siblings.resolve(dir, manifest, name, spec))
                    .collect()
            })
            .collect();
        ProjectGraph { dependencies }
    }

    pub fn dependencies(&self, idx: usize) -> &BTreeSet<usize> {
        &self.dependencies[idx]
    }

    /// Everything reached from `seeds` along dependency edges. A seed is in it
    /// only when another leads back to it.
    pub(crate) fn walk_dependencies(&self, seeds: &BTreeSet<usize>) -> BTreeSet<usize> {
        reach(&self.dependencies, seeds)
    }

    pub(crate) fn walk_dependents(&self, seeds: &BTreeSet<usize>) -> BTreeSet<usize> {
        let mut dependents = vec![BTreeSet::new(); self.dependencies.len()];
        for (idx, dependencies) in self.dependencies.iter().enumerate() {
            for &dependency in dependencies {
                dependents[dependency].insert(idx);
            }
        }
        reach(&dependents, seeds)
    }

    /// The `selected` projects `idx` has to wait for: the ones it depends on,
    /// directly or through projects outside the selection (pnpm 11.28 on).
    pub fn selected_dependencies(&self, idx: usize, selected: &BTreeSet<usize>) -> BTreeSet<usize> {
        let mut found = BTreeSet::new();
        let mut passed = BTreeSet::from([idx]);
        let mut stack: Vec<usize> = self.dependencies[idx].iter().copied().collect();
        while let Some(next) = stack.pop() {
            if !passed.insert(next) {
                continue;
            }
            if selected.contains(&next) {
                found.insert(next);
            } else {
                stack.extend(&self.dependencies[next]);
            }
        }
        found
    }
}

/// Every dependency a project declares, one spec per name, the section pnpm
/// reads last winning.
fn declared(manifest: &PackageJson, sections: Sections) -> BTreeMap<&str, &str> {
    let mut out = BTreeMap::new();
    let dev = (sections == Sections::All).then_some(&manifest.dev_dependencies);
    for section in [Some(&manifest.peer_dependencies), dev]
        .into_iter()
        .flatten()
        .chain([&manifest.optional_dependencies, &manifest.dependencies])
    {
        out.extend(
            section
                .iter()
                .map(|(name, spec)| (name.as_str(), spec.as_str())),
        );
    }
    out
}

impl<'a> Siblings<'a> {
    pub fn new(projects: &'a [(&'a Path, &'a PackageJson)], linking: &'a Linking) -> Self {
        let mut by_name: HashMap<&str, Vec<usize>> = HashMap::new();
        for (idx, (_, manifest)) in projects.iter().enumerate() {
            if let Some(name) = &manifest.name {
                by_name.entry(name).or_default().push(idx);
            }
        }
        let by_dir = projects.iter().enumerate();
        Siblings {
            projects,
            by_name,
            by_dir: by_dir
                .map(|(idx, (dir, _))| (lexical_normalize(dir), idx))
                .collect(),
            linking,
        }
    }

    /// `spec`, or what stands in for it if `manifest`, in `dir`, has `name` only as a peer.
    pub fn peer_range<'s>(
        &'s self,
        dir: &Path,
        manifest: &PackageJson,
        name: &str,
        spec: &'s str,
    ) -> &'s str {
        let root = self.linking.bun_root.as_ref();
        let root = root.filter(|_| {
            dir != self.linking.overrides.root && manifest.direct_dependency_range(name).is_none()
        });
        root.and_then(|root| root.bun_peer_range(name, spec, self.is_member(name)))
            .unwrap_or(spec)
    }

    /// Whether a project besides the root is called `name`.
    fn is_member(&self, name: &str) -> bool {
        let projects = self.by_name.get(name).into_iter().flatten();
        let mut dirs = projects.map(|&idx| self.projects[idx].0);
        dirs.any(|dir| dir != self.linking.overrides.root)
    }

    /// The project a dependency that `manifest`, in `dir`, declares resolves to.
    pub fn resolve(
        &self,
        dir: &Path,
        manifest: &PackageJson,
        name: &str,
        spec: &str,
    ) -> Option<usize> {
        let from_catalog = self.through_catalog(name, spec);
        match self.overridden(dir, manifest, name, spec, from_catalog.unwrap_or(spec)) {
            Some("-") => None,
            Some(value) => {
                let Overrides {
                    selection, root, ..
                } = &self.linking.overrides;
                let value = self.through_catalog(name, value)?;
                if selection.names_the_member(value)
                    && let Some(member) = self.named(name, "*", true)
                {
                    return Some(member);
                }
                let start = if selection.starts_at_root(value) {
                    root
                } else {
                    dir
                };
                self.target(start, name, value)
            }
            None => self.target(dir, name, from_catalog?),
        }
    }

    /// The value an override gives the dependency, whose range is `range`.
    fn overridden(
        &self,
        dir: &Path,
        manifest: &PackageJson,
        name: &str,
        spec: &str,
        range: &str,
    ) -> Option<&str> {
        let Overrides {
            rules,
            selection,
            root,
        } = &self.linking.overrides;
        if rules.is_empty() {
            return None;
        }
        // To npm the root project is no parent in a `parent>child` selector.
        let parent = (*selection != OverrideSelection::NPM || dir != root)
            .then(|| {
                let version = manifest.version.clone().unwrap_or_default();
                Some((manifest.name.clone()?, version))
            })
            .flatten();
        // Left out: what npm's nested overrides (`{"a": {"b": "1"}}`) give the
        // projects below a member they name.
        let above = Above {
            parents: parent.as_slice(),
            blocks: &Blocks::default(),
        };
        // As in `declared`.
        let sections = [
            Section::Prod,
            Section::Optional,
            Section::Dev,
            Section::Peer,
        ];
        let section = manifest.first_with(name, sections);
        let declared = Declared::new(name, spec, section).with_range(range);
        selection.pick(rules, declared, above)
    }

    /// `spec`, or the catalog entry it refers to.
    fn through_catalog<'s>(&'s self, name: &str, spec: &'s str) -> Option<&'s str> {
        match aube_util::pkg::is_catalog_spec(spec) {
            true => aube_manifest::catalogs::catalog_range(spec, name, &self.linking.catalogs),
            false => Some(spec),
        }
    }

    /// The project a spec for `name` stands for, a relative path starting at `dir`.
    fn target(&self, dir: &Path, name: &str, spec: &str) -> Option<usize> {
        match parse_workspace_spec(spec) {
            Some(WorkspaceSpec::Alias { name, range }) => self.named(name, range, true),
            Some(WorkspaceSpec::Path(path)) => self.at(dir, path),
            Some(WorkspaceSpec::Range(range)) => self.named(name, range, true),
            None => {
                if let Some(path) = local_path(spec) {
                    return self.at(dir, path);
                }
                match parse_npm_spec(spec) {
                    // An alias of another package is that package's, whatever
                    // sibling its key happens to name. Bun links the sibling that has
                    // the package's name.
                    Some(NpmSpec::Alias { name, range }) if self.linking.bun_root.is_some() => {
                        self.named(name, range.unwrap_or("*"), false)
                    }
                    Some(NpmSpec::Alias { name: target, .. }) if target != name => None,
                    Some(NpmSpec::Alias { range, .. }) => {
                        self.named(name, range.unwrap_or("latest"), false)
                    }
                    Some(NpmSpec::Range(range)) => self.named(name, range, false),
                    None => self.named(name, spec, false),
                }
            }
        }
    }

    fn at(&self, dir: &Path, path: &str) -> Option<usize> {
        self.by_dir
            .get(&lexical_normalize(&dir.join(path)))
            .copied()
    }

    /// The sibling called `name` that `range` is met by, the highest version
    /// when several share the name.
    fn named(&self, name: &str, range: &str, workspace: bool) -> Option<usize> {
        if !workspace && self.linking.plain_ranges == PlainRanges::Registry {
            return None;
        }
        // The installer reads a member without a version as `0.0.0`.
        let version = |idx: usize| {
            let version = self.projects[idx].1.version.as_deref().unwrap_or("0.0.0");
            aube_semver::Version::parse_loose(version)
        };
        let parsed = LazyCell::new(|| aube_semver::Range::parse_loose(range));
        // In a Bun workspace a member comes before the root of the same name.
        let member_first = || self.linking.bun_root.is_some() && self.is_member(name);
        let root = (!workspace && !self.linking.plain_ranges.link(true) || member_first())
            .then_some(&self.linking.overrides.root);
        let mut met = self.by_name.get(name)?.iter().copied().filter(|&idx| {
            if root.is_some_and(|root| self.projects[idx].0 == root) {
                return false;
            }
            // pnpm links a member without a version from any `workspace:` spec.
            (workspace && self.projects[idx].1.version.is_none())
                || range_binds_member(range, workspace, |_| {
                    let range = parsed.as_ref()?;
                    Some(version(idx).is_some_and(|version| range.satisfies(&version)))
                })
        });
        let first = met.next()?;
        // The first of equal versions, as pnpm takes it.
        Some(met.fold(first, |best, idx| {
            if version(idx) > version(best) {
                idx
            } else {
                best
            }
        }))
    }
}

/// The path in a spec that names a directory: `link:`, `portal:`, `file:`, or
/// a bare relative or absolute path.
fn local_path(spec: &str) -> Option<&str> {
    for protocol in ["link:", "portal:", "file:"] {
        if let Some(path) = spec.strip_prefix(protocol) {
            return Some(path);
        }
    }
    (matches!(spec, "." | "..")
        || spec.starts_with("./")
        || spec.starts_with("../")
        || Path::new(spec).has_root())
    .then_some(spec)
}

fn reach(edges: &[BTreeSet<usize>], seeds: &BTreeSet<usize>) -> BTreeSet<usize> {
    let mut out = BTreeSet::new();
    let mut stack: Vec<usize> = seeds.iter().copied().collect();
    while let Some(idx) = stack.pop() {
        for &next in &edges[idx] {
            if out.insert(next) {
                stack.push(next);
            }
        }
    }
    out
}

/// Groups projects into waves: each needs only the ones before it, and the
/// projects of one wave can run at once. Within a wave they keep their
/// discovery order.
///
/// Projects in a dependency cycle have no order among themselves and share a
/// wave. What depends on the cycle still runs after it, and what it depends on
/// before.
pub fn waves(dependencies: &BTreeMap<usize, BTreeSet<usize>>) -> Vec<Vec<usize>> {
    let components = components(dependencies);
    let component_of: HashMap<usize, usize> = components
        .iter()
        .enumerate()
        .flat_map(|(component, members)| members.iter().map(move |&idx| (idx, component)))
        .collect();
    let mut level = vec![0; components.len()];
    let mut waves: Vec<Vec<usize>> = Vec::new();
    // Dependencies come first in `components`, so their levels are settled.
    for (component, members) in components.iter().enumerate() {
        level[component] = members
            .iter()
            .flat_map(|idx| &dependencies[idx])
            .map(|dependency| component_of[dependency])
            .filter(|&dependency| dependency != component)
            .map(|dependency| level[dependency] + 1)
            .max()
            .unwrap_or(0);
        waves.resize_with(waves.len().max(level[component] + 1), Vec::new);
        waves[level[component]].extend(members);
    }
    for wave in &mut waves {
        wave.sort_unstable();
    }
    waves
}

/// Tarjan's strongly connected components, dependencies first, without
/// recursion: a workspace can be a chain thousands of projects long.
pub(crate) fn components(dependencies: &BTreeMap<usize, BTreeSet<usize>>) -> Vec<Vec<usize>> {
    #[derive(Clone, Copy)]
    struct Visit {
        order: usize,
        low: usize,
        open: bool,
    }
    let mut visits: HashMap<usize, Visit> = HashMap::new();
    let mut open: Vec<usize> = Vec::new();
    let mut out = Vec::new();
    for &start in dependencies.keys() {
        if visits.contains_key(&start) {
            continue;
        }
        let mut path = vec![(start, dependencies[&start].iter())];
        let enter = |idx: usize, visits: &mut HashMap<usize, Visit>, open: &mut Vec<usize>| {
            let order = visits.len();
            visits.insert(
                idx,
                Visit {
                    order,
                    low: order,
                    open: true,
                },
            );
            open.push(idx);
        };
        enter(start, &mut visits, &mut open);
        while let Some((idx, edges)) = path.last_mut() {
            let idx = *idx;
            if let Some(&next) = edges.next() {
                match visits.get(&next).copied() {
                    None => {
                        enter(next, &mut visits, &mut open);
                        path.push((next, dependencies[&next].iter()));
                    }
                    Some(seen) if seen.open => {
                        let visit = visits.get_mut(&idx).expect("entered above");
                        visit.low = visit.low.min(seen.order);
                    }
                    Some(_) => {}
                }
                continue;
            }
            path.pop();
            let visit = visits[&idx];
            if let Some((parent, _)) = path.last() {
                let parent = visits.get_mut(parent).expect("on the path");
                parent.low = parent.low.min(visit.low);
            }
            if visit.low == visit.order {
                let from = open.iter().rposition(|&o| o == idx).expect("still open");
                let members = open.split_off(from);
                for member in &members {
                    visits.get_mut(member).expect("entered above").open = false;
                }
                out.push(members);
            }
        }
    }
    out
}

/// `path` with `.` and `..` resolved by spelling alone, so two ways of writing
/// one directory compare equal.
pub(crate) fn lexical_normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                if matches!(out.components().next_back(), Some(Component::Normal(_))) {
                    out.pop();
                } else {
                    out.push("..");
                }
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

#[cfg(test)]
mod tests;
