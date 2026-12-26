use crate::local_source::importer_specifier;
use crate::{ResolveTask, Unlocked};
use aube_lockfile::{DepType, DirectDep, LocalSource, LockfileGraph, SectionPrecedence};
use aube_manifest::PackageJson;
use aube_util::name_match::NamePatternSet;
use aube_workspace::Members;
use std::collections::{BTreeMap, BTreeSet, VecDeque};

/// Seed the BFS queue with direct deps from every importer manifest, each
/// declared name once, from the section `precedence` installs it from. Under
/// npm's, the root links every member under its name: a declaration of that
/// name is the link, whatever its specifier, and a member the root does not
/// declare gets the unspecified production row the npm reader records for it.
/// `installs_peer` says of an importer, its manifest and its own peer whether that is a
/// dependency too.
#[allow(clippy::too_many_arguments)]
pub(super) fn seed_direct_deps(
    manifests: &[(String, PackageJson)],
    ignored_optional_dependencies: &BTreeSet<String>,
    precedence: SectionPrecedence,
    members: &Members,
    installs_peer: impl Fn(&str, &PackageJson, &str) -> bool,
    queue: &mut VecDeque<ResolveTask>,
    importers: &mut BTreeMap<String, Vec<DirectDep>>,
) {
    // What npm's root has from elsewhere than the registry counts for all of them.
    let is_npm = precedence == SectionPrecedence::Npm;
    let (first, rest): (Vec<_>, Vec<_>) = manifests
        .iter()
        .partition(|(importer_path, _)| is_npm && importer_path == ".");
    for (importer_path, manifest) in first.into_iter().chain(rest) {
        importers.insert(importer_path.clone(), Vec::new());
        for name in manifest
            .optional_dependencies
            .keys()
            .filter(|name| ignored_optional_dependencies.matches_name(name))
        {
            tracing::debug!(
                "ignoring optional dependency {name} (pnpm.ignoredOptionalDependencies)"
            );
        }
        let links_members = importer_path == "." && precedence == SectionPrecedence::Npm;
        let member = move |name: &str| members.at_npm_root(name).filter(|_| links_members);
        let mut linked_members = BTreeSet::new();
        for aube_lockfile::Declaration {
            name,
            range,
            dep_type,
            ..
        } in aube_lockfile::declared_dependencies(
            manifest,
            ignored_optional_dependencies,
            precedence.for_importer(importer_path),
            move |name| member(name).is_some(),
        ) {
            let mut task =
                ResolveTask::root(name.clone(), range.clone(), dep_type, importer_path.clone());
            // npm's link to a member ignores the specifier.
            if let Some(member) = member(name) {
                task.range = format!("link:{}", member.importer);
                linked_members.insert(name.as_str());
            }
            queue.push_back(task);
        }
        if links_members {
            for (name, member) in members.iter() {
                if !member.at_npm_root || linked_members.contains(name) {
                    continue;
                }
                let mut task = ResolveTask::root(
                    name.to_string(),
                    format!("link:{}", member.importer),
                    DepType::Production,
                    importer_path.clone(),
                );
                task.original_specifier = None;
                queue.push_back(task);
            }
        }
        for (name, range) in &manifest.peer_dependencies {
            if !installs_peer(importer_path, manifest, name)
                || manifest.dependencies.contains_key(name)
                || manifest.dev_dependencies.contains_key(name)
                || manifest.optional_dependencies.contains_key(name)
                || member(name).is_some()
            {
                continue;
            }
            // pnpm lists an importer's own peers among its dependencies when
            // autoInstallPeers is on.
            queue.push_back(ResolveTask::root(
                name.clone(),
                range.clone(),
                DepType::Production,
                importer_path.clone(),
            ));
        }
    }
}

/// The optional peers that `locked` has a row for in one of the projects, if it is a
/// `bun.lock`. Bun goes on installing such a peer, whoever once brought it, and keeps its
/// version whatever range the project has now.
pub(super) fn kept_optional_peers(
    manifests: &[(String, PackageJson)],
    locked: &LockfileGraph,
    unlocked: &BTreeMap<String, Unlocked>,
) -> Vec<ResolveTask> {
    let mut kept = Vec::new();
    if locked.bun_lockfile_version.is_none() {
        return kept;
    }
    for (importer, manifest) in manifests {
        let moves = |name: &str| unlocked.get(importer).is_some_and(|moves| moves(name, &[]));
        let mut names = BTreeSet::new();
        for row in locked.importers.get(importer).into_iter().flatten() {
            let Some(range) = manifest.own_optional_peer(&row.name) else {
                continue;
            };
            if !names.insert(&row.name) {
                continue;
            }
            let package = locked.packages.get(&row.dep_path);
            let asked = match package.filter(|_| !moves(&row.name)) {
                Some(package) => match &package.local_source {
                    None => package.exact_range(),
                    // The range finds the workspace's own project again.
                    Some(LocalSource::Link(_)) => range.to_string(),
                    // The lockfile's path starts at the root, whose spelling stays.
                    Some(source) if importer == "." => source.specifier(),
                    // Bun 1.3 looks for it in the member's folder, 1.5 in the root.
                    Some(LocalSource::Tarball(_)) => continue,
                    Some(source) => importer_specifier(&source.specifier(), importer),
                },
                None => range.to_string(),
            };
            let mut task =
                ResolveTask::root(row.name.clone(), asked, DepType::Optional, importer.clone());
            task.original_specifier = Some(range.to_string());
            kept.push(task);
        }
    }
    kept
}
