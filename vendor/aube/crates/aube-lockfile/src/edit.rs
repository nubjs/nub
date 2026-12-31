//! A `pnpm-lock.yaml` brought in line with changed projects without a resolve.
//!
//! A resolve can move more than what a project changed: from 11.28 on pnpm raises a locked
//! dependency to the project's own version, and one that only the lockfile still holds goes.
//! pnpm doesn't get there when the lockfile has all that the projects ask for now. It rewrites
//! their rows, drops what nothing reaches any more, and goes on if the result passes the check
//! of a current lockfile. Whatever this can't say for sure is `None` here, for a resolve to
//! answer: a peer that would be bound anew above all.

use crate::drift::effective_overrides;
use crate::{Declaration, SectionPrecedence, declared_dependencies, project_ident};
use crate::{DepType, DirectDep, LockedPackage, LockfileGraph, LockfileKind, Projects};
use aube_manifest::PackageJson;
use aube_manifest::catalogs::catalog_range;
use aube_util::LockfileEdits;
use aube_util::overrides::{Above, Blocks, Declared, OverrideMap, OverrideRule};
use std::borrow::Cow;
use std::cell::OnceCell;
use std::collections::{BTreeMap, BTreeSet};

/// What the projects of a lockfile ask for now.
#[derive(Clone, Copy)]
pub struct Changes<'a> {
    pub projects: Projects<'a>,
    /// Whether they are a workspace, so that a project that isn't among them is gone.
    pub is_workspace: bool,
    pub overrides: &'a OverrideMap,
    pub ignored_optional: &'a [String],
    pub catalogs: &'a BTreeMap<String, BTreeMap<String, String>>,
    /// `resolutionMode` gives a project's own dependency its lowest version.
    pub picks_lowest: bool,
    pub edits: LockfileEdits,
}

/// Reads the lockfile and collects what an edit cuts off.
struct Edit<'a> {
    locked: &'a LockfileGraph,
    changes: Changes<'a>,
    rules: Vec<OverrideRule>,
    members: BTreeSet<&'a str>,
    /// What lost an edge, as a peer suffix names it: `react@18.2.0`, or `react@` for a link or
    /// an archive, which a suffix has by another version.
    dropped: BTreeSet<String>,
    peers: OnceCell<BTreeSet<&'a str>>,
    above_peers: OnceCell<BTreeSet<&'a str>>,
}

/// The version that a resolve would take from the lockfile.
struct Held {
    version: node_semver::Version,
    /// The lockfile has it with peers bound to it, so which copy is a resolve's to say.
    bound: bool,
}

impl LockfileGraph {
    /// This lockfile with the rows that `changes` asks for, itself where they are the same,
    /// or `None` where only a resolve can tell. The result still has to pass for current.
    pub fn edited(&self, changes: Changes<'_>) -> Option<Cow<'_, LockfileGraph>> {
        let manifests = changes.projects.manifests;
        let (_, root) = manifests.iter().find(|(path, _)| path == ".")?;
        let overrides = effective_overrides(root, changes.overrides, changes.catalogs);
        let mut ignored = root.pnpm_ignored_optional_dependencies();
        ignored.extend(changes.ignored_optional.iter().cloned());
        let members = manifests.iter().filter_map(|(_, it)| it.name.as_deref());
        let mut edit = Edit {
            locked: self,
            changes,
            rules: aube_util::overrides::compile(&overrides),
            members: members.collect(),
            dropped: BTreeSet::new(),
            peers: OnceCell::new(),
            above_peers: OnceCell::new(),
        };
        let has_gone = edit.leave_gone_projects()?;
        let mut rows = BTreeMap::new();
        let mut unlisted = BTreeMap::new();
        for (importer, manifest) in manifests {
            let own = edit.rows_of(importer, manifest, &ignored)?;
            match self.importers.get(importer) {
                None if own.is_empty() => _ = unlisted.insert(importer.clone(), own),
                Some(before) if is_same(before, &own) => {}
                _ => _ = rows.insert(importer.clone(), own),
            }
        }
        let is_current = !has_gone
            && rows.is_empty()
            && ignored.is_subset(&self.ignored_optional_dependencies)
            && edit.changed_catalogs().next().is_none();
        match is_current {
            true if unlisted.is_empty() => Some(Cow::Borrowed(self)),
            false if !unlisted.is_empty() && !changes.edits.lists_bare_projects => None,
            _ => {
                rows.extend(unlisted);
                edit.settle(rows, &ignored).map(Cow::Owned)
            }
        }
    }
}

impl<'a> Edit<'a> {
    /// `rows` are those of the projects that have others now.
    fn settle(
        mut self,
        rows: BTreeMap<String, Vec<DirectDep>>,
        ignored: &BTreeSet<String>,
    ) -> Option<LockfileGraph> {
        let mut graph = self.locked.clone();
        let edits = self.changes.edits;
        for (catalog, name, range) in self.changed_catalogs() {
            let entry = graph.catalogs.get_mut(catalog)?.get_mut(name)?;
            let is_from_catalog = |value: &String| aube_util::pkg::catalog_name(value).is_some();
            if !rows.is_empty() && !edits.catalogs_beside_projects
                || self.changes.overrides.values().any(is_from_catalog)
                || !aube_semver::satisfies(&entry.version, range)
            {
                return None;
            }
            entry.specifier = range.to_string();
        }
        for (importer, manifest) in self.changes.projects.manifests {
            if !graph.importers.contains_key(importer) {
                graph.record_fields_of(importer, manifest);
            }
        }
        graph.importers.extend(rows);
        self.ignore_optionals(&mut graph, ignored)?;
        if edits.minds_peers_below {
            self.drop_what_is_below(&graph);
        }
        if self.changes.is_workspace {
            graph.retain_projects(self.changes.projects.manifests);
        }
        if !self.dropped.is_empty() {
            graph.retain_reached();
            if graph.packages.values().any(|pkg| self.may_rebind(pkg)) {
                return None;
            }
        }
        graph.drop_unasked_catalog_entries(LockfileKind::Pnpm);
        Some(graph)
    }

