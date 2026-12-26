//! Whether the projects that a lockfile links still are what the dependencies on them ask
//! for, and whether it lacks a link. A link records a folder and no version, so the
//! lockfile reads the same after the project in it changes.

use crate::pnpm::linked_dir;
use crate::{DirectDep, DriftStatus, LocalSource, LockfileGraph, Projects};
use aube_manifest::PackageJson;
use aube_util::overrides::OverrideMap;
use aube_util::path::normalize_dep_path;
use aube_util::pkg::{
    NpmSpec, WorkspaceSpec, parse_npm_spec, parse_workspace_spec, range_binds_member,
};
use std::collections::BTreeMap;

/// What makes a link to a project out of date. The package managers differ, and pnpm
/// also by how the dependency asks for the project.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LinkChecks {
    /// For a plain range (`^1.0.0`).
    pub plain: ProjectChecks,
    /// For a `workspace:` range.
    pub workspace: ProjectChecks,
    /// Which of those count for a range that a catalog holds.
    pub catalog: ProjectChecks,
    /// Which for a dependency of the root project.
    pub root: ProjectChecks,
    /// And which for one that a project has in `peerDependencies` alone.
    pub peer: ProjectChecks,
    /// The project's folder has no `package.json`.
    pub gone: bool,
    /// The workspace doesn't list it.
    pub unlisted: bool,
    /// Without a link: a plain range has the registry's package, at the version that the
    /// project of its name is at.
    pub unlinked: bool,
}

/// What of a project no longer fits the range.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ProjectChecks {
    pub version: bool,
    pub name: bool,
}

impl LinkChecks {
    pub const ALL: Self = Self {
        plain: ProjectChecks::ALL,
        workspace: ProjectChecks::ALL,
        catalog: ProjectChecks::ALL,
        root: ProjectChecks::ALL,
        peer: ProjectChecks::ALL,
        gone: true,
        unlisted: true,
        unlinked: true,
    };

    fn of(&self, asked: &Asked<'_>, by_root: bool, by_peer: bool) -> ProjectChecks {
        let mut checks = match asked.workspace {
            true => self.workspace,
            false => self.plain,
        };
        for (applies, limit) in [
            (asked.catalog, self.catalog),
            (by_root, self.root),
            (by_peer, self.peer),
        ] {
            checks.version &= limit.version || !applies;
            checks.name &= limit.name || !applies;
        }
        checks
    }
}

impl ProjectChecks {
    pub const ALL: Self = Self {
        version: true,
        name: true,
    };
}

/// The project that a dependency asks for.
pub(crate) struct Asked<'a> {
    name: &'a str,
    range: &'a str,
    /// With `workspace:`.
    workspace: bool,
    /// Through a catalog.
    catalog: bool,
}

impl LockfileGraph {
    /// Compare the project behind each link with what the dependency on it asks for. One
    /// that names a path takes whatever is there, and an override can put a project under
    /// any name. The other way round, compare each package from the registry with the
    /// project of its name.
    pub fn check_project_links(
        &self,
        projects: Projects<'_>,
        overrides: &OverrideMap,
        checks: LinkChecks,
    ) -> DriftStatus {
        if checks == LinkChecks::default() {
            return DriftStatus::Fresh;
        }
        let rules = aube_util::overrides::compile(overrides);
        let overridden = |name: &str| rules.iter().any(|rule| rule.target.name == name);
        let mut by_folder = BTreeMap::new();
        for (path, manifest) in projects.manifests {
            by_folder.insert(linked_dir(path, manifest), manifest);
            by_folder.insert(path.clone(), manifest);
        }
        // `None` for a name that two projects have.
        let mut by_name = BTreeMap::new();
        for project in projects.manifests.iter().filter(|_| checks.unlinked) {
            if let Some(name) = project.1.name.as_deref() {
                let known = by_name.contains_key(name);
                by_name.insert(name, (!known).then_some(project));
            }
        }
        for importer in projects.manifests {
            for dep in self.importers.get(&importer.0).into_iter().flatten() {
                let missed = || {
                    let project = by_name.get(dep.name.as_str()).copied().flatten()?;
                    self.missed_link(&importer.1, dep, project)
                };
                let wrong = self
                    .wrong_link(projects, &by_folder, importer, dep, checks)
                    .or_else(missed);
                if let Some(reason) = wrong.filter(|_| !overridden(&dep.name)) {
                    let project = match importer.0.as_str() {
                        "." => String::new(),
                        path => format!("{path}: "),
                    };
                    let reason = format!("{project}{reason}");
                    return DriftStatus::Stale { reason };
                }
            }
        }
        DriftStatus::Fresh
    }

