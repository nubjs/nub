//! The commits a lockfile holds for git dependencies, and what each dependency
//! asked for when its commit was locked.
//!
//! A branch, a tag or a semver range names no commit, so asking the repository again
//! leads to whatever it is at by now. A dependency keeps its commit until an update
//! lets it go or it asks for something else.

use crate::local_source::{
    git_source, same_git_request, same_repository, source_matches_declaration,
};
use crate::override_rule::{self, Above, OverrideRule};
use aube_lockfile::{LocalSource, LockedPackage, LockfileGraph, git_commits_match, without_peers};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

#[derive(Default)]
pub(crate) struct LockedCommits {
    /// By importer and dependency name.
    direct: BTreeMap<(String, String), LockedCommit>,
    /// By dependency name, with the package that has the dependency.
    transitive: BTreeMap<String, Vec<(Dependent, LockedCommit)>>,
    /// The overrides in force at the time, or `None` for npm's lockfile, which does
    /// not record them.
    overrides: Option<Vec<OverrideRule>>,
}

/// A package as the lockfile has it.
struct Dependent {
    /// Its key, less its peers.
    key: String,
    source: Option<LocalSource>,
}

impl Dependent {
    /// Whether this is `pkg`, a git one perhaps `at_any_commit`. A git package counts by
    /// its repository and directory: npm's and Bun's lockfiles give it another source,
    /// and so another key, than a resolve does.
    fn is(&self, pkg: &LockedPackage, at_any_commit: bool) -> bool {
        let sources = self.source.as_ref().zip(pkg.local_source.as_ref());
        let same = sources.and_then(|(held, now)| same_git_package(held, now, at_any_commit));
        same.unwrap_or_else(|| self.key == without_peers(&pkg.dep_path))
    }
}

/// Whether two git sources are one package, or `None` unless they are git sources.
fn same_git_package(a: &LocalSource, b: &LocalSource, at_any_commit: bool) -> Option<bool> {
    let (a, b) = (git_source(a)?, git_source(b)?);
    Some(
        same_repository(&a.url, &b.url)
            && a.subpath == b.subpath
            && (at_any_commit || git_commits_match(&a.resolved, &b.resolved)),
    )
}

/// Whether two sources are the same files: one commit, or one archive. The address stands for
/// an archive that Bun or npm locked without a checksum, as it does in an install.
pub(crate) fn same_files(a: &LocalSource, b: &LocalSource) -> bool {
    same_git_package(a, b, false).unwrap_or_else(|| match (a, b) {
        (LocalSource::RemoteTarball(a), LocalSource::RemoteTarball(b)) => {
            let unknown = a.integrity.is_empty() || b.integrity.is_empty();
            a.url == b.url && (unknown || a.integrity == b.integrity)
        }
        _ => a == b,
    })
}

/// Whether the lockfile's `held` is the package that this resolve has as `now`.
pub(crate) fn same_package(held: &LockedPackage, now: &LockedPackage) -> bool {
    let dependent = Dependent {
        key: without_peers(&held.dep_path).to_string(),
        source: held.local_source.clone(),
    };
    dependent.is(now, false)
}

/// Whether a dependency on `range` asks for `held`, a commit or an archive, which the lockfile
/// has for one on `asked`. pnpm's lockfile doesn't say that for a package's dependency, whose
/// version stands for it.
pub(crate) fn asks_for_held(held: &LocalSource, asked: Option<&String>, range: &str) -> bool {
    let is_fixed = match held {
        LocalSource::Git(git) => !git.resolved.is_empty(),
        LocalSource::RemoteTarball(_) => true,
        _ => false,
    };
    let asks_the_same = |asked: &String| asked == range || same_git_request(asked, range);
    is_fixed
        && (range == held.specifier()
            || source_matches_declaration(held, range) && asked.is_none_or(asks_the_same))
}

struct LockedCommit {
    held: LocalSource,
    commit: HeldCommit,
    /// The range that led to it, where the lockfile keeps one. pnpm's keeps none for
    /// a dependency of a package, whose own version or commit stands for it.
    asked: Option<String>,
}

/// What a lockfile pins a git dependency to.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct HeldCommit {
    /// The commit. Bun's lockfile has the first digits of it, or of an annotated tag's id.
    pub id: String,
    /// The hash that Bun's lockfile, or one made from it, has of Bun's archive.
    pub bun_integrity: Option<String>,
    /// Whether the lockfile is Bun's, which has no hash of another archive.
    pub in_bun_lock: bool,
}

