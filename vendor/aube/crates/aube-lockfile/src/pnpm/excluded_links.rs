//! `excludeLinksFromLockfile`: which links a lockfile leaves out, and how a reader
//! gets them back.

use crate::{
    CatalogEntry, DirectDep, LocalSource, LockedPackage, LockfileGraph, Projects, SectionPrecedence,
};
use aube_manifest::PackageJson;
use aube_manifest::catalogs::CatalogMap;
use aube_util::overrides::{Above, Blocks, Declared};
use aube_util::path::normalize_lexical;
use aube_util::pkg::PlainRanges;
use aube_workspace::Members;
use std::cell::LazyCell;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// Whether pnpm records a linked dependency on `name` declared as `specifier`
/// (`shouldLockDirectDependency`). A `workspace:` one stays, since its target is in
/// the lockfile too, and pnpm looks for that in the catalog as well.
pub(super) fn is_recorded(catalogs: &Catalogs, name: &str, specifier: &str) -> bool {
    in_catalog(specifier, |catalog| {
        Some(&catalogs.get(catalog)?.get(name)?.specifier)
    })
    .starts_with("workspace:")
}

type Catalogs = BTreeMap<String, BTreeMap<String, CatalogEntry>>;

/// What `specifier` asks for: the range that `entry` has in the catalog it names, or
/// itself.
fn in_catalog<'a>(specifier: &'a str, entry: impl FnOnce(&str) -> Option<&'a String>) -> &'a str {
    let entry = specifier.strip_prefix("catalog:").and_then(|catalog| {
        entry(if catalog.is_empty() {
            "default"
        } else {
            catalog
        })
    });
    entry.map_or(specifier, String::as_str)
}

/// The workspace of a lockfile. One that a project has of its own lists that project
/// alone, but an install links it to the others and overrides it from the root.
struct Workspace {
    root: PathBuf,
    /// The lockfile's folder, as an importer path: `.` for the one the projects share.
    lockfile_dir: String,
    /// Every project, by importer path.
    projects: Vec<(String, PackageJson)>,
    members: Members,
}

impl Workspace {
    /// `listed` are the projects in the lockfile, by their path from `lockfile_dir`.
    fn around(lockfile_dir: &Path, listed: &[(String, PackageJson)]) -> Self {
        let own = match listed {
            [(own, _)] if own == "." => Self::of_project(lockfile_dir),
            _ => None,
        };
        own.unwrap_or_else(|| Self {
            root: lockfile_dir.to_path_buf(),
            lockfile_dir: ".".to_string(),
            projects: listed.to_vec(),
            members: Members::new(listed, "."),
        })
    }

    /// The workspace that has a project at `dir`.
    fn of_project(dir: &Path) -> Option<Self> {
        let root = aube_manifest::workspace::find_workspace_root(dir)?;
        let importer = |dir: &Path| {
            let path = pathdiff::diff_paths(dir, &root)?;
            Some(aube_util::path::normalize_dep_path(path.to_str()?))
        };
        let members = aube_workspace::find_workspace_packages(&root).ok()?;
        let members = members.iter().filter_map(|dir| importer(dir));
        let projects: Vec<_> = std::iter::once(".".to_string())
            .chain(members.filter(|path| path != "."))
            .filter_map(|path| {
                let manifest = PackageJson::from_path(&root.join(&path).join("package.json"));
                Some((path, manifest.ok()?))
            })
            .collect();
        let lockfile_dir = importer(dir)?;
        let known = projects.iter().any(|(path, _)| *path == lockfile_dir);
        known.then_some(Self {
            root,
            lockfile_dir,
            members: Members::new(&projects, "."),
            projects,
        })
    }

    /// The importer path of a project in the lockfile.
    fn importer<'a>(&'a self, listed: &'a str) -> &'a str {
        match listed {
            "." => &self.lockfile_dir,
            _ => listed,
        }
    }

    /// A path from the workspace's root as the lockfile has it, from its own folder.
    fn seen_from_lockfile(&self, path: &str) -> String {
        crate::link_from_importer(&self.lockfile_dir, path)
    }

    /// Where an install links `range` of the project `name`: a published package has a
    /// row in the lockfile.
    fn linked(&self, name: &str, range: &str, links: PlainRanges) -> Option<String> {
        let member = self.members.get(name)?;
        let meets = range.is_empty()
            || range == "*"
            || crate::yarn::version_satisfies(&member.version, range);
        if !(links.link(member.is_root) && meets) {
            return None;
        }
        let mut projects = self.projects.iter();
        let (dir, project) = projects.find(|(dir, _)| *dir == member.importer)?;
        Some(super::linked_dir(dir, project))
    }
}

