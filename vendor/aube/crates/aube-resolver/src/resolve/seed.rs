use crate::ResolveTask;
use aube_lockfile::{DepType, DirectDep, SectionPrecedence};
use aube_manifest::PackageJson;
use std::collections::{BTreeMap, BTreeSet, VecDeque};

/// Seed the BFS queue with direct deps from every importer manifest, each
/// declared name once, from the section `precedence` installs it from. Under
/// npm's, the root links every member under its name: a declaration of that
/// name is the link, whatever its specifier, and a member the root does not
/// declare gets the unspecified production row the npm reader records for it.
pub(super) fn seed_direct_deps(
    manifests: &[(String, PackageJson)],
    ignored_optional_dependencies: &BTreeSet<String>,
    precedence: SectionPrecedence,
    workspace_members: &BTreeMap<String, String>,
    auto_install_peers: bool,
    queue: &mut VecDeque<ResolveTask>,
    importers: &mut BTreeMap<String, Vec<DirectDep>>,
) {
    for (importer_path, manifest) in manifests {
        importers.insert(importer_path.clone(), Vec::new());
        for name in manifest
            .optional_dependencies
            .keys()
            .filter(|name| ignored_optional_dependencies.contains(*name))
        {
            tracing::debug!(
                "ignoring optional dependency {name} (pnpm.ignoredOptionalDependencies)"
            );
        }
        let links_members = importer_path == "." && precedence == SectionPrecedence::Npm;
        let member = move |name: &str| workspace_members.get(name).filter(|_| links_members);
        let mut linked_members = BTreeSet::new();
        for aube_lockfile::Declaration {
            name,
            range,
            dep_type,
            ..
        } in aube_lockfile::declared_dependencies(
            manifest,
            ignored_optional_dependencies,
            precedence,
            move |name| member(name).is_some(),
        ) {
            let mut task =
                ResolveTask::root(name.clone(), range.clone(), dep_type, importer_path.clone());
            // npm's link to a member ignores the specifier.
            if let Some(path) = member(name.as_str()) {
                task.range = format!("link:{path}");
                linked_members.insert(name.as_str());
            }
            queue.push_back(task);
        }
        if links_members {
            for (name, path) in workspace_members {
                if linked_members.contains(name.as_str()) {
                    continue;
                }
                let mut task = ResolveTask::root(
                    name.clone(),
                    format!("link:{path}"),
                    DepType::Production,
                    importer_path.clone(),
                );
                task.original_specifier = None;
                queue.push_back(task);
            }
        }
        if auto_install_peers {
            for (name, range) in &manifest.peer_dependencies {
                if manifest.peer_dependency_is_optional(name)
                    || manifest.dependencies.contains_key(name)
                    || manifest.dev_dependencies.contains_key(name)
                    || manifest.optional_dependencies.contains_key(name)
                    || member(name).is_some()
                {
                    continue;
                }
                // pnpm materializes an importer's own required peers in its
                // dependencies section when autoInstallPeers is enabled.
                queue.push_back(ResolveTask::root(
                    name.clone(),
                    range.clone(),
                    DepType::Production,
                    importer_path.clone(),
                ));
            }
        }
    }
}