/// A git dependency as a resolve comes to it.
pub(crate) struct GitDependency<'a> {
    pub importer: &'a str,
    /// The package that has it; `None` for a direct dependency.
    pub parent: Option<&'a LockedPackage>,
    pub name: &'a str,
    pub range: &'a str,
    /// Whether an override wrote `range`.
    pub overridden: bool,
    /// The overrides now in force.
    pub overrides: &'a [OverrideRule],
    pub above: Above<'a>,
}

impl LockedCommits {
    pub(crate) fn new(graph: &LockfileGraph, records_overrides: bool) -> Self {
        let commit = |source: &LocalSource| {
            let commit = git_source(source)?.resolved;
            (!commit.is_empty()).then_some(commit)
        };
        let locked = |key: &str, asked: Option<&String>| {
            let pkg = graph.packages.get(key)?;
            let held = pkg.local_source.as_ref()?;
            Some(LockedCommit {
                held: held.clone(),
                commit: HeldCommit {
                    id: commit(held)?,
                    bun_integrity: pkg.bun_archive_integrity().map(str::to_string),
                    in_bun_lock: pkg.has_bun_github_address(),
                },
                asked: asked.cloned(),
            })
        };
        let from_git: BTreeSet<&str> = graph
            .packages
            .values()
            .filter(|pkg| pkg.local_source.as_ref().and_then(commit).is_some())
            .map(|pkg| pkg.name.as_str())
            .collect();
        if from_git.is_empty() {
            return Self::default();
        }
        let mut direct = BTreeMap::new();
        for (importer, deps) in &graph.importers {
            for dep in deps {
                let cataloged = dep.specifier.as_ref().and_then(|specifier| {
                    let catalog = match specifier.strip_prefix("catalog:")? {
                        "" => "default",
                        name => name,
                    };
                    Some(&graph.catalogs.get(catalog)?.get(&dep.name)?.specifier)
                });
                let asked = cataloged.or(dep.specifier.as_ref());
                if let Some(locked) = locked(&dep.dep_path, asked) {
                    direct.insert((importer.clone(), dep.name.clone()), locked);
                }
            }
        }
        let mut transitive: BTreeMap<_, Vec<_>> = BTreeMap::new();
        for (key, pkg) in &graph.packages {
            let edges = pkg.dependencies.iter().chain(&pkg.optional_dependencies);
            for (name, edge) in edges.filter(|(name, _)| from_git.contains(name.as_str())) {
                if let Some(target) = graph.edge_target(name, edge)
                    && let Some(locked) = locked(&target, pkg.declared_dependencies.get(name))
                {
                    let dependent = Dependent {
                        key: without_peers(key).to_string(),
                        source: pkg.local_source.clone(),
                    };
                    let held = transitive.entry(name.clone()).or_default();
                    held.push((dependent, locked));
                }
            }
        }
        Self {
            direct,
            transitive,
            overrides: records_overrides.then(|| override_rule::compile(&graph.overrides)),
        }
    }

    /// The commit the lockfile holds for `now`, if that asks for what it asked then:
    /// the same branch, tag or range of the same repository, however that is spelled,
    /// under the same overrides.
    pub(crate) fn find(&self, now: &GitDependency<'_>) -> Option<&HeldCommit> {
        let locked = match now.parent {
            None => {
                let key = (now.importer.to_string(), now.name.to_string());
                self.direct.get(&key)?
            }
            Some(parent) => {
                // npm leaves what a git package brings alone when the package moves.
                let in_npm = self.overrides.is_none();
                let mut held = self.transitive.get(now.name)?.iter();
                &held.find(|(dependent, _)| dependent.is(parent, in_npm))?.1
            }
        };
        let same_request = |asked: &String| same_git_request(asked, now.range);
        let frames = override_rule::ancestor_frames(now.above.parents);
        let claims = |rule: &&OverrideRule| rule.claims(now.name, &frames, now.above.blocks);
        let same = match &self.overrides {
            Some(then)
                if !then
                    .iter()
                    .filter(claims)
                    .eq(now.overrides.iter().filter(claims)) =>
            {
                false
            }
            // The override asks what it asked then, whatever the package declares.
            Some(_) if now.overridden => true,
            // As npm does, take an override of a registry range to be the one that led
            // to this commit, and compare that of a git spec with the spec itself.
            None if now.overridden => locked
                .asked
                .as_ref()
                .filter(|asked| {
                    let asked = LocalSource::parse(asked, Path::new(""));
                    asked.is_some_and(|asked| git_source(&asked).is_some())
                })
                .is_none_or(same_request),
            _ => locked.asked.as_ref().is_none_or(same_request),
        };
        (same && source_matches_declaration(&locked.held, now.range)).then_some(&locked.commit)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use aube_lockfile::{CatalogEntry, DepType, DirectDep, GitSource, RemoteTarballSource};
    use aube_util::overrides::{Blocks, OverrideMap};

    const COMMIT: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const PROJECT: Above<'static> = Above {
        parents: &[],
        blocks: &Blocks::NONE,
    };