    /// Whether a project is gone. While another one still links to it, that is an error to
    /// report.
    fn leave_gone_projects(&mut self) -> Option<bool> {
        if !self.changes.is_workspace {
            return Some(false);
        }
        let gone = self.locked.gone_projects(self.changes.projects.manifests);
        for (importer, rows) in &self.locked.importers {
            for row in rows {
                if gone.contains(importer) {
                    self.drop_row(row);
                } else if let Some(project) = self.locked.link_importer(row)
                    && gone.contains(project)
                {
                    return None;
                }
            }
        }
        Some(!gone.is_empty())
    }

    /// The rows of a project, from those it has.
    fn rows_of(
        &mut self,
        importer: &str,
        manifest: &PackageJson,
        ignored: &BTreeSet<String>,
    ) -> Option<Vec<DirectDep>> {
        // pnpm's edit knows nothing of the row that a project has for a peer of its own, and
        // the check then misses it.
        let declares = |name: &String| {
            manifest.dependencies.contains_key(name)
                || manifest.dev_dependencies.contains_key(name)
                || manifest.optional_dependencies.contains_key(name)
        };
        let mut peers = manifest.peer_dependencies.keys();
        if self.locked.settings.auto_install_peers && !peers.all(declares) {
            return None;
        }
        let precedence = SectionPrecedence::of(LockfileKind::Pnpm).for_importer(importer);
        let declared: Vec<Declaration<'_>> =
            declared_dependencies(manifest, ignored, precedence, |_| false).collect();
        let locked = self.locked.importers.get(importer);
        let mut rows = locked.cloned().unwrap_or_default();
        let is_new = rows.is_empty();
        for declaration in &declared {
            let (name, range) = (declaration.name, declaration.range);
            let section = declaration.dep_type;
            let is_overridden = self.is_overridden(importer, manifest, declaration);
            let Some(row) = rows.iter_mut().find(|row| row.name == *name) else {
                // An override may have taken it away, which the check knows.
                if !is_overridden && !self.is_skipped(importer, name, range) {
                    rows.push(self.added(name, range, section, is_new)?);
                }
                continue;
            };
            if row.specifier.as_ref() != Some(range) {
                match is_overridden {
                    false => self.respecify(row, range)?,
                    true if self.changes.edits.takes_overridden => {}
                    true => return None,
                }
            }
            row.dep_type = section;
        }
        rows.retain(|row| {
            // An override can give a project a row for a peer.
            let stays = declared.iter().any(|it| *it.name == row.name)
                || manifest.peer_dependencies.contains_key(&row.name);
            if !stays {
                self.drop_row(row);
            }
            stays
        });
        rows.sort_by(|a, b| (a.dep_type, &a.name).cmp(&(b.dep_type, &b.name)));
        Some(rows)
    }

    fn added(
        &self,
        name: &str,
        range: &str,
        section: DepType,
        is_new_project: bool,
    ) -> Option<DirectDep> {
        let edits = self.changes.edits;
        let is_peer = || {
            self.peers
                .get_or_init(|| names_of_peers(self.locked))
                .contains(name)
        };
        if self.members.contains(name) || edits.minds_peer_names && !is_new_project && is_peer() {
            return None;
        }
        let held = self.held(name, range)?;
        let dep_path = format!("{name}@{}", held.version);
        // Only a resolve knows when it was published.
        let times = &self.locked.times;
        let is_undated = !is_new_project && !times.is_empty() && !times.contains_key(&dep_path);
        if held.bound || is_undated || !self.has_plain(&dep_path) || self.minds(&dep_path) {
            return None;
        }
        Some(DirectDep {
            name: name.to_string(),
            dep_path,
            dep_type: section,
            specifier: Some(range.to_string()),
        })
    }

    /// Give `row` another range, and the version that the lockfile has for it.
    fn respecify(&mut self, row: &mut DirectDep, range: &str) -> Option<()> {
        let now = self.locked.packages.get(&row.dep_path)?;
        let is_plain = now.name == row.name && is_plain(now);
        if !is_plain || self.members.contains(row.name.as_str()) {
            return None;
        }
        let held = self.held(&row.name, range)?;
        if held.version.to_string() != now.version {
            let wanted = format!("{}@{}", row.name, held.version);
            let moves = !held.bound && !row.dep_path.contains('(') && self.has_plain(&wanted);
            if !moves || self.minds(&wanted) {
                return None;
            }
            self.drop_row(row);
            row.dep_path = wanted;
        }
        row.specifier = Some(range.to_string());
        Some(())
    }

