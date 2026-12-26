//! What a lockfile converted from another package manager's records of the project's
//! dependencies and overrides, and of a package from git or an archive.

use crate::local_source::{
    is_declared_source, is_non_registry_specifier, resolve_git_source, resolve_remote_tarball,
};
use crate::locked_commits::HeldCommit;
use crate::resolve::attach_integrity_to_git_source;
use crate::semver_util::version_satisfies;
use crate::{Error, LocalManifest, Resolver};
use aube_lockfile::{
    DirectDep, GitSource, LocalSource, LockedPackage, LockfileGraph, LockfileKind,
    SectionPrecedence,
};
use aube_manifest::PackageJson;
use aube_registry::client::RegistryClient;
use aube_util::overrides::{Declared, OverrideRule, OverrideSelection, Section, Segment, compile};
use aube_workspace::Members;
use std::collections::{BTreeMap, BTreeSet};

/// Where a resolve has `package` from, which a lockfile has locked to a commit or the address
/// of an archive, and its manifest. It is the same commit or archive, by the hash if the
/// lockfile has one of it. `None` for a package from elsewhere.
///
/// `with_hash` is for a lockfile that needs the hash of a commit's archive too. Without it,
/// the archive that Bun installed is enough.
pub async fn read_locked_source(
    package: &LockedPackage,
    with_hash: bool,
    shallow_hosts: &[String],
    client: &RegistryClient,
) -> Result<Option<(LocalSource, LocalManifest)>, Error> {
    let name = &package.name;
    let bun_integrity = package.bun_archive_integrity().map(str::to_string);
    let git = match &package.local_source {
        Some(LocalSource::Git(git)) => GitSource {
            // Any other hash there is of something else.
            integrity: git
                .integrity
                .clone()
                .filter(|_| git.is_hashed() && bun_integrity.is_none()),
            ..git.clone()
        },
        Some(LocalSource::RemoteTarball(archive)) => match archive.as_hosted_git_source() {
            Some(git) => git,
            None => {
                let read = resolve_remote_tarball(name, archive, client).await;
                return read.map(Some);
            }
        },
        _ => return Ok(None),
    };
    let held = HeldCommit {
        id: git.resolved.clone(),
        bun_integrity,
        in_bun_lock: !with_hash,
    };
    let shallow = aube_store::git_host_in_list(&git.url, shallow_hosts);
    let read = resolve_git_source(name, &git, Some(&held), shallow, client, |_| None);
    let (mut source, manifest, integrity) = read.await?;
    attach_integrity_to_git_source(&mut source, integrity.as_deref());
    Ok(Some((source, manifest)))
}

/// A dependency in a lockfile: who asks for it, with what range, and what it got.
struct Edge<'a> {
    asker: (&'a str, &'a str),
    section: Section,
    range: Option<&'a str>,
    locked: &'a LockedPackage,
}

/// The dependencies on `name` of the packages in `graph` and of `projects`, without those
/// that a copy in the package's own tarball meets.
fn edges_to<'a>(
    graph: &'a LockfileGraph,
    projects: &'a [(String, PackageJson)],
    name: &str,
) -> Vec<Edge<'a>> {
    let askers = graph.packages.values().filter(|asker| !asker.ships(name));
    let packages = askers.filter_map(|asker| {
        Some(Edge {
            asker: (&asker.name, &asker.version),
            section: asker.section_of(name),
            range: asker.declared_dependencies.get(name).map(String::as_str),
            locked: graph.dependency(asker, name)?,
        })
    });
    let direct = projects.iter().flat_map(|(path, manifest)| {
        let asker = [&manifest.name, &manifest.version];
        let [project, version] = asker.map(|it| it.as_deref().unwrap_or_default());
        let deps = graph.importers.get(path).into_iter().flatten();
        deps.filter(|dep| dep.name == name).filter_map(move |dep| {
            Some(Edge {
                asker: (project, version),
                section: dep.dep_type.into(),
                range: dep.specifier.as_deref(),
                locked: graph.packages.get(&dep.dep_path)?,
            })
        })
    });
    packages.chain(direct).collect()
}

