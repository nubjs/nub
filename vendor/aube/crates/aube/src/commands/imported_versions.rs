//! `minimumReleaseAge` and `trustPolicy` for the versions that `nub import` takes over.
//! pnpm resolves the whole project again and only prefers the versions of the other
//! lockfile. Here a version stays unless one of the two refuses it.

use super::install;
use super::install::settings::resolve_trust_check;
use super::locked_versions::{LockedGate, LockedPolicy, registry_packages, spec_of};
use super::release_age;
use aube_lockfile::{LockfileGraph, LockfileKind};
use aube_resolver::{MinimumReleaseAge, TrustRules, Unlocked};
use aube_settings::{ResolveCtx, resolved};
use aube_util::pkg::{MemberPick, PlainRanges};
use miette::Context;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// What pnpm holds an import to. `trustLockfile` doesn't matter, since the lockfile isn't
/// pnpm's yet.
fn policy_of(ctx: &ResolveCtx<'_>) -> miette::Result<LockedPolicy> {
    let engine = aube_util::engine_context();
    if !engine.read_branded_pnpm_config {
        return Ok(LockedPolicy::Unchecked);
    }
    let mut limit = release_age::resolve(ctx, None)?;
    if release_age::set_by_somebody(ctx)?.is_none() {
        // pnpm 11's own day, which gives way where a range admits no older version.
        let set = ResolveCtx {
            embedder_defaults: &[],
            ..*ctx
        };
        let strict = resolved::minimum_release_age_strict(&set) || resolved::paranoid(&set);
        let day = limit.filter(|_| engine.checks_locked_versions);
        limit = day.map(|day| MinimumReleaseAge { strict, ..day });
    }
    let trust = resolve_trust_check(ctx).filter(|check| check.rules != TrustRules::BuiltIn);
    Ok(match (&limit, &trust) {
        (None, None) => LockedPolicy::Unchecked,
        _ => LockedPolicy::Checked {
            limit,
            trust,
            needs_times: !(engine.checks_locked_versions && release_age::admits_undated(ctx)),
        },
    })
}

/// Pick other versions for those of `imported` that the project's settings refuse, in the
/// `pnpm-lock.yaml` of each of the projects at `dirs`. Returns the versions that are gone,
/// as `name@1.0.0`.
pub async fn replace_refused_versions(
    root: &Path,
    imported: &LockfileGraph,
    dirs: &[PathBuf],
) -> miette::Result<Vec<String>> {
    let (policy, gate) = super::with_settings_ctx(root, |ctx| {
        let policy = policy_of(ctx)?;
        let mode = super::global_network_mode();
        let gate = LockedGate::start(&policy, root, ctx, mode, Some(imported), |_| None);
        Ok::<_, miette::Report>((policy, gate))
    })?;
    let mut refused = gate.refused().await?;
    let limit = match policy {
        LockedPolicy::Checked { limit, .. } if !refused.is_empty() => limit,
        _ => return Ok(Vec::new()),
    };

    let manifest = super::load_manifest(&root.join("package.json"))?;
    let folders = aube_workspace::find_workspace_packages(root)
        .map_err(miette::Report::new)
        .wrap_err("failed to discover workspace packages")?;
    let (members, mut versions) = super::member_manifests(root, &folders)?;
    if let Some(name) = &manifest.name {
        let version = manifest.version.as_deref().unwrap_or("0.0.0");
        versions.insert(name.clone(), version.to_string());
    }
    let mut manifests = vec![(".".to_string(), manifest.clone())];
    manifests.extend(members);
    let importers = manifests
        .iter()
        .filter_map(|(importer, manifest)| Some((manifest.name.clone()?, importer.clone())));
    let importers: BTreeMap<_, _> = importers.collect();
    let catalogs = super::load_workspace_catalogs(root)?;
    let per_project = install::per_project_lockfile_root(root).is_some();

    let mut kept = BTreeSet::new();
    for dir in dirs {
        // By its path: beside the lockfile it came from, no rule says which one counts.
        let path = dir.join(aube_lockfile::pnpm_lock_filename(dir));
        let mut locked = aube_lockfile::pnpm::parse(&path).map_err(miette::Report::new)?;
        let own = install::into_workspace_frame(&mut locked, root, dir)?;
        let is_refused = |package: &&_| refused.contains(&spec_of(package));
        let names = registry_packages(&locked).filter(is_refused);
        let names: BTreeSet<String> = names.map(|package| package.name.clone()).collect();
        if names.is_empty() {
            continue;
        }
        let mut projects = manifests.clone();
        projects.retain(|(importer, _)| !per_project || *importer == own);

        // A version that passes is preferred for its range, so it stays as well. So does
        // the link to a project that the other package manager made for a plain range.
        let mut resolver =
            super::build_resolver(root, &manifest, catalogs.clone(), None, LockfileKind::Pnpm)?
                .with_minimum_release_age(limit.clone())
                .with_plain_ranges(PlainRanges::ProjectsDeep)
                .with_member_pick(MemberPick::Member)
                .with_preferred_versions(&locked)
                .with_workspace_member_importers(importers.clone());
        let unlocked: Unlocked = Arc::new(move |name, _| names.contains(name));
        for (importer, _) in &projects {
            resolver = resolver.with_unlocked(importer.clone(), unlocked.clone());
        }
        let mut picked = resolver
            .resolve_workspace(&projects, Some(&locked), &versions)
            .await
            .map_err(miette::Report::new)
            .wrap_err("failed to resolve dependencies")?;
        let of_lockfile = registry_packages(&picked).map(spec_of);
        let of_lockfile = of_lockfile.filter(|spec| refused.contains(spec));
        let stay: BTreeSet<String> = of_lockfile.collect();
        let moves = registry_packages(&locked)
            .map(spec_of)
            .any(|spec| refused.contains(&spec) && !stay.contains(&spec));
        kept.extend(stay);
        if !moves {
            continue;
        }

        super::prepare_resolved_graph_for_lockfile_write(&mut picked);
        // The rest is as the import wrote it. The project's own hooks haven't run, so the
        // next install finds that out by the missing checksum, as after any import.
        let mut graph = LockfileGraph {
            importers: picked.importers,
            packages: picked.packages,
            catalogs: picked.catalogs,
            ..locked
        };
        let mut manifest = &manifest;
        if per_project {
            let of_project = install::project_lockfile_graph(root, &graph, &own, &manifests);
            let Some((of_project, (_, own))) = of_project.zip(projects.first()) else {
                continue;
            };
            (graph, manifest) = (of_project, own);
        }
        aube_lockfile::write_lockfile_as(dir, &graph, manifest, LockfileKind::Pnpm)
            .map_err(miette::Report::new)
            .wrap_err_with(|| format!("failed to write {}", path.display()))?;
    }
    refused.retain(|spec| !kept.contains(spec));
    Ok(refused.into_iter().collect())
}