    /// The highest version of the package that the lockfile has for `range`.
    fn held(&self, name: &str, range: &str) -> Option<Held> {
        aube_semver::parse_range(range).ok()?;
        let edits = self.changes.edits;
        if !edits.respecifies_bound && self.is_patched(name) {
            return None;
        }
        let mut best: Option<Held> = None;
        for pkg in self.locked.packages.values() {
            if pkg.registry_name() != name || pkg.local_source.is_some() {
                continue;
            }
            let bound = pkg.dep_path.contains('(');
            if pkg.named_registry().is_some() || bound && !edits.respecifies_bound {
                return None;
            }
            if !aube_semver::satisfies(&pkg.version, range) {
                continue;
            }
            let version = node_semver::Version::parse(&pkg.version).ok()?;
            match &mut best {
                Some(best) if best.version == version => best.bound |= bound,
                // Which of the two depends on whether the project itself changed.
                Some(_) if self.changes.picks_lowest => return None,
                Some(best) if best.version > version => {}
                _ => best = Some(Held { version, bound }),
            }
        }
        best
    }

    /// Whether the lockfile has the package under its own name, not only as an alias.
    fn has_plain(&self, dep_path: &str) -> bool {
        self.locked.packages.get(dep_path).is_some_and(is_plain)
    }

    fn is_patched(&self, name: &str) -> bool {
        self.locked.patched_dependencies.keys().any(|selector| {
            let version = selector.strip_prefix(name);
            version.is_some_and(|version| version.is_empty() || version.starts_with('@'))
        })
    }

    /// Whether a package with a peer comes or goes with this one, for a release that minds.
    fn minds(&self, dep_path: &str) -> bool {
        self.changes.edits.minds_peers_below
            && self
                .above_peers
                .get_or_init(|| above_peers(self.locked))
                .contains(dep_path)
    }

    fn is_overridden(
        &self,
        importer: &str,
        manifest: &PackageJson,
        declaration: &Declaration<'_>,
    ) -> bool {
        let (name, spec) = (declaration.name, declaration.range);
        if !self.rules.iter().any(|rule| rule.target.names(name)) {
            return false;
        }
        let selections = aube_util::engine_context().override_selections;
        let project = project_ident(importer, manifest, selections[0]);
        let above = Above {
            parents: project.as_slice(),
            blocks: &Blocks::default(),
        };
        let range = catalog_range(spec, name, self.changes.catalogs).unwrap_or(spec);
        let declared = Declared::new(name, spec, Some(declaration.section.into()));
        let declared = declared.with_range(range);
        selections
            .iter()
            .any(|selection| selection.pick(&self.rules, declared, above).is_some())
    }

    /// Whether the lockfile records it as an optional dependency left out on purpose.
    fn is_skipped(&self, importer: &str, name: &str, range: &str) -> bool {
        let skipped = self.locked.skipped_optional_dependencies.get(importer);
        skipped.and_then(|it| it.get(name)).map(String::as_str) == Some(range)
    }

    /// Cut what `ignoredOptionalDependencies` names now. What it named before and doesn't now
    /// has to come from the registry.
    fn ignore_optionals(
        &mut self,
        graph: &mut LockfileGraph,
        ignored: &BTreeSet<String>,
    ) -> Option<()> {
        let before = &graph.ignored_optional_dependencies;
        let added: Vec<&String> = ignored.difference(before).collect();
        if added.is_empty() {
            return Some(());
        }
        let is_pattern = |name: &&String| name.contains(['*', '!']);
        if !ignored.is_superset(before) || added.iter().any(is_pattern) {
            return None;
        }
        for pkg in graph.packages.values_mut() {
            for name in &added {
                if pkg.optional_dependencies.remove(*name).is_some()
                    && let Some(tail) = pkg.dependencies.remove(*name)
                {
                    let target = self.locked.edge_target(name, &tail);
                    self.dropped
                        .insert(peer_id(self.locked, name, target.as_deref()));
                }
            }
        }
        graph.ignored_optional_dependencies.clone_from(ignored);
        Some(())
    }