impl Resolver {
    /// Whether `locked` is what the override value `value` asks for. `-` asks for nothing.
    fn answers(&self, graph: &LockfileGraph, locked: &LockedPackage, value: &str) -> bool {
        if value == "-" {
            return false;
        }
        let value = &self.with_path_protocol(value.to_string());
        if locked.local_source.is_none()
            && let Some((package, version)) = self.archived_version(&locked.name, value)
        {
            return locked.registry_name() == package && locked.version == version;
        }
        if is_non_registry_specifier(value) {
            let root = &self.project_root;
            let asked = LocalSource::declared(value, root, root);
            let both = locked.local_source.as_ref().zip(asked);
            return both
                .is_some_and(|(held, asked)| is_declared_source(&held.rebase(root, root), &asked));
        }
        graph.may_be_pick(locked, value)
    }

    /// Whether `graph` locks what `rules`, the overrides of the package `name`, pick.
    fn follows(
        &self,
        graph: &LockfileGraph,
        projects: &[(String, PackageJson)],
        name: &str,
        rules: &[&OverrideRule],
    ) -> bool {
        let edges = edges_to(graph, projects, name);
        let within = |segment: &Segment, version: &str| {
            let range = segment.version_req.as_deref();
            range.is_none_or(|range| version_satisfies(version, range))
        };
        // Which dependencies are further below a package takes a walk from every project.
        // So what such a rule asks for may be what any of them got, and will do for each.
        let (near, far): (Vec<&OverrideRule>, Vec<_>) = rules
            .iter()
            .copied()
            .filter(|rule| rule.replacement.is_some())
            .partition(|rule| rule.block.is_empty() && rule.parents.len() < 2);
        fn parent(rule: &OverrideRule) -> Option<&Segment> {
            rule.parents.first().filter(|it| !it.is_wildcard())
        }
        let claims = |rule: &OverrideRule, edge: &Edge| {
            let section = Some(edge.section);
            parent(rule).is_none_or(|it| it.names(edge.asker.0) && within(it, edge.asker.1))
                && rule.names(name, section)
                && match edge.range {
                    Some(range) => {
                        let declared = Declared::new(name, range, section);
                        self.override_selection.claims(rule, declared)
                    }
                    None => within(&rule.target, &edge.locked.version),
                }
        };
        let gives = |rule: &&OverrideRule, edge: &Edge| {
            let value = rule.replacement.as_deref();
            value.is_some_and(|value| self.answers(graph, edge.locked, value))
        };
        let answered = |edge: &Edge| {
            let mut deciding: Vec<_> = near.iter().filter(|rule| claims(rule, edge)).collect();
            // One for a parent goes before one for every dependent.
            if deciding.iter().any(|rule| parent(rule).is_some()) {
                deciding.retain(|rule| parent(rule).is_some());
            }
            deciding.is_empty()
                || deciding
                    .into_iter()
                    .chain(&far)
                    .any(|rule| gives(rule, edge))
        };
        let given = |edge: &Edge| near.iter().chain(&far).any(|rule| gives(rule, edge));
        let reached = far.is_empty() || edges.is_empty() || edges.iter().any(given);
        reached && edges.iter().all(answered)
    }

    /// Give each dependency of `projects` in `graph`, read from another format, the one row
    /// that a lockfile of `kind` has for it, from the section that its package manager
    /// installs. A `bun.lock` has a row for each section that declares the dependency, npm
    /// prefers another one than pnpm, and takes the root's link to a project for a
    /// production dependency whatever declares it.
    ///
    /// The version of one section stays if it fits the range of the other. Otherwise the row
    /// does, and a frozen install refuses the lockfile.
    pub fn record_sections(
        &self,
        graph: &mut LockfileGraph,
        kind: LockfileKind,
        projects: &[(String, PackageJson)],
    ) {
        // The writer of a `bun.lock` goes by the manifests.
        if kind == LockfileKind::Bun {
            return;
        }
        let precedence = SectionPrecedence::of(kind);
        for (path, manifest) in projects {
            let Some(mut deps) = graph.importers.remove(path) else {
                continue;
            };
            let ignored = Default::default();
            let precedence = precedence.for_importer(path);
            // The writer of npm's lockfile installs every project in every mode, whatever
            // section the root's link to it is from.
            let declared =
                aube_lockfile::declared_dependencies(manifest, &ignored, precedence, |_| false);
            let declared: BTreeMap<_, _> = declared.map(|it| (it.name, it)).collect();
            let is_installed = |dep: &DirectDep| {
                let declared = declared.get(&dep.name);
                declared.is_some_and(|it| it.dep_type == dep.dep_type)
            };
            deps.sort_by_key(|dep| (dep.name.clone(), !is_installed(dep)));
            deps.dedup_by(|dep, kept| dep.name == kept.name);
            for dep in deps.iter_mut().filter(|dep| !is_installed(dep)) {
                let Some(declared) = declared.get(&dep.name) else {
                    continue;
                };
                let catalog = self.resolve_catalog_spec(&dep.name, declared.range);
                let catalog = catalog.ok().flatten();
                let range = catalog.as_ref().map_or(declared.range, |(_, range)| range);
                let locked = graph.packages.get(&dep.dep_path);
                if dep.specifier.as_ref().is_none_or(|it| it == declared.range)
                    || locked.is_some_and(|locked| self.answers(graph, locked, range))
                {
                    dep.dep_type = declared.dep_type;
                    dep.specifier = Some(declared.range.clone());
                }
            }
            graph.importers.insert(path.clone(), deps);
        }
    }