    fn wrong_link(
        &self,
        projects: Projects<'_>,
        by_folder: &BTreeMap<String, &PackageJson>,
        (importer, manifest): &(String, PackageJson),
        dep: &DirectDep,
        checks: LinkChecks,
    ) -> Option<String> {
        let link = match &self.packages.get(&dep.dep_path)?.local_source {
            Some(link @ LocalSource::Link(_)) => normalize_dep_path(&link.path_posix()),
            _ => return None,
        };
        let declared = dep.specifier.as_deref()?;
        let asked = self.asked_project(&dep.name, declared)?;
        let by_peer = manifest.direct_dependency_range(&dep.name).is_none();
        let project_checks = checks.of(&asked, importer == ".", by_peer);
        // To Bun a peer is for what has its name, also where the range names another.
        let is_named = |project: &PackageJson| {
            let name = project.name.as_deref();
            name == Some(asked.name) || by_peer && name == Some(&dep.name)
        };
        let listed = by_folder.get(&link).copied();
        let read;
        let project = match listed {
            Some(project) => Some(project),
            None => {
                let path = projects.root.join(&link).join("package.json");
                read = (projects.read)(&path);
                read.as_ref()
            }
        };
        let what = match project {
            None if checks.gone => "which has no package.json".to_string(),
            None => return None,
            Some(_) if checks.unlisted && listed.is_none() => {
                "which the workspace doesn't list".to_string()
            }
            Some(project) if project_checks.name && !is_named(project) => match &project.name {
                Some(name) => format!("which is {name}"),
                None => "which has no name".to_string(),
            },
            Some(project) => {
                let version = project.version.as_deref().unwrap_or("0.0.0");
                let fits = admits(asked.range, asked.workspace, version) == Some(true);
                if !project_checks.version || fits {
                    return None;
                }
                format!("which is at {version}")
            }
        };
        let name = &dep.name;
        Some(format!(
            "{name}: manifest says {declared}, lockfile has {link}, {what}"
        ))
    }

    /// `project` has the name that `dep` goes by. pnpm 11 compares the two, but not for a
    /// peer or for a range that a catalog holds.
    fn missed_link(
        &self,
        manifest: &PackageJson,
        dep: &DirectDep,
        (path, project): &(String, PackageJson),
    ) -> Option<String> {
        let locked = self.packages.get(&dep.dep_path)?;
        let name = &dep.name;
        manifest.direct_dependency_range(name)?;
        let declared = dep.specifier.as_deref()?;
        let asked = self.asked_project(name, declared)?;
        let missed = locked.local_source.is_none()
            && project.version.as_ref() == Some(&locked.version)
            && !asked.workspace
            && !asked.catalog
            && asked.name == name;
        missed.then(|| {
            let locked = &locked.version;
            let project = match path.as_str() {
                "." => "the root project",
                path => path,
            };
            format!(
                "{name}: manifest says {declared}, lockfile has the registry's {locked}, \
                 {project} is at that version"
            )
        })
    }

    /// `None` for a path, and for a tag, which says nothing about the version.
    pub(crate) fn asked_project<'a>(
        &'a self,
        dependency: &'a str,
        spec: &'a str,
    ) -> Option<Asked<'a>> {
        let entry = self.catalog_specifier(dependency, spec);
        let spec = entry.unwrap_or(spec);
        let (name, range, workspace) = match parse_workspace_spec(spec) {
            Some(WorkspaceSpec::Path(_)) => return None,
            Some(WorkspaceSpec::Alias { name, range }) => (name, range, true),
            Some(WorkspaceSpec::Range(range)) => (dependency, range, true),
            None => match parse_npm_spec(spec) {
                Some(NpmSpec::Alias { name, range }) => (name, range.unwrap_or("*"), false),
                Some(NpmSpec::Range(range)) => (dependency, range, false),
                None => (dependency, spec, false),
            },
        };
        admits(range, workspace, "0.0.0")?;
        Some(Asked {
            name,
            range,
            workspace,
            catalog: entry.is_some(),
        })
    }

    /// What the catalog has for `dependency` where `spec` names one.
    fn catalog_specifier(&self, dependency: &str, spec: &str) -> Option<&str> {
        let catalog = self.catalogs.get(aube_util::pkg::catalog_name(spec)?)?;
        Some(&catalog.get(dependency)?.specifier)
    }
}