    /// The entries of the lockfile that a catalog has another range for: the catalog, the
    /// package and the range.
    fn changed_catalogs(&self) -> impl Iterator<Item = (&'a str, &'a str, &'a str)> + use<'a> {
        let catalogs = self.changes.catalogs;
        self.locked
            .catalogs
            .iter()
            .flat_map(move |(catalog, entries)| {
                entries.iter().filter_map(move |(name, entry)| {
                    let range = catalogs.get(catalog)?.get(name)?;
                    (*range != entry.specifier).then_some((
                        catalog.as_str(),
                        name.as_str(),
                        range.as_str(),
                    ))
                })
            })
    }

    fn drop_row(&mut self, row: &DirectDep) {
        let id = peer_id(self.locked, &row.name, Some(&row.dep_path));
        self.dropped.insert(id);
    }

    /// Whether `id`, a package or a segment of a peer suffix, lost an edge.
    fn is_dropped(&self, id: &str) -> bool {
        // A suffix that is too long has a hash, which can stand for anything.
        let Some(at) = id.get(1..).and_then(|rest| rest.find('@')) else {
            return true;
        };
        self.dropped.contains(id) || self.dropped.contains(&id[..at + 2])
    }

    fn drop_what_is_below(&mut self, graph: &LockfileGraph) {
        if self.dropped.is_empty() {
            return;
        }
        let packages = graph.packages.iter();
        let roots =
            packages.filter(|(key, pkg)| self.is_dropped(&peer_id(graph, &pkg.name, Some(key))));
        let roots: Vec<&str> = roots.map(|(key, _)| key.as_str()).collect();
        let below = graph.transitive_closure(roots);
        let ids = below
            .iter()
            .filter_map(|key| Some(peer_id(graph, &graph.packages.get(key)?.name, Some(key))));
        self.dropped.extend(ids);
    }

    /// Whether a resolve could bind the peers of `pkg` to something else, now that what was
    /// dropped is gone from some place.
    fn may_rebind(&self, pkg: &LockedPackage) -> bool {
        let id = || peer_id(self.locked, &pkg.name, Some(&pkg.dep_path));
        let suffix = pkg
            .dep_path
            .split_once('(')
            .map_or("", |(_, suffix)| suffix);
        let mut bound = suffix.split(['(', ')']).filter(|it| !it.is_empty());
        self.changes.edits.minds_peers_below
            && !pkg.peer_dependencies.is_empty()
            && self.is_dropped(&id())
            || bound.any(|segment| self.is_dropped(segment))
    }
}

fn is_plain(pkg: &LockedPackage) -> bool {
    pkg.alias_of.is_none() && pkg.local_source.is_none() && pkg.named_registry().is_none()
}

fn is_same(before: &[DirectDep], after: &[DirectDep]) -> bool {
    let is_same = |a: &DirectDep, b: &DirectDep| {
        let place = |it: &DirectDep| (it.dep_type, it.name.clone(), it.dep_path.clone());
        place(a) == place(b) && a.specifier == b.specifier
    };
    before.len() == after.len() && before.iter().all(|a| after.iter().any(|b| is_same(a, b)))
}

/// See [`Edit::dropped`].
fn peer_id(graph: &LockfileGraph, name: &str, dep_path: Option<&str>) -> String {
    match dep_path.and_then(|key| graph.packages.get(key)) {
        Some(pkg) if pkg.local_source.is_none() => pkg.registry_key(),
        pkg => format!("{}@", pkg.map_or(name, LockedPackage::registry_name)),
    }
}

/// Every name that a package has as a peer.
fn names_of_peers(graph: &LockfileGraph) -> BTreeSet<&str> {
    let packages = graph.packages.values();
    let names = packages.flat_map(|pkg| {
        let declared = pkg.peer_dependencies.keys();
        declared
            .chain(pkg.peer_dependencies_meta.keys())
            .chain(&pkg.transitive_peer_dependencies)
    });
    names.map(String::as_str).collect()
}

/// The packages that declare a peer or have one that does below them.
fn above_peers(graph: &LockfileGraph) -> BTreeSet<&str> {
    let mut parents: BTreeMap<String, Vec<&str>> = BTreeMap::new();
    let mut pending = Vec::new();
    for (key, pkg) in &graph.packages {
        if !pkg.peer_dependencies.is_empty() {
            pending.push(key.as_str());
        }
        for (name, tail) in &pkg.dependencies {
            if let Some(child) = graph.edge_target(name, tail) {
                parents.entry(child).or_default().push(key);
            }
        }
    }
    let mut found = BTreeSet::new();
    while let Some(key) = pending.pop() {
        if found.insert(key) {
            pending.extend(parents.get(key).into_iter().flatten());
        }
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{CatalogEntry, LocalSource, PeerDepMeta};
    use aube_util::EngineContext;
    use serde_json::{Value, json};
    use std::sync::LazyLock;

    /// Around each release that changed something.
    const RELEASES: [&str; 6] = [
        "11.22.0", "11.28.7", "11.28.12", "12.0.0", "12.15.0", "12.20.0",
    ];

    /// `[version, dependencies, peers]` of a package, by its key.
    fn packages() -> BTreeMap<String, LockedPackage> {
        let all = json!({
            "x@1.0.0": [{}, {}],
            "x@1.1.0": [{}, {}],
            "a@1.0.0": [{ "x": "1.0.0" }, {}],
            "c@1.0.0": [{ "x": "1.1.0" }, {}],
            "leaf@1.0.0": [{}, {}],
            "gone@1.0.0": [{}, {}],
            "y@1.0.0": [{}, {}],
            "above-y@1.0.0": [{ "y": "1.0.0" }, {}],
            "needs-y@1.0.0(y@1.0.0)": [{ "y": "1.0.0" }, { "y": "*" }],
            "maybe@1.0.0": [{}, { "nowhere": "*" }],
            "above-maybe@1.0.0": [{ "maybe": "1.0.0" }, {}],
            "short@1.0.0": { "alias": "leaf" },
            "later@1.0.0": [{}, {}],
            "later@1.1.0": [{ "maybe": "1.0.0" }, {}],
            "needs-y@1.1.0": [{}, {}],
            "y@1.1.0": [{}, {}],
            "next@1.0.0": [{ "later": "1.1.0", "needs-y": "1.1.0", "y": "1.1.0" }, {}],
        });
        let texts = |value: &Value| -> BTreeMap<String, String> {
            serde_json::from_value(value.clone()).unwrap_or_default()
        };
        let packages = all.as_object().unwrap().iter().map(|(key, it)| {
            let plain = key.split('(').next().unwrap();
            let (name, version) = plain.rsplit_once('@').unwrap();
            let peers = texts(&it[1]);
            let optional = |name: &String| (name.clone(), PeerDepMeta { optional: true });
            let meta = peers.keys().filter(|name| *name == "nowhere").map(optional);
            let package = LockedPackage {
                name: name.to_string(),
                version: version.to_string(),
                dep_path: key.clone(),
                dependencies: texts(&it[0]),
                alias_of: it["alias"].as_str().map(str::to_string),
                peer_dependencies_meta: meta.collect(),
                peer_dependencies: peers,
                ..LockedPackage::default()
            };
            (key.clone(), package)
        });
        packages.collect()
    }

    fn manifest(sections: &Value) -> PackageJson {
        serde_json::from_value(sections.clone()).unwrap()
    }

    /// The lockfile that `projects` have, each dependency at the version the first digits of
    /// its range say, with whatever they reach.
    fn locked(projects: &[(String, PackageJson)]) -> LockfileGraph {
        let packages = packages();
        let mut graph = LockfileGraph::default();
        graph.settings.auto_install_peers = true;
        for (importer, manifest) in projects {
            let ignored = BTreeSet::new();
            let precedence = SectionPrecedence::Pnpm;
            let rows = declared_dependencies(manifest, &ignored, precedence, |_| false);
            let rows = rows.map(|it| {
                let Declaration { name, range, .. } = it;
                let version = range.trim_start_matches(['^', '~']);
                let version = version.replace("catalog:", "1.0.0");
                let plain = format!("{name}@{version}");
                let bound = format!("{plain}(");
                let mut keys = packages.keys();
                let key = keys.find(|key| **key == plain || key.starts_with(&bound));
                DirectDep {
                    name: name.clone(),
                    dep_path: key.map_or(format!("link:{name}"), String::clone),
                    dep_type: it.dep_type,
                    specifier: Some(range.clone()),
                }
            });
            graph.importers.insert(importer.clone(), rows.collect());
        }
        graph.packages = packages;
        let link = LocalSource::Link("app".into());
        let mut link = LockedPackage::without_version("app", link);
        link.dep_path = "link:app".into();
        graph.packages.insert(link.dep_path.clone(), link);
        graph.retain_reached();
        graph
    }

    fn projects(all: &[(&str, Value)]) -> Vec<(String, PackageJson)> {
        let all = all
            .iter()
            .map(|(path, it)| (path.to_string(), manifest(it)));
        all.collect()
    }

    fn edits_of(pnpm: &str) -> LockfileEdits {
        let context = EngineContext {
            declared_pnpm: aube_semver::Range::parse(pnpm),
            weighs_versions: true,
            ..EngineContext::default()
        };
        context.lockfile_edits().unwrap()
    }

    fn changes<'a>(projects: &'a [(String, PackageJson)], pnpm: &str) -> Changes<'a> {
        static NO_OVERRIDES: LazyLock<OverrideMap> = LazyLock::new(OverrideMap::new);
        static NO_CATALOGS: BTreeMap<String, BTreeMap<String, String>> = BTreeMap::new();
        Changes {
            projects: Projects::unlinked(projects),
            is_workspace: true,
            overrides: &NO_OVERRIDES,
            ignored_optional: &[],
            catalogs: &NO_CATALOGS,
            picks_lowest: false,
            edits: edits_of(pnpm),
        }
    }