    /// Record in `graph`, read from another format for one of `kind`, the overrides in
    /// force now, those of `projects`' new package manager.
    ///
    /// The locked versions don't follow one that the package manager before didn't
    /// read. It stays out, so that a frozen install refuses the lockfile rather than
    /// taking it for up to date. Returns the keys of those. What `graph` has recorded
    /// itself, it follows.
    ///
    /// pnpm's format has an override's value as the specifier of a direct dependency it
    /// decides, every other what the project declares. One that is neither shows that
    /// the lockfile was out of date before, and stays. So does the value of an override
    /// that is still in force, whatever version is locked.
    pub fn record_overrides(
        &self,
        graph: &mut LockfileGraph,
        kind: LockfileKind,
        projects: &[(String, PackageJson)],
    ) -> Vec<String> {
        let mut recorded = self.recorded_overrides();
        let rules = compile(&recorded);
        let before = compile(&graph.overrides);
        let locked = graph.packages.values();
        let names: BTreeSet<&String> = locked.map(|package| &package.name).collect();
        let unmet: Vec<&String> = names
            .into_iter()
            .filter(|name| {
                let of_name = |rule: &&OverrideRule| rule.target.names(name);
                let now: Vec<_> = rules.iter().filter(of_name).collect();
                let had = before.iter().filter(of_name);
                !had.eq(now.iter().copied()) && !self.follows(graph, projects, name, &now)
            })
            .collect();
        let unmet: Vec<String> = rules
            .iter()
            .filter(|rule| unmet.iter().any(|name| rule.target.names(name)))
            .map(|rule| rule.raw_key.clone())
            .filter(|key| !key.is_empty())
            .collect();
        recorded.retain(|key, _| !unmet.contains(key));
        graph.overrides = recorded;

        let keeps_values = matches!(kind, LockfileKind::Aube | LockfileKind::Pnpm);
        let precedence = SectionPrecedence::of(kind);
        let blocks = self.project_blocks(projects, &Members::new(projects, "."));
        for (path, manifest) in projects {
            let (none, ignored) = Default::default();
            let blocks = blocks.get(path).unwrap_or(&none);
            let precedence = precedence.for_importer(path);
            let declared: BTreeMap<_, _> =
                aube_lockfile::declared_dependencies(manifest, &ignored, precedence, |_| false)
                    .map(|dep| (dep.name, dep.range))
                    .collect();
            let mut deps = graph.importers.remove(path).unwrap_or_default();
            for dep in &mut deps {
                let declared = declared.get(&dep.name).copied();
                let Some(declared) = declared.or_else(|| manifest.peer_dependencies.get(&dep.name))
                else {
                    continue;
                };
                // A lockfile of Yarn 2 and later is read without one.
                let specifier = dep.specifier.get_or_insert_with(|| declared.clone());
                let recorded = specifier.clone();
                // Whichever pnpm wrote it.
                let records = |value: &str| {
                    let mut all = OverrideSelection::ALL.iter();
                    all.any(|pnpm| pnpm.records(&recorded, value, path))
                };
                let is_value = |rule: &OverrideRule| {
                    let value = rule.replacement.as_deref();
                    rule.target.names(&dep.name) && value.is_some_and(records)
                };
                if before.iter().any(is_value) {
                    specifier.clone_from(declared);
                }
                if keeps_values
                    && specifier == declared
                    && let Some(value) =
                        self.override_of((path, manifest), blocks, &dep.name, declared)
                {
                    let catalog = self.resolve_catalog_spec(&dep.name, value).ok().flatten();
                    let range = catalog.as_ref().map_or(value, |(_, range)| range);
                    let locked = graph.packages.get(&dep.dep_path);
                    let stays = recorded != *declared && records(value);
                    if stays || locked.is_some_and(|locked| self.answers(graph, locked, range)) {
                        *specifier = self.override_specifier(range, path);
                    }
                }
            }
            graph.importers.insert(path.clone(), deps);
        }
        unmet
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_lockfile_follows_an_override_where_every_dependency_it_claims_got_its_value() {
        let package = |name: &str, version: &str, leaf: Option<(&str, &str)>| {
            let (declared, locked) = leaf.unzip();
            let edge = |to: Option<&str>| to.map(|to| ("leaf".to_string(), to.to_string()));
            let package = LockedPackage {
                name: name.into(),
                version: version.into(),
                dependencies: edge(locked).into_iter().collect(),
                declared_dependencies: edge(declared).into_iter().collect(),
                ..Default::default()
            };
            (format!("{name}@{version}"), package)
        };
        let shipping = |name: &str, bundle: &dyn Fn(&mut LockedPackage)| {
            let (key, mut package) = package(name, "1.0.0", Some(("^9.0.0", "3.0.0")));
            bundle(&mut package);
            (key, package)
        };
        let graph = LockfileGraph {
            packages: BTreeMap::from([
                package("one", "1.0.0", Some(("^1.0.0", "2.0.0"))),
                package("two", "1.0.0", Some(("^3.0.0", "3.0.0"))),
                package("three", "1.0.0", None),
                shipping("four", &|it| it.bundled_dependencies.push("leaf".into())),
                shipping("five", &|it| {
                    it.bun_bundled.push(aube_lockfile::BunBundled {
                        path: vec!["leaf".into()],
                        package: "leaf@3.0.0".into(),
                        entry: serde_json::Value::Null,
                    });
                }),
                package("leaf", "2.0.0", None),
                package("leaf", "3.0.0", None),
            ]),
            ..Default::default()
        };
        let registry = aube_registry::client::RegistryClient::new("http://127.0.0.1:1/");
        let resolver = Resolver::new(std::sync::Arc::new(registry));
        for (overrides, expected) in [
            (&[("leaf", "2.0.0")][..], false),
            (&[("leaf", ">=2.0.0")], true),
            (&[("leaf", "latest")], true),
            (&[("leaf", "file:../leaf")], false),
            (&[("leaf", "npm:other@2.0.0")], false),
            (&[("leaf", "-")], false),
            (&[("three>leaf", "-")], true),
            (&[("one>leaf", "2.0.0")], true),
            (&[("two>leaf", "2.0.0")], false),
            (&[("two@^2>leaf", "2.0.0")], true),
            (&[("leaf@^1", "2.0.0")], true),
            (&[("leaf@^3", "2.0.0")], false),
            (&[("leaf@^9", "2.0.0")], true),
            (&[("four>leaf", "2.0.0")], true),
            (&[("five>leaf", "2.0.0")], true),
            (&[("two>**>leaf", "3.0.0")], true),
            (&[("two>**>leaf", "1.0.0")], false),
            (&[("three>**>gone", "1.0.0")], true),
            (&[("one>leaf", "2.0.0"), ("two>leaf", "3.0.0")], true),
            (&[("one>leaf", "3.0.0"), ("two>leaf", "2.0.0")], false),
            (&[("leaf", "3.0.0"), ("one>leaf", "2.0.0")], true),
            (&[("leaf", ">=2.0.0"), ("two>leaf", "2.0.0")], false),
            (&[("leaf", "2.0.0"), ("two>**>leaf", "3.0.0")], true),
        ] {
            let raw = overrides.iter();
            let raw = raw.map(|(selector, value)| (selector.to_string(), value.to_string()));
            let rules = compile(&raw.collect());
            let of_target: Vec<_> = rules.iter().filter(|it| !it.raw_key.is_empty()).collect();
            let name = &of_target[0].target.name;
            let got = resolver.follows(&graph, &[], name, &of_target);
            assert_eq!(got, expected, "{overrides:?}");
        }
    }
}