    fn from_github(name: &str) -> LockedPackage {
        let source = LocalSource::RemoteTarball(RemoteTarballSource {
            url: format!("https://codeload.github.com/acme/{name}/tar.gz/{COMMIT}"),
            integrity: String::new(),
            git_hosted: true,
        });
        LockedPackage {
            name: name.into(),
            version: "1.0.0".into(),
            dep_path: source.dep_path(name),
            local_source: Some(source),
            ..Default::default()
        }
    }

    fn parent() -> LockedPackage {
        LockedPackage {
            name: "parent".into(),
            version: "1.0.0".into(),
            dep_path: "parent@1.0.0(peer@1.0.0)".into(),
            ..Default::default()
        }
    }

    /// The project asks for `tool`, once itself and once through its catalog in
    /// `packages/a`. `parent` declares `declared` for `child`.
    fn graph(mut parent: LockedPackage, declared: Option<&str>) -> LockfileGraph {
        let (tool, child) = (from_github("tool"), from_github("child"));
        let row = |dep_path: &str, specifier: &str| DirectDep {
            name: dep_path.split('@').next().unwrap().into(),
            dep_path: dep_path.into(),
            dep_type: DepType::Production,
            specifier: Some(specifier.into()),
        };
        let mut graph = LockfileGraph::default();
        let own = vec![row(&tool.dep_path, "acme/tool#main")];
        graph.importers.insert(".".into(), own);
        let cataloged = vec![row(&tool.dep_path, "catalog:")];
        graph.importers.insert("packages/a".into(), cataloged);
        let entry = CatalogEntry {
            specifier: "acme/tool#main".into(),
            version: "1.0.0".into(),
        };
        let catalog = BTreeMap::from([("tool".to_string(), entry)]);
        graph.catalogs.insert("default".into(), catalog);
        let edge = child.dep_path.strip_prefix("child@").unwrap().to_string();
        parent.dependencies.insert("child".into(), edge);
        let declared = declared.map(|range| ("child".to_string(), range.to_string()));
        parent.declared_dependencies.extend(declared);
        for pkg in [tool, child, parent] {
            graph.packages.insert(pkg.dep_path.clone(), pkg);
        }
        graph
    }

    #[test]
    fn a_dependency_keeps_its_commit_while_it_asks_for_the_same() {
        let commits = LockedCommits::new(&graph(parent(), None), true);
        let keeps = |importer: &str, range: &str| {
            let now = GitDependency {
                importer,
                parent: None,
                name: "tool",
                range,
                overridden: false,
                overrides: &[],
                above: PROJECT,
            };
            commits.find(&now).is_some_and(|held| held.id == COMMIT)
        };
        for same in [
            "acme/tool#main",
            "git+https://github.com/acme/tool.git#main",
        ] {
            assert!(keeps(".", same), "{same}");
            assert!(keeps("packages/a", same), "{same} through the catalog");
        }
        for other in [
            "acme/tool",
            "acme/tool#dev",
            "acme/tool#semver:^1.0.0",
            "acme/other#main",
        ] {
            assert!(!keeps(".", other), "{other}");
        }
        assert!(!keeps("packages/b", "acme/tool#main"), "a new project");
    }

    /// Only pnpm's lockfile lacks what the dependent asked for, and there the dependent's
    /// version stands for it.
    #[test]
    fn a_held_source_is_asked_for_by_the_same_specifier() {
        let held = from_github("child").local_source.unwrap();
        let asks = |asked: Option<&str>, range: &str| {
            asks_for_held(&held, asked.map(str::to_string).as_ref(), range)
        };
        let (main, dev) = ("acme/child#main", "acme/child#dev");
        assert!(asks(Some(main), main));
        assert!(asks(
            Some(main),
            "git+https://github.com/acme/child.git#main"
        ));
        assert!(
            asks(Some(main), &held.specifier()),
            "an edge of the lockfile"
        );
        assert!(asks(None, main));
        assert!(!asks(Some(main), dev));
        assert!(!asks(Some(main), "acme/fork#main"));
        assert!(!asks(None, "acme/fork#main"));
        assert!(!asks(Some(main), "^1.0.0"));
    }