    /// The rows of a project: its section, and the version, of each dependency.
    fn rows(graph: &LockfileGraph, importer: &str) -> String {
        let Some(rows) = graph.importers.get(importer) else {
            return "gone".into();
        };
        let rows = rows.iter().map(|row| {
            let section = match row.dep_type {
                DepType::Production => "",
                DepType::Dev => "dev:",
                DepType::Optional => "optional:",
            };
            let range = row.specifier.as_deref().unwrap_or_default();
            format!("{section}{} {range}", row.dep_path)
        });
        rows.collect::<Vec<_>>().join(", ")
    }

    /// What the root asked for, what it asks for now, the releases of pnpm that edit the
    /// lockfile, and its rows then. `app` has every package but `gone` all along.
    #[test]
    fn a_change_is_an_edit_where_the_projects_pnpm_doesnt_resolve() {
        let app = json!({ "dependencies": {
            "a": "1.0.0", "c": "1.0.0", "leaf": "1.0.0", "above-y": "1.0.0", "needs-y": "1.0.0",
            "above-maybe": "1.0.0", "short": "1.0.0", "y": "1.0.0", "next": "1.0.0",
        } });
        let every = "11.22.0 11.28.7 11.28.12 12.0.0 12.15.0 12.20.0";
        let was = json!({ "x": "1.0.0" });
        for (what, before, after, releases, expected) in [
            (
                "another version that is there",
                json!({ "dependencies": was }),
                json!({ "dependencies": { "x": "1.1.0" } }),
                every,
                "x@1.1.0 1.1.0",
            ),
            (
                "a range takes the highest that is there",
                json!({ "dependencies": was }),
                json!({ "dependencies": { "x": "^1.0.0" } }),
                every,
                "x@1.1.0 ^1.0.0",
            ),
            (
                "a range that only the same version fits",
                json!({ "dependencies": was }),
                json!({ "dependencies": { "x": "~1.0.0" } }),
                every,
                "x@1.0.0 ~1.0.0",
            ),
            (
                "a version that isn't there",
                json!({ "dependencies": was }),
                json!({ "dependencies": { "x": "1.2.0" } }),
                "",
                "",
            ),
            (
                "a tag",
                json!({ "dependencies": was }),
                json!({ "dependencies": { "x": "latest" } }),
                "",
                "",
            ),
            (
                "one less",
                json!({ "dependencies": { "gone": "1.0.0", "x": "1.0.0" } }),
                json!({ "dependencies": was }),
                every,
                "x@1.0.0 1.0.0",
            ),
            (
                "one more that is there",
                json!({}),
                json!({ "devDependencies": { "leaf": "^1.0.0" } }),
                every,
                "dev:leaf@1.0.0 ^1.0.0",
            ),
            (
                "one more that isn't there",
                json!({ "dependencies": was }),
                json!({ "dependencies": { "x": "1.0.0", "other": "1.0.0" } }),
                "",
                "",
            ),
            (
                "one more that is there as an alias only",
                json!({ "dependencies": was }),
                json!({ "dependencies": { "x": "1.0.0", "short": "1.0.0" } }),
                "",
                "",
            ),
            (
                "another section",
                json!({ "devDependencies": was }),
                json!({ "optionalDependencies": was }),
                every,
                "optional:x@1.0.0 1.0.0",
            ),
            (
                "one more that some package has as a peer",
                json!({ "dependencies": was }),
                json!({ "dependencies": { "x": "1.0.0", "y": "1.0.0" } }),
                "11.22.0 12.0.0",
                "x@1.0.0 1.0.0, y@1.0.0 1.0.0",
            ),
            (
                "one more with a peer below it",
                json!({ "dependencies": was }),
                json!({ "dependencies": { "x": "1.0.0", "above-maybe": "1.0.0" } }),
                "11.22.0 11.28.7 12.0.0 12.15.0",
                "above-maybe@1.0.0 1.0.0, x@1.0.0 1.0.0",
            ),
            (
                "one more that has its peer bound",
                json!({ "dependencies": was }),
                json!({ "dependencies": { "x": "1.0.0", "needs-y": "1.0.0" } }),
                "",
                "",
            ),
            (
                "another range for one that has its peer bound",
                json!({ "dependencies": { "needs-y": "1.0.0" } }),
                json!({ "dependencies": { "needs-y": "~1.0.0" } }),
                "12.0.0 12.15.0 12.20.0",
                "needs-y@1.0.0(y@1.0.0) ~1.0.0",
            ),
            (
                "another version of one that has its peer bound",
                json!({ "dependencies": { "needs-y": "1.0.0" } }),
                json!({ "dependencies": { "needs-y": "1.1.0" } }),
                "",
                "",
            ),
            (
                "another version of what a peer is bound to",
                json!({ "dependencies": { "y": "1.0.0" } }),
                json!({ "dependencies": { "y": "1.1.0" } }),
                "",
                "",
            ),
            (
                "another version with a peer below it",
                json!({ "dependencies": { "later": "1.0.0" } }),
                json!({ "dependencies": { "later": "1.1.0" } }),
                "11.22.0 11.28.7 12.0.0 12.15.0",
                "later@1.1.0 1.1.0",
            ),
            (
                "one less that a peer is bound to",
                json!({ "dependencies": { "x": "1.0.0", "y": "1.0.0" } }),
                json!({ "dependencies": was }),
                "",
                "",
            ),
            (
                "one less above what a peer is bound to",
                json!({ "dependencies": { "x": "1.0.0", "above-y": "1.0.0" } }),
                json!({ "dependencies": was }),
                "11.22.0 11.28.7 12.0.0 12.15.0",
                "x@1.0.0 1.0.0",
            ),
            (
                "one less with a peer, which another package keeps",
                json!({ "dependencies": { "x": "1.0.0", "maybe": "1.0.0" } }),
                json!({ "dependencies": was }),
                "11.22.0 11.28.7 12.0.0 12.15.0",
                "x@1.0.0 1.0.0",
            ),
            (
                "a peer of its own",
                json!({ "dependencies": was }),
                json!({ "dependencies": { "x": "1.1.0" }, "peerDependencies": { "leaf": "1.0.0" } }),
                "",
                "",
            ),
            (
                "a peer of its own that it depends on",
                json!({ "dependencies": { "x": "1.0.0", "leaf": "1.0.0" } }),
                json!({
                    "dependencies": { "x": "1.1.0", "leaf": "1.0.0" },
                    "peerDependencies": { "leaf": "1.0.0" },
                }),
                every,
                "leaf@1.0.0 1.0.0, x@1.1.0 1.1.0",
            ),
        ] {
            let before = locked(&projects(&[(".", before), ("app", app.clone())]));
            let now = projects(&[(".", after), ("app", app.clone())]);
            for pnpm in RELEASES {
                let edited = before.edited(changes(&now, pnpm));
                let is_edit = releases.split(' ').any(|it| it == pnpm);
                assert_eq!(edited.is_some(), is_edit, "{what}, pnpm {pnpm}");
                let Some(graph) = edited else { continue };
                assert_eq!(rows(&graph, "."), expected, "{what}, pnpm {pnpm}");
                assert_eq!(rows(&graph, "app"), rows(&before, "app"), "{what}");
                assert_eq!(graph.packages["a@1.0.0"].dependencies["x"], "1.0.0");
                assert!(!graph.packages.contains_key("gone@1.0.0"), "{what}");
            }
        }
    }

