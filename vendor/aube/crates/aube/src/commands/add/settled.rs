//! What `add` saves once the resolve has settled on the versions.

use crate::commands::install::InstallOutputLevel;
use crate::commands::install::control::output;
use crate::commands::specifier::{self, Asked};
use crate::commands::{read_manifest, write_manifest_dep_sections};
use crate::state::ManifestRead;
use aube_lockfile::LockfileGraph;
use aube_manifest::PackageJson;
use aube_resolver::{Pick, Picks};
use aube_util::AddConvention;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

/// `add` saves a range for the version it picks before the resolve, and npm for the one that
/// comes out. In an npm project that can be another, if a peer needs it and the command takes
/// it ([`Pick::Version`]). Save its range then, on disk and in what the install has read.
pub(crate) fn save_settled_ranges(
    root: &Path,
    picks: &Picks,
    graph: &mut LockfileGraph,
    manifest: &mut PackageJson,
    manifests: &mut [(String, PackageJson)],
    reads: &mut BTreeMap<String, ManifestRead>,
) -> miette::Result<()> {
    if aube_util::engine_context().add_convention != AddConvention::Npm {
        return Ok(());
    }
    let rows = graph.importers.values().flatten();
    let direct: BTreeSet<_> = rows.map(|row| row.dep_path.clone()).collect();
    for (importer, picks) in &picks.projects {
        // By name, the range that was saved and the one that is right.
        let mut changed = BTreeMap::new();
        for row in graph.importers.get_mut(importer).into_iter().flatten() {
            let (Some(Pick::Version { version, asked }), Some(package), Some(saved)) = (
                picks.get(&row.name),
                graph.packages.get(&row.dep_path),
                row.specifier.as_mut(),
            ) else {
                continue;
            };
            let settled = &package.version;
            if settled == version {
                continue;
            }
            let Some(new) = for_another(&row.name, saved, version, asked, settled) else {
                continue;
            };
            let refuse = graph.packages.values().filter(|package| {
                let mut peers = package.manifest_peer_dependencies();
                peers.any(|(name, range)| *name == row.name && !specifier::admits(range, version))
            });
            let refuses = refuse.min_by_key(|package| !direct.contains(&package.dep_path));
            let reason = refuses.map(|package| {
                let package = package.spec_key();
                format!(", since {package} doesn't accept {version}")
            });
            let reason = reason.unwrap_or_default();
            let line = format!("  + {}@{settled} (specifier: {new}){reason}", row.name);
            output(InstallOutputLevel::Info, None, line);
            let old = std::mem::replace(saved, new.clone());
            changed.insert(row.name.clone(), (old, new));
        }
        if changed.is_empty() {
            continue;
        }
        let save = |manifest: &mut PackageJson| {
            for section in [
                &mut manifest.dependencies,
                &mut manifest.dev_dependencies,
                &mut manifest.optional_dependencies,
                &mut manifest.peer_dependencies,
            ] {
                for (name, (old, new)) in &changed {
                    if let Some(range) = section.get_mut(name).filter(|range| *range == old) {
                        range.clone_from(new);
                    }
                }
            }
        };
        let path = root.join(importer).join("package.json");
        let (mut on_disk, before) = read_manifest(&path).map_err(miette::Report::new)?;
        save(&mut on_disk);
        write_manifest_dep_sections(&path, &on_disk)?;
        // With an edit from the meantime, which isn't installed, the next install has to see that.
        if let Some(read) = reads.get_mut(importer).filter(|it| it.is_same(&before)) {
            *read = read_manifest(&path).map_err(miette::Report::new)?.1;
        }
        if importer == "." {
            save(manifest);
        }
        let read = manifests.iter_mut().filter(|(path, _)| path == importer);
        read.for_each(|(_, manifest)| save(manifest));
    }
    Ok(())
}

/// What is saved for the `settled` version of `name`, where `saved` is for the `picked` one.
/// `None` for a range that is saved as it was typed, which takes both.
fn for_another(
    name: &str,
    saved: &str,
    picked: &str,
    asked: &str,
    settled: &str,
) -> Option<String> {
    let range = specifier::range_of(saved);
    let prefix = range.strip_suffix(picked).filter(|_| range != asked)?;
    let asked = Asked::Range(asked);
    let range = specifier::saved(AddConvention::Npm, asked, None, settled, prefix);
    Some(specifier::with_range(saved, name, &range))
}