    #[test]
    fn an_archive_without_a_checksum_is_known_by_its_address() {
        let archive = |url: &str, integrity: &str| {
            LocalSource::RemoteTarball(RemoteTarballSource {
                url: url.to_string(),
                integrity: integrity.to_string(),
                git_hosted: false,
            })
        };
        let (here, there) = ("https://example.com/a.tgz", "https://example.com/b.tgz");
        let held = archive(here, "sha512-a");
        assert!(same_files(&held, &archive(here, "sha512-a")));
        assert!(same_files(&held, &archive(here, "")));
        assert!(!same_files(&held, &archive(here, "sha512-b")));
        assert!(!same_files(&held, &archive(there, "")));
    }

    /// npm's lockfile holds a GitHub package as a repository, and Bun's with an
    /// abbreviated commit, where a resolve comes to it as an archive.
    #[test]
    fn a_git_package_is_the_same_at_the_same_commit() {
        let held = |commit: &str| {
            let source = LocalSource::Git(GitSource {
                url: "ssh://git@github.com/acme/parent.git".into(),
                committish: None,
                resolved: commit.into(),
                integrity: None,
                subpath: None,
            });
            LockedPackage {
                dep_path: source.dep_path("parent"),
                local_source: Some(source),
                ..parent()
            }
        };
        let other = "b".repeat(40);
        for (commit, in_npm, same) in [
            (COMMIT, false, true),
            (&COMMIT[..7], false, true),
            (&other, false, false),
            // npm keeps what a git package brings when that moves.
            (&other, true, true),
        ] {
            let commits = LockedCommits::new(&graph(held(commit), None), !in_npm);
            let now = GitDependency {
                importer: ".",
                parent: Some(&from_github("parent")),
                name: "child",
                range: "acme/child#main",
                overridden: false,
                overrides: &[],
                above: PROJECT,
            };
            assert_eq!(
                commits.find(&now).is_some(),
                same,
                "{commit}, npm: {in_npm}"
            );
        }
    }

    /// An override that led to the commit counts as what the dependency asked for. npm's
    /// lockfile records none, so there the range the package declares has to do.
    #[test]
    fn a_dependency_keeps_its_commit_while_its_override_stays() {
        let keeps = |declared, records, then: &[(&str, &str)], now: &[(&str, &str)]| {
            let map = |rules: &[(&str, &str)]| -> OverrideMap {
                let owned = |(name, to): &(&str, &str)| (name.to_string(), to.to_string());
                rules.iter().map(owned).collect()
            };
            let mut graph = graph(parent(), declared);
            graph.overrides = map(then);
            let overrides = override_rule::compile(&map(now));
            let range = now.iter().find(|(name, _)| *name == "child");
            let now = GitDependency {
                importer: ".",
                parent: Some(&parent()),
                name: "child",
                range: range.map_or("acme/child#main", |(_, to)| to),
                overridden: range.is_some(),
                overrides: &overrides,
                above: Above {
                    parents: &[("parent".into(), "1.0.0".into())],
                    ..PROJECT
                },
            };
            LockedCommits::new(&graph, records)
                .find(&now)
                .is_some_and(|held| held.id == COMMIT)
        };
        let (main, dev) = (("child", "acme/child#main"), ("child", "acme/child#dev"));
        let git = Some("acme/child#main");
        assert!(keeps(git, true, &[], &[]));
        assert!(keeps(None, true, &[], &[]), "pnpm's lockfile");
        for elsewhere in ["tool", "other>child", "parent@2>child"] {
            assert!(keeps(git, true, &[], &[(elsewhere, "acme/child#dev")]));
            assert!(keeps(git, true, &[(elsewhere, "acme/child#dev")], &[]));
        }
        assert!(!keeps(git, true, &[], &[("parent>child", "1.0.0")]));
        for declared in [git, Some("^1.0.0"), None] {
            assert!(keeps(declared, true, &[main], &[main]), "{declared:?}");
            assert!(!keeps(declared, true, &[main], &[dev]), "{declared:?}");
            assert!(!keeps(declared, true, &[], &[main]), "{declared:?}");
        }
        assert!(!keeps(git, true, &[main], &[]));

        assert!(keeps(git, false, &[], &[main]));
        assert!(!keeps(git, false, &[], &[dev]));
        assert!(keeps(Some("^1.0.0"), false, &[], &[dev]));
    }
}