    /// What the lockfile says beside the change, what the root asks for now, the releases of
    /// pnpm that edit the lockfile, and its rows then. The root had `x` and `gone`.
    #[test]
    fn a_change_needs_a_resolve_where_the_lockfile_leaves_a_choice() {
        type Say = fn(&mut LockfileGraph);
        /// Another copy of `leaf`, which `app` has.
        fn copy(graph: &mut LockfileGraph, key: &str) {
            let mut copy = graph.packages["leaf@1.0.0"].clone();
            copy.dep_path = key.to_string();
            copy.peer_dependencies.insert("y".into(), "*".into());
            graph.packages.insert(key.to_string(), copy);
            let rows = graph.importers.get_mut("app").unwrap();
            let row = rows.iter_mut().find(|row| row.name == "leaf");
            row.unwrap().dep_path = key.to_string();
        }
        let more = json!({ "dependencies": { "x": "1.0.0", "leaf": "^1.0.0" } });
        let less = json!({ "dependencies": { "x": "1.0.0" } });
        let every = "11.22.0 11.28.7 11.28.12 12.0.0 12.15.0 12.20.0";
        let added = "leaf@1.0.0 ^1.0.0, x@1.0.0 1.0.0";
        let says: [(&str, Say, &Value, &str, &str); 8] = [
            ("nothing", |_| {}, &more, every, added),
            (
                "when it was published",
                |graph| _ = graph.times.insert("leaf@1.0.0".into(), "2026".into()),
                &more,
                every,
                added,
            ),
            (
                "when others were published",
                |graph| _ = graph.times.insert("x@1.0.0".into(), "2026".into()),
                &more,
                "",
                "",
            ),
            (
                "that it is patched",
                |graph| {
                    let patches = &mut graph.patched_dependencies;
                    patches.insert("leaf@1.0.0".into(), "leaf.patch".into());
                },
                &more,
                "12.0.0 12.15.0 12.20.0",
                added,
            ),
            (
                "a copy that has a peer bound",
                |graph| copy(graph, "leaf@1.0.0(y@1.0.0)"),
                &more,
                "",
                "",
            ),
            (
                "it as an alias only",
                |graph| _ = graph.packages.remove("leaf@1.0.0"),
                &more,
                "",
                "",
            ),
            (
                "that the root goes without it",
                |graph| {
                    let skipped = [("leaf".to_string(), "^1.0.0".to_string())].into();
                    graph.skipped_optional_dependencies = [(".".to_string(), skipped)].into();
                },
                &more,
                every,
                "x@1.0.0 1.0.0",
            ),
            (
                "peers that are a hash",
                |graph| copy(graph, "leaf@1.0.0(0f3c9a)"),
                &less,
                "",
                "",
            ),
        ];
        let had = json!({ "dependencies": { "x": "1.0.0", "gone": "1.0.0" } });
        let mut app =
            json!({ "dependencies": { "c": "1.0.0", "leaf": "1.0.0", "short": "1.0.0" } });
        let had = projects(&[(".", had), ("app", app.clone())]);
        for (what, say, root, releases, expected) in says {
            let mut before = locked(&had);
            say(&mut before);
            let now = projects(&[(".", root.clone()), ("app", app.clone())]);
            for pnpm in RELEASES {
                let rows = before.edited(changes(&now, pnpm)).map(|it| rows(&it, "."));
                let is_edit = releases.split(' ').any(|it| it == pnpm);
                let expected = is_edit.then_some(expected);
                assert_eq!(rows.as_deref(), expected, "{what}, pnpm {pnpm}");
            }
        }
        let wider = json!({ "dependencies": { "x": "^1.0.0" } });
        for (root, expected) in [(&more, Some(added)), (&wider, None)] {
            let now = projects(&[(".", root.clone()), ("app", app.clone())]);
            let changes = Changes {
                picks_lowest: true,
                ..changes(&now, "12.30.1")
            };
            let rows = locked(&had).edited(changes).map(|it| rows(&it, "."));
            assert_eq!(rows.as_deref(), expected, "the lowest for {root}");
        }
        app["name"] = "leaf".into();
        let now = projects(&[(".", more.clone()), ("app", app)]);
        assert!(locked(&had).edited(changes(&now, "12.30.1")).is_none());
    }

