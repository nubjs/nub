//! What a lockfile that is converted has to have resolved again: the projects' `file:`
//! folders, and their own peers.
//!
//! npm links such a folder, and installs its dependencies in it when it is inside the
//! project. The others copy it, and its dependencies are like a package's. What one
//! lockfile has for a folder is therefore wrong in another, and `bun.lock` has neither
//! its version nor what a folder inside it depends on. So each is resolved again from
//! its `package.json`, as the new package manager does it, with the versions the lockfile
//! has.
//!
//! Yarn installs no peer of a project itself, npm and Bun only the required ones, and pnpm
//! all of them. A frozen install refuses a lockfile that lacks one its package manager
//! installs, so those are resolved too.

use aube_lockfile::{LocalSource, LockedPackage, LockfileGraph, LockfileKind};
use aube_manifest::PackageJson;
use miette::Context;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

/// Put the `file:` folders that the projects of `graph` depend on into the form of
/// `target`, and add the peers of the projects that it installs.
pub(super) async fn resolve_folders_and_peers(
    graph: &mut LockfileGraph,
    target: LockfileKind,
    project_dir: &Path,
    manifest: &PackageJson,
) -> miette::Result<()> {
    let (versions, dirs) = crate::commands::update::workspace_members(project_dir)?;
    let mut members = BTreeMap::new();
    for (name, dir) in dirs {
        let path = crate::commands::workspace_importer_path(project_dir, &dir)?;
        members.insert(name, path);
    }
    let is_member = |path: &str| members.values().any(|member| member == path);
    // npm's links to a folder inside the project, each with its own dependencies.
    let linked = graph.file_link_importers().into_iter();
    let linked: BTreeSet<String> = linked
        .filter(|path| !is_member(path))
        .map(String::from)
        .collect();

    let read = |dir: &Path| PackageJson::from_path(&dir.join("package.json")).ok();
    let mut again: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let mut has_folders = false;
    let installs_peers = !matches!(target, LockfileKind::Yarn | LockfileKind::YarnBerry);
    let mut projects = Vec::new();
    for importer in graph
        .importers
        .keys()
        .filter(|path| !linked.contains(*path))
    {
        let dir = project_dir.join(importer);
        let own = match importer.as_str() {
            "." => Some(manifest.clone()),
            _ => read(&dir),
        };
        let Some(mut own) = own else { continue };
        let (mut names, mut peers) = (BTreeSet::new(), BTreeSet::new());
        let sections = [
            &own.dependencies,
            &own.dev_dependencies,
            &own.optional_dependencies,
        ];
        for (name, spec) in sections.into_iter().flatten() {
            if !spec.starts_with("file:") && !aube_util::pkg::is_path_spec(spec) {
                continue;
            }
            let Some(local @ LocalSource::Directory(_)) = LocalSource::parse(spec, &dir) else {
                continue;
            };
            let path = aube_resolver::linked_directory_path(&local, &dir, project_dir);
            let Some(path) = path.filter(|path| !is_member(path)) else {
                continue;
            };
            if let Some(folder) = read(&project_dir.join(path)) {
                names.insert(name.clone());
                peers.extend(folder.peer_dependencies.into_keys());
            }
        }
        has_folders |= !names.is_empty();
        let declared = |name| sections.iter().any(|it| it.contains_key(name));
        // Bun goes on installing an optional peer whatever range the project has now.
        let locked = |name: &String, range: &str| {
            let row = graph.importers[importer].iter().find(|it| it.name == *name);
            let package = row.map(|row| graph.packages.get(&row.dep_path));
            let from_registry = |it: &&LockedPackage| it.local_source.is_none();
            package.is_some_and(|package| match package.filter(from_registry) {
                Some(package) if own.peer_dependency_is_optional(name) => {
                    aube_semver::satisfies(&package.version, range)
                }
                _ => true,
            })
        };
        let lacking = own.peer_dependencies.iter().filter(|_| installs_peers);
        let lacking = lacking.filter(|(name, range)| !declared(*name) && !locked(name, range));
        let lacking: BTreeSet<String> = lacking.map(|(name, _)| name.clone()).collect();
        // The project's own versions of what a folder has for a peer go with it.
        let wanted = |name: &String, _: &mut String| names.contains(name) || peers.contains(name);
        own.dependencies.retain(wanted);
        own.dev_dependencies.retain(wanted);
        own.optional_dependencies.retain(wanted);
        own.peer_dependencies
            .retain(|name, _| lacking.contains(name));
        own.workspaces = None;
        names.extend(lacking);
        if !names.is_empty() {
            again.insert(importer.clone(), names);
        } else if importer != "." {
            continue;
        }
        projects.push((importer.clone(), own));
    }
    if again.is_empty() {
        return Ok(());
    }

    let catalogs = crate::commands::discover_catalogs(project_dir)?;
    let resolved = crate::commands::build_resolver(project_dir, manifest, catalogs, None, target)?
        // The pass that binds the peers afterwards leaves out what `target` doesn't allow.
        .with_root_path_peers(aube_util::RootPathPeers::Copy)
        .with_workspace_member_importers(members)
        .resolve_workspace(&projects, Some(&*graph), &versions)
        .await;
    let resolved = match resolved.map_err(miette::Report::new) {
        // Without a peer the lockfile is still what it was.
        Err(error) if !has_folders => {
            tracing::warn!(
                code = aube_codes::warnings::WARN_AUBE_LOCKFILE_CONVERSION_INCOMPLETE,
                "the lockfile lacks peerDependencies of the project, because resolving them \
                 failed: {error}. `{} --no-frozen-lockfile` adds them",
                aube_util::cmd("install"),
            );
            return Ok(());
        }
        resolved => resolved
            .wrap_err("failed to resolve what the `file:` dependencies of the project depend on")?,
    };

    let reached = |graph: &LockfileGraph| -> BTreeSet<String> {
        graph.reached().packages.into_keys().collect()
    };
    let before = reached(graph);
    graph.importers.retain(|path, _| !linked.contains(path));
    for (importer, deps) in resolved.importers {
        if !projects.iter().any(|(path, _)| *path == importer) {
            graph.importers.insert(importer, deps);
            continue;
        }
        let (Some(names), Some(own)) = (again.get(&importer), graph.importers.get_mut(&importer))
        else {
            continue;
        };
        for dep in deps.into_iter().filter(|dep| names.contains(&dep.name)) {
            match own.iter_mut().find(|old| old.name == dep.name) {
                Some(old) => *old = dep,
                None => own.push(dep),
            }
        }
    }
    for (key, package) in resolved.packages {
        let folder = matches!(
            package.local_source,
            Some(LocalSource::Directory(_) | LocalSource::Link(_))
        );
        if folder {
            graph.packages.insert(key, package);
        } else {
            graph.packages.entry(key).or_insert(package);
        }
    }
    for (key, time) in resolved.times {
        graph.times.entry(key).or_insert(time);
    }
    let now = reached(graph);
    let left = |key: &String| now.contains(key) || !before.contains(key);
    graph.packages.retain(|key, _| left(key));
    Ok(())
}