/// Whether `range` takes a project at `version`, `None` for text that is no range.
fn admits(range: &str, workspace: bool, version: &str) -> Option<bool> {
    let mut is_range = true;
    let binds = range_binds_member(range, workspace, |range| {
        let parsed = aube_semver::parse_range(range).ok();
        is_range = parsed.is_some();
        Some(parsed?.satisfies_str(version))
    });
    is_range.then_some(binds)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{CatalogEntry, DepType, LockedPackage};
    use std::path::Path;

    /// The drift of `importer`, which has `leaf` with `spec` in `group`, locked to
    /// `packages/leaf`, where the `package.json` now is `project`.
    fn drift_of(
        (importer, group): (&str, &str),
        spec: &str,
        project: Option<&str>,
        listed: bool,
        checks: LinkChecks,
    ) -> String {
        let manifest = |json: &str| aube_manifest::parse_json(Path::new("p"), json.into()).unwrap();
        let project: Option<PackageJson> = project.map(manifest);
        let declares = manifest(&format!(r#"{{"{group}":{{"leaf":"{spec}"}}}}"#));
        let mut manifests = vec![(importer.to_string(), declares)];
        if listed {
            manifests.extend(project.clone().map(|it| ("packages/leaf".to_string(), it)));
        }
        let entry = CatalogEntry {
            specifier: "workspace:^1.0.0".to_string(),
            version: "1.0.0".to_string(),
        };
        let graph = LockfileGraph {
            importers: BTreeMap::from([(
                importer.to_string(),
                vec![DirectDep {
                    name: "leaf".to_string(),
                    dep_path: "leaf@link".to_string(),
                    dep_type: DepType::Production,
                    specifier: Some(spec.to_string()),
                }],
            )]),
            packages: BTreeMap::from([(
                "leaf@link".to_string(),
                LockedPackage {
                    local_source: Some(LocalSource::Link("packages/leaf".into())),
                    ..Default::default()
                },
            )]),
            catalogs: BTreeMap::from([(
                "default".to_string(),
                BTreeMap::from([("leaf".to_string(), entry)]),
            )]),
            ..Default::default()
        };
        let projects = Projects {
            root: Path::new("/work"),
            manifests: &manifests,
            read: &|path| {
                assert!(path.ends_with("packages/leaf/package.json"), "{path:?}");
                project.clone()
            },
        };
        match graph.check_project_links(projects, &OverrideMap::new(), checks) {
            DriftStatus::Fresh => String::new(),
            DriftStatus::Stale { reason } => reason,
        }
    }

    #[test]
    fn a_linked_project_is_what_the_dependency_asks_for() {
        let at = |version: &str| Some(format!(r#"{{"name":"leaf","version":"{version}"}}"#));
        let other = |name: &str| Some(format!(r#"{{"name":"{name}","version":"1.0.0"}}"#));
        let (two, no_version) = ("which is at 2.0.0", "which is at 0.0.0");
        for (spec, project, wrong) in [
            ("^1.0.0", at("1.2.0"), ""),
            ("^1.0.0", at("2.0.0"), two),
            ("^1.0.0", at("1.0.1-beta.1"), "which is at 1.0.1-beta.1"),
            ("^1.0.0", Some(r#"{"name":"leaf"}"#.to_string()), no_version),
            ("workspace:^1.0.0", at("2.0.0"), two),
            ("workspace:leaf@^1.0.0", at("2.0.0"), two),
            ("npm:leaf@^1.0.0", at("2.0.0"), two),
            ("catalog:", at("2.0.0"), two),
            ("*", at("1.0.1-beta.1"), ""),
            ("workspace:^", at("2.0.0"), ""),
            ("workspace:fork@*", other("fork"), ""),
            ("npm:fork@1", other("fork"), ""),
            ("*", other("other"), "which is other"),
            ("workspace:*", other("other"), "which is other"),
            ("workspace:*", Some("{}".to_string()), "which has no name"),
            ("workspace:*", None, "which has no package.json"),
            // A tag, and what names the folder itself.
            ("latest", at("2.0.0"), ""),
            ("link:../leaf", other("other"), ""),
            ("file:../leaf", None, ""),
            ("workspace:../leaf", other("other"), ""),
            ("workspace:packages/leaf", other("other"), ""),
        ] {
            let expected = match wrong {
                "" => String::new(),
                _ => format!(
                    "packages/b: leaf: manifest says {spec}, lockfile has packages/leaf, {wrong}"
                ),
            };
            let by = ("packages/b", "dependencies");
            let found = drift_of(by, spec, project.as_deref(), true, LinkChecks::ALL);
            assert_eq!(found, expected, "{spec}, {project:?}");
        }
        // A peer can be for the project of its name while its range is another package's.
        for (group, fits) in [("dependencies", false), ("peerDependencies", true)] {
            let (by, leaf) = (("packages/b", group), at("1.0.0"));
            let found = drift_of(by, "npm:fork@1", leaf.as_deref(), true, LinkChecks::ALL);
            assert_eq!(found.is_empty(), fits, "{group}: {found}");
        }
    }

    #[test]
    fn each_check_is_a_package_managers_to_leave_out() {
        let two = Some(r#"{"name":"leaf","version":"2.0.0"}"#);
        let other = Some(r#"{"name":"other","version":"1.0.0"}"#);
        let b = ("packages/b", "dependencies");
        let dev = ("packages/b", "devDependencies");
        let root = (".", "optionalDependencies");
        let peer = ("packages/b", "peerDependencies");
        // What is wrong, and the checks that alone find it.
        for (by, spec, project, listed, found_by) in [
            (b, "^1.0.0", two, true, "plain.version"),
            (b, "^1.0.0", other, true, "plain.name"),
            (dev, "workspace:^1.0.0", two, true, "workspace.version"),
            (dev, "workspace:^1.0.0", other, true, "workspace.name"),
            // The catalog holds `workspace:^1.0.0`.
            (
                b,
                "catalog:",
                two,
                true,
                "workspace.version catalog.version",
            ),
            (b, "catalog:", other, true, "workspace.name catalog.name"),
            (root, "^1.0.0", two, true, "plain.version root.version"),
            (root, "^1.0.0", other, true, "plain.name root.name"),
            (peer, "^1.0.0", two, true, "plain.version peer.version"),
            (peer, "^1.0.0", other, true, "plain.name peer.name"),
            (b, "^1.0.0", None, false, "gone"),
            (b, "*", two, false, "unlisted"),
        ] {
            for left_out in [
                "nothing",
                "plain.version",
                "plain.name",
                "workspace.version",
                "workspace.name",
                "catalog.version",
                "catalog.name",
                "root.version",
                "root.name",
                "peer.version",
                "peer.name",
                "gone",
                "unlisted",
            ] {
                let of = |kind: &str| ProjectChecks {
                    version: left_out != format!("{kind}.version"),
                    name: left_out != format!("{kind}.name"),
                };
                let checks = LinkChecks {
                    plain: of("plain"),
                    workspace: of("workspace"),
                    catalog: of("catalog"),
                    root: of("root"),
                    peer: of("peer"),
                    gone: left_out != "gone",
                    unlisted: left_out != "unlisted",
                    unlinked: true,
                };
                let missed = found_by.split(' ').any(|it| it == left_out);
                let drift = drift_of(by, spec, project, listed, checks);
                assert_eq!(
                    drift.is_empty(),
                    missed,
                    "{by:?} {spec}, no {left_out}: {drift}"
                );
            }
        }
    }

    /// A range that has the registry's `leaf@1.2.0` in the lockfile.
    #[test]
    fn a_project_at_the_locked_version_takes_the_packages_place() {
        let manifest = |json: &str| aube_manifest::parse_json(Path::new("p"), json.into()).unwrap();
        let locked = |local_source| LockedPackage {
            name: "leaf".to_string(),
            version: "1.2.0".to_string(),
            local_source,
            ..Default::default()
        };
        let entry = CatalogEntry {
            specifier: "^1.0.0".to_string(),
            version: "1.2.0".to_string(),
        };
        let catalog = BTreeMap::from([("leaf".to_string(), entry)]);
        let catalogs = BTreeMap::from([("default".to_string(), catalog)]);
        let drift = |locked: LockedPackage,
                     group: &str,
                     (name, spec): (&str, &str),
                     projects: &[(&str, &str)],
                     checks| {
            let b = format!(r#"{{"name":"b","{group}":{{"{name}":"{spec}"}}}}"#);
            let mut manifests = vec![("packages/b".to_string(), manifest(&b))];
            for (path, version) in projects {
                let leaf = manifest(&format!(r#"{{"name":"leaf","version":"{version}"}}"#));
                manifests.push((path.to_string(), leaf));
            }
            let dep = DirectDep {
                name: name.to_string(),
                dep_path: "leaf@1.2.0".to_string(),
                dep_type: DepType::Production,
                specifier: Some(spec.to_string()),
            };
            let graph = LockfileGraph {
                importers: BTreeMap::from([("packages/b".to_string(), vec![dep])]),
                packages: BTreeMap::from([("leaf@1.2.0".to_string(), locked)]),
                catalogs: catalogs.clone(),
                ..Default::default()
            };
            let projects = Projects::unlinked(&manifests);
            match graph.check_project_links(projects, &OverrideMap::new(), checks) {
                DriftStatus::Fresh => String::new(),
                DriftStatus::Stale { reason } => reason,
            }
        };
        let (deps, peers) = ("dependencies", "peerDependencies");
        let leaf = ("packages/leaf", "1.2.0");
        for (group, dependency, projects, project) in [
            (deps, ("leaf", "^1.0.0"), &[leaf][..], "packages/leaf"),
            ("devDependencies", ("leaf", "*"), &[leaf], "packages/leaf"),
            (deps, ("leaf", "npm:leaf@1"), &[leaf], "packages/leaf"),
            (
                deps,
                ("leaf", "1.2.0"),
                &[(".", "1.2.0")],
                "the root project",
            ),
            (deps, ("leaf", "^1.0.0"), &[("packages/leaf", "1.3.0")], ""),
            (deps, ("leaf", "^1.0.0"), &[], ""),
            (deps, ("leaf", "^1.0.0"), &[leaf, ("other", "1.2.0")], ""),
            (deps, ("leaf", "catalog:"), &[leaf], ""),
            (deps, ("leaf", "latest"), &[leaf], ""),
            (deps, ("leaf", "npm:other@^1.0.0"), &[leaf], ""),
            (deps, ("alias", "npm:leaf@^1.0.0"), &[leaf], ""),
            (peers, ("leaf", "^1.0.0"), &[leaf], ""),
        ] {
            let (name, spec) = dependency;
            let expected = match project {
                "" => String::new(),
                _ => format!(
                    "packages/b: {name}: manifest says {spec}, lockfile has the registry's 1.2.0, \
                     {project} is at that version"
                ),
            };
            let of = |checks| drift(locked(None), group, dependency, projects, checks);
            let case = format!("{group} {dependency:?} {projects:?}");
            assert_eq!(of(LinkChecks::ALL), expected, "{case}");
            let without = LinkChecks {
                unlinked: false,
                ..LinkChecks::ALL
            };
            assert_eq!(of(without), "", "{case}");
        }
        // `injectWorkspacePackages` puts a copy of the project there.
        let injected = locked(Some(LocalSource::Directory("packages/leaf".into())));
        let range = ("leaf", "^1.0.0");
        assert_eq!(drift(injected, deps, range, &[leaf], LinkChecks::ALL), "");
    }

    /// `publishConfig.directory` puts the link into a folder of the project, which a build
    /// may have yet to make.
    #[test]
    fn a_link_into_a_project_is_that_projects() {
        let json = r#"{"name":"leaf","version":"1.0.0","publishConfig":{"directory":"dist"}}"#;
        let manifest: PackageJson = aube_manifest::parse_json(Path::new("p"), json.into()).unwrap();
        assert_eq!(linked_dir("packages/leaf", &manifest), "packages/leaf/dist");
        let manifests = [
            (".".to_string(), PackageJson::default()),
            ("packages/leaf".to_string(), manifest),
        ];
        let dep = DirectDep {
            name: "leaf".to_string(),
            dep_path: "leaf@link".to_string(),
            dep_type: DepType::Production,
            specifier: Some("workspace:*".to_string()),
        };
        let package = LockedPackage {
            local_source: Some(LocalSource::Link("packages/leaf/dist".into())),
            ..Default::default()
        };
        let graph = LockfileGraph {
            importers: BTreeMap::from([(".".to_string(), vec![dep])]),
            packages: BTreeMap::from([("leaf@link".to_string(), package)]),
            ..Default::default()
        };
        let drift = |overrides: &OverrideMap, manifests| {
            graph.check_project_links(Projects::unlinked(manifests), overrides, LinkChecks::ALL)
        };
        assert_eq!(drift(&OverrideMap::new(), &manifests), DriftStatus::Fresh);
        // An override's project can have any name.
        assert_ne!(
            drift(&OverrideMap::new(), &manifests[..1]),
            DriftStatus::Fresh
        );
        let overrides = OverrideMap::from([("leaf".to_string(), "link:x".to_string())]);
        assert_eq!(drift(&overrides, &manifests[..1]), DriftStatus::Fresh);
    }
}