    #[test]
    fn a_project_comes_and_goes_with_an_edit() {
        let one = json!({ "dependencies": { "a": "1.0.0" } });
        let two = json!({ "dependencies": { "x": "1.0.0" } });
        let linking = json!({ "dependencies": { "a": "1.0.0", "app": "workspace:*" } });
        let app = json!({ "name": "app", "dependencies": { "gone": "1.0.0" } });
        let bound = json!({ "dependencies": { "needs-y": "1.0.0", "y": "1.0.0" } });
        let peer = json!({ "dependencies": { "y": "1.0.0" } });
        for (before, after, expected) in [
            (vec![&one], vec![&one, &two], Some("x@1.0.0 1.0.0")),
            (vec![&one, &app], vec![&one], Some("gone")),
            (vec![&one, &app], vec![&one, &two], Some("x@1.0.0 1.0.0")),
            (vec![&bound], vec![&bound, &peer], Some("y@1.0.0 1.0.0")),
            (vec![&one], vec![&one, &app], None),
            (vec![&linking, &app], vec![&linking], None),
            (vec![&one, &app], vec![&linking, &app], None),
        ] {
            let paths = [".", "app"];
            let named = |all: &[&Value]| {
                let all = paths.iter().zip(all);
                projects(
                    &all.map(|(path, it)| (*path, (*it).clone()))
                        .collect::<Vec<_>>(),
                )
            };
            let (before, now) = (locked(&named(&before)), named(&after));
            let edited = before.edited(changes(&now, "12.30.1"));
            let rows = edited.map(|graph| rows(&graph, "app"));
            assert_eq!(rows.as_deref(), expected, "{after:?}");
        }
        // One without dependencies leaves no row behind, but it is gone all the same.
        let before = locked(&projects(&[(".", one.clone()), ("app", json!({}))]));
        let now = projects(&[(".", one)]);
        let edited = before.edited(changes(&now, "12.30.1")).unwrap();
        assert_eq!(edited.importers.keys().collect::<Vec<_>>(), ["."]);
    }