/// Adds the links the lockfile leaves out, from the manifests of the projects under
/// `lockfile_dir`, as if it had recorded them. pnpm adds them to a frozen install the
/// same way (`addLinkedDependenciesToLockfile`).
pub(super) fn restore(graph: &mut LockfileGraph, lockfile_dir: &Path, plain_ranges: PlainRanges) {
    if !graph.settings.exclude_links_from_lockfile {
        return;
    }
    let manifests: Vec<(String, PackageJson)> = graph
        .importers
        .keys()
        .filter_map(|importer| {
            let path = lockfile_dir.join(importer).join("package.json");
            Some((importer.clone(), PackageJson::from_path(&path).ok()?))
        })
        .collect();
    let projects = Projects {
        root: lockfile_dir,
        manifests: &manifests,
        read: &|path| PackageJson::from_path(path).ok(),
    };
    graph.restore_excluded_links(projects, plain_ranges);
}

impl LockfileGraph {
    /// Puts the links that `excludeLinksFromLockfile` leaves out of a pnpm lockfile
    /// back as `projects` declare them. The reader did so from the files on disk, and
    /// a pnpmfile's `readPackage` can add, change or remove one.
    pub fn restore_excluded_links(&mut self, projects: Projects<'_>, plain_ranges: PlainRanges) {
        if self.settings.exclude_links_from_lockfile {
            add_links(self, projects, plain_ranges);
        }
    }
}

fn add_links(graph: &mut LockfileGraph, projects: Projects<'_>, plain_ranges: PlainRanges) {
    let Projects {
        root: lockfile_dir,
        manifests,
        ..
    } = projects;
    let overrides = aube_util::overrides::compile(&graph.overrides);
    let selections = aube_util::engine_context().override_selections;
    let precedence = SectionPrecedence::Pnpm;
    // Reads every project where each has a lockfile, so only a dependency without a row
    // that doesn't say itself where it leads comes to need it.
    let workspace = LazyCell::new(|| Workspace::around(lockfile_dir, manifests));
    let blocks = LazyCell::new(|| {
        let projects = Projects {
            root: &workspace.root,
            manifests: &workspace.projects,
            read: &|path| PackageJson::from_path(path).ok(),
        };
        crate::project_blocks(&overrides, selections[0], projects, precedence)
    });
    let nested = overrides.iter().any(|rule| !rule.block.is_empty());
    let catalogs: LazyCell<CatalogMap, _> = LazyCell::new(|| {
        aube_manifest::catalogs::discover_catalogs(lockfile_dir).unwrap_or_default()
    });
    let outside = Blocks::default();

    for (importer, manifest) in manifests {
        let project = crate::project_ident(importer, manifest, selections[0]);
        let declared: Vec<_> = crate::declared_dependencies(
            manifest,
            &graph.ignored_optional_dependencies,
            precedence,
            |_| false,
        )
        .collect();
        let Some(deps) = graph.importers.get_mut(importer) else {
            continue;
        };
        deps.retain(|dep| {
            let specifier = dep.specifier.as_deref();
            let recorded = |it: &&str| is_recorded(&graph.catalogs, &dep.name, it);
            let Some(specifier) = specifier.filter(|it| !recorded(it)) else {
                return true;
            };
            let target = graph.packages.get(&dep.dep_path);
            !matches!(
                target.map(|it| &it.local_source),
                Some(Some(LocalSource::Link(_)))
            ) || declared
                .iter()
                .any(|it| *it.name == dep.name && *it.range == specifier)
        });
        for crate::Declaration {
            name,
            range: specifier,
            section,
            dep_type,
        } in declared
        {
            if deps.iter().any(|dep| dep.name == *name) {
                continue;
            }
            let range = in_catalog(specifier, |catalog| catalogs.get(catalog)?.get(name));
            let above = Above {
                parents: project.as_slice(),
                blocks: if nested {
                    blocks.get(workspace.importer(importer)).unwrap_or(&outside)
                } else {
                    &outside
                },
            };
            let asked = Declared::new(name, specifier, Some(section.into())).with_range(range);
            let replacement = selections
                .iter()
                .find_map(|it| it.pick(&overrides, asked, above));
            // An override's path starts at the root, a manifest's at its project.
            let (target, specifier) = if let Some(value) = replacement {
                let Some(path) = value.strip_prefix("link:") else {
                    continue;
                };
                let target =
                    workspace.seen_from_lockfile(&aube_util::path::normalize_dep_path(path));
                let link = crate::link_from_importer(importer, &target);
                (target.into(), format!("link:{link}"))
            } else if let Some(path) = specifier.strip_prefix("link:") {
                (Path::new(importer).join(path), specifier.clone())
            } else if let Some(dir) = workspace.linked(name, range, plain_ranges) {
                (workspace.seen_from_lockfile(&dir).into(), specifier.clone())
            } else {
                continue;
            };
            let link = LocalSource::Link(normalize_lexical(&target));
            let dep_path = link.dep_path(name);
            deps.push(DirectDep {
                name: name.clone(),
                dep_path: dep_path.clone(),
                dep_type,
                specifier: Some(specifier),
            });
            graph
                .packages
                .entry(dep_path)
                .or_insert_with(|| LockedPackage::without_version(name, link));
        }
    }
}