    #[test]
    fn a_project_without_dependencies_moves_nothing() {
        let was = json!({ "dependencies": { "x": "1.0.0" } });
        let raised = json!({ "dependencies": { "x": "1.1.0" } });
        let other = json!({ "dependencies": { "c": "1.0.0" } });
        let before = locked(&projects(&[(".", was.clone()), ("other", other.clone())]));
        for (pnpm, alone, beside) in [
            ("11.22.0", Some(""), Some("")),
            // Alone it is no change for that pnpm, and Nub lists it.
            ("12.22.0", Some(""), None),
            ("12.23.0", Some(""), Some("")),
        ] {
            for (root, expected) in [(&was, alone), (&raised, beside)] {
                let all = [
                    (".", root.clone()),
                    ("bare", json!({})),
                    ("other", other.clone()),
                ];
                let now = projects(&all);
                let edited = before.edited(changes(&now, pnpm));
                let rows = edited.map(|graph| rows(&graph, "bare"));
                assert_eq!(rows.as_deref(), expected, "pnpm {pnpm}, {root}");
            }
        }
    }

    #[test]
    fn an_override_of_a_projects_own_dependency_needs_a_resolve_before_12_27() {
        let deps = |x: &str, leaf: &str| json!({ "dependencies": { "x": x, "leaf": leaf } });
        let app = json!({ "dependencies": { "c": "1.0.0" } });
        let before = locked(&projects(&[
            (".", deps("1.0.0", "1.0.0")),
            ("app", app.clone()),
        ]));
        let now = projects(&[(".", deps("1.1.0", "^1.0.0")), ("app", app)]);
        let overrides = OverrideMap::from([("leaf".to_string(), "1.0.0".to_string())]);
        for (pnpm, expected) in [
            ("11.22.0", Some("leaf@1.0.0 1.0.0, x@1.1.0 1.1.0")),
            ("12.26.0", None),
            ("12.27.0", Some("leaf@1.0.0 1.0.0, x@1.1.0 1.1.0")),
        ] {
            let changes = Changes {
                overrides: &overrides,
                ..changes(&now, pnpm)
            };
            let rows = before.edited(changes).map(|graph| rows(&graph, "."));
            assert_eq!(rows.as_deref(), expected, "pnpm {pnpm}");
        }
    }

    #[test]
    fn an_unchanged_lockfile_is_the_same_one() {
        let now = projects(&[(".", json!({ "dependencies": { "a": "1.0.0" } }))]);
        let before = locked(&now);
        let edited = before.edited(changes(&now, "12.30.1"));
        assert!(matches!(edited, Some(Cow::Borrowed(_))));
    }

    #[test]
    fn a_catalogs_range_can_change_while_its_version_fits() {
        let before = json!({ "dependencies": { "x": "1.0.0", "leaf": "catalog:" } });
        let changed = json!({ "dependencies": { "x": "1.1.0", "leaf": "catalog:" } });
        let app = json!({ "dependencies": { "c": "1.0.0" } });
        let catalogs = |range: &str| {
            let entry = BTreeMap::from([("leaf".to_string(), range.to_string())]);
            BTreeMap::from([("default".to_string(), entry)])
        };
        let mut graph = locked(&projects(&[(".", before.clone()), ("app", app.clone())]));
        let entry = CatalogEntry {
            specifier: "1.0.0".into(),
            version: "1.0.0".into(),
        };
        let entries = BTreeMap::from([("leaf".to_string(), entry)]);
        graph.catalogs.insert("default".into(), entries);
        for (now, range, override_of_c, releases) in [
            (&before, "~1.0.0", "1.0.0", "11.28.7 11.29.1 12.30.1"),
            (&before, "~1.0.0", "catalog:", ""),
            (&changed, "~1.0.0", "1.0.0", "11.28.7 11.29.1"),
            (&before, "1.1.0", "1.0.0", ""),
        ] {
            let overrides = OverrideMap::from([("c".to_string(), override_of_c.to_string())]);
            let now = projects(&[(".", now.clone()), ("app", app.clone())]);
            let catalogs = catalogs(range);
            for pnpm in ["11.28.7", "11.29.1", "12.30.1"] {
                let changes = Changes {
                    overrides: &overrides,
                    catalogs: &catalogs,
                    ..changes(&now, pnpm)
                };
                let edited = graph.edited(changes);
                let specifier = edited.map(|it| it.catalogs["default"]["leaf"].specifier.clone());
                let is_edit = releases.split(' ').any(|it| it == pnpm);
                assert_eq!(specifier.as_deref(), is_edit.then_some(range), "{pnpm}");
            }
        }
        // The entry goes with the last project that takes it.
        let now = projects(&[
            (".", json!({ "dependencies": { "x": "1.0.0" } })),
            ("app", app),
        ]);
        let edited = graph.edited(changes(&now, "12.30.1")).unwrap();
        assert!(edited.catalogs.is_empty(), "{:?}", edited.catalogs);
    }

    #[test]
    fn an_optional_dependency_that_is_ignored_now_is_cut() {
        let now = projects(&[(
            ".",
            json!({
                "dependencies": { "a": "1.0.0" },
                "optionalDependencies": { "gone": "1.0.0" },
            }),
        )]);
        let mut before = locked(&now);
        let ignoring = |names: &[&str]| names.iter().map(|it| it.to_string()).collect::<Vec<_>>();
        let edited = |before: &LockfileGraph, names: &[&str]| {
            let changes = Changes {
                ignored_optional: &ignoring(names),
                ..changes(&now, "12.30.1")
            };
            let graph = before.edited(changes)?.into_owned();
            Some((rows(&graph, "."), graph.packages.contains_key("gone@1.0.0")))
        };
        let cut = Some(("a@1.0.0 1.0.0".to_string(), false));
        assert_eq!(edited(&before, &["gone"]), cut);
        assert_eq!(edited(&before, &["g*"]), None);
        before.ignored_optional_dependencies = ["other".to_string()].into();
        assert_eq!(edited(&before, &["gone"]), None);
    }
}
