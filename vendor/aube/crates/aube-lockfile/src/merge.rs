//! Branch-lockfile merge.
//!
//! Implements pnpm's `merge-git-branch-lockfiles` workflow for aube.
//! When `gitBranchLockfile: true` is set, each branch writes its
//! lockfile to `aube-lock.<branch>.yaml`, or `pnpm-lock.<branch>.yaml` in a
//! pnpm project. When the user lands on a collapse branch (e.g. `main` or
//! `release/*`, configured via `mergeGitBranchLockfilesBranchPattern`), or
//! when they pass `--merge-git-branch-lockfiles`, aube finds the
//! branch-specific files of the project's lockfile, unions their package
//! graphs into it, and deletes the branch files.
//!
//! Conflict rule: when two branch files record the same `dep_path`
//! with different `version`/`integrity`, the entry whose `version`
//! parses as the higher semver wins and a warning is logged to
//! `tracing`. Stable tie-breaking: equal semver keeps the base file
//! value (or the first branch file in sorted-filename order).

use crate::io::parse_one;
use crate::{
    DirectDep, Error, LockfileGraph, LockfileKind, ParseOptions, detect_existing_lockfile_kind,
    lockfile_to_read, on_disk, pnpm, read_lockfile,
};
use aube_util::named_registry::plain_version;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// Summary of one merge pass, surfaced to callers so they can log it
/// through their preferred UI (aube uses `progress::println`).
#[derive(Debug, Default, Clone)]
pub struct MergeReport {
    /// Branch-lockfile paths that were parsed and merged, then deleted.
    pub merged_files: Vec<PathBuf>,
    /// `dep_path`s where two branch files recorded different
    /// `integrity` or `version`. Populated with the message for each
    /// conflict; the actual resolution is already applied to the
    /// merged graph.
    pub conflicts: Vec<String>,
}

/// Merge every branch lockfile in `project_dir` into its base, `pnpm-lock.yaml`
/// for `pnpm-lock.<branch>.yaml` in a pnpm project and the tool's own lockfile
/// otherwise (or an empty graph if no base exists), write the merged result,
/// and delete each successfully-merged branch file.
///
/// Returns a [`MergeReport`] describing what happened. If no branch
/// files are found, the report is empty and no files are written.
pub fn merge_branch_lockfiles(
    project_dir: &Path,
    manifest: &aube_manifest::PackageJson,
) -> Result<MergeReport, crate::Error> {
    let mut report = MergeReport::default();

    let (stem, ext) = merge_target(project_dir);
    let branch_paths = discover_branch_lockfiles(project_dir, (stem, ext));
    if branch_paths.is_empty() {
        return Ok(report);
    }

    let base_path = project_dir.join(format!("{stem}.{ext}"));
    let mut merged = if on_disk(&base_path).exists() {
        or_empty(pnpm::parse(&base_path))?
    } else {
        LockfileGraph::default()
    };

    // Sorted-filename order gives deterministic output. Parse first,
    // then delete — a parse failure on any file aborts the whole
    // merge and leaves every file in place.
    let mut parsed: Vec<(PathBuf, LockfileGraph)> = Vec::with_capacity(branch_paths.len());
    for path in &branch_paths {
        let graph = or_empty(pnpm::parse(path))?;
        parsed.push((path.clone(), graph));
    }

    for (path, graph) in parsed {
        merge_into(&mut merged, graph, &mut report);
        report.merged_files.push(path);
    }

    // Write out the combined graph under the base's plain name, not branch-scoped. A
    // merge resolves nothing: an archive's address and a key that names its registry come
    // back as the branch file recorded them.
    pnpm::write(&base_path, &merged, manifest)?;

    for path in &report.merged_files {
        if let Err(err) = std::fs::remove_file(on_disk(path)) {
            // Non-fatal: the merged graph is already written. Surface
            // a warning so the user can clean up manually if needed.
            tracing::warn!(
                code = aube_codes::warnings::WARN_AUBE_LOCKFILE_MERGE_CLEANUP_FAILED,
                "failed to remove merged branch lockfile {}: {err}",
                path.display()
            );
        }
    }

    Ok(report)
}

/// The two sides of a lockfile Git left with conflict markers, merged as
/// branch lockfiles are, so an install keeps the versions either side locked.
/// `None` when the file has no such markers, and an error when a side of it
/// doesn't parse.
pub fn merge_conflicted_lockfile(
    project_dir: &Path,
    manifest: &aube_manifest::PackageJson,
    options: ParseOptions,
) -> Option<Result<(LockfileGraph, LockfileKind), Error>> {
    let (path, kind) = lockfile_to_read(project_dir)?;
    let [ours, theirs] = conflict_sides(&read_lockfile(&path).ok()?)?;
    let parse = |side| or_empty(parse_one(&path, side, kind, manifest, options));
    Some(parse(ours).and_then(|mut merged| {
        merge_into(&mut merged, parse(theirs)?, &mut MergeReport::default());
        Ok((merged, kind))
    }))
}

/// A file with nothing about the project in it adds nothing to a merge.
fn or_empty(parsed: Result<LockfileGraph, Error>) -> Result<LockfileGraph, Error> {
    match parsed {
        Err(Error::NotFound(_)) => Ok(LockfileGraph::default()),
        parsed => parsed,
    }
}

/// Our text and theirs, from a file with Git conflict markers. What the diff3
/// styles put between `|||||||` and `=======`, the common ancestor, is in
/// neither.
fn conflict_sides(content: &str) -> Option<[String; 2]> {
    let mut sides = [String::new(), String::new()];
    let mut in_sides = [true, true];
    let mut conflicted = false;
    for line in content.split_inclusive('\n') {
        in_sides = match line.get(..7) {
            Some("<<<<<<<") => {
                conflicted = true;
                [true, false]
            }
            Some("|||||||") if conflicted => [false, false],
            Some("=======") if conflicted => [false, true],
            Some(">>>>>>>") if conflicted => [true, true],
            _ => {
                for (side, _) in sides.iter_mut().zip(in_sides).filter(|(_, on)| *on) {
                    side.push_str(line);
                }
                continue;
            }
        };
    }
    conflicted.then_some(sides)
}

/// Whether the current git branch matches `patterns`, as pnpm's name matcher
/// reads them (`?` is one character from pnpm 11). `false` without a branch:
/// no git, a detached HEAD, or no patterns.
pub fn current_branch_matches(project_dir: &Path, patterns: &[String]) -> bool {
    if patterns.is_empty() {
        return false;
    }
    let Some(branch) = crate::current_git_branch(project_dir) else {
        return false;
    };
    aube_util::name_match::NameMatcher::for_project(patterns).matches(&branch)
}

/// Whether `project_dir` has branch lockfiles of the lockfile an install reads.
pub fn has_branch_lockfiles(project_dir: &Path) -> bool {
    !discover_branch_lockfiles(project_dir, merge_target(project_dir)).is_empty()
}

/// The lockfile that branch lockfiles merge into, as `(stem, extension)`: pnpm's
/// in a project that has one, as the install reads it, else the tool's own.
fn merge_target(project_dir: &Path) -> (&'static str, &'static str) {
    let pnpm = match detect_existing_lockfile_kind(project_dir) {
        Some(kind) => kind == LockfileKind::Pnpm,
        None => aube_util::engine_context().read_branded_pnpm_config,
    };
    let basename = aube_util::embedder().lockfile_basename;
    match pnpm {
        true => ("pnpm-lock", "yaml"),
        false => basename.rsplit_once('.').unwrap_or((basename, "yaml")),
    }
}

/// The branch lockfiles `<stem>.<branch>.<extension>` of `project_dir`, sorted.
fn discover_branch_lockfiles(project_dir: &Path, (stem, ext): (&str, &str)) -> Vec<PathBuf> {
    let base = project_dir.join(format!("{stem}.{ext}"));
    let Some(Ok(entries)) = on_disk(&base).parent().map(std::fs::read_dir) else {
        return Vec::new();
    };
    let is_branch_file = |name: &str| {
        let branch = name.strip_prefix(stem).and_then(|it| it.strip_prefix('.'));
        let branch = branch.and_then(|it| it.strip_suffix(ext)?.strip_suffix('.'));
        branch.is_some_and(|branch| !branch.is_empty())
    };
    let mut out: Vec<PathBuf> = entries
        .filter_map(|entry| entry.ok())
        .filter(|entry| entry.file_name().to_str().is_some_and(is_branch_file))
        .map(|entry| project_dir.join(entry.file_name()))
        .collect();
    out.sort();
    out
}

/// Merge `src` into `dst`. Conflicts on `packages` are recorded into
/// `report.conflicts` and resolved by keeping the higher-semver entry.
fn merge_into(dst: &mut LockfileGraph, mut src: LockfileGraph, report: &mut MergeReport) {
    src.tell_aliases_apart_beside(Some(dst));
    // Packages: same `dep_path` with different `version` or `integrity`
    // is a conflict; resolve by higher semver.
    for (dep_path, incoming) in src.packages {
        match dst.packages.remove(&dep_path) {
            Some(existing) => {
                let version_diff = existing.version != incoming.version;
                let integrity_diff = existing.integrity != incoming.integrity;
                if version_diff || integrity_diff {
                    // Integrity mismatch on same version is a real
                    // supply chain signal. Means one branch fetched
                    // a tarball with different bytes than the other.
                    // Registry re-publish, mirror replay, or worse.
                    // Flag it LOUDER than a plain version conflict
                    // so the user actually investigates instead of
                    // just accepting "higher semver wins" silently.
                    let keep_existing = prefer_higher_version(&existing.version, &incoming.version);
                    let chosen = if keep_existing { existing } else { incoming };
                    let reason = if !version_diff && integrity_diff {
                        format!(
                            "INTEGRITY MISMATCH on same version {} (one branch may have \
                             a tampered or re-published tarball, investigate before \
                             trusting the merged lockfile)",
                            chosen.version
                        )
                    } else if version_diff && integrity_diff {
                        format!(
                            "version and integrity both differ, kept version {}",
                            chosen.version
                        )
                    } else {
                        format!("version differs, kept {}", chosen.version)
                    };
                    report.conflicts.push(format!("{dep_path}: {reason}"));
                    tracing::warn!(
                        code = aube_codes::warnings::WARN_AUBE_LOCKFILE_MERGE_CONFLICT,
                        "merge conflict on {dep_path}: {reason}"
                    );
                    dst.packages.insert(dep_path, chosen);
                } else {
                    // Identical. Put existing one back.
                    dst.packages.insert(dep_path, existing);
                }
            }
            None => {
                dst.packages.insert(dep_path, incoming);
            }
        }
    }

    // Importers: union by importer key. Same DirectDep name → keep the
    // one whose `dep_path` sorts higher by semver; same DirectDep name
    // with identical dep_path is a no-op.
    for (importer_key, incoming_deps) in src.importers {
        let entry = dst.importers.entry(importer_key.clone()).or_default();
        merge_direct_deps(entry, incoming_deps, &importer_key, report);
    }

    // Overrides / ignored / skipped / times / catalogs: union where
    // straightforward. Preserve base's `settings` header to keep
    // round-trip stability (the primary lockfile is authoritative for
    // header fields like `auto_install_peers`).
    for (k, v) in src.overrides {
        // Old code was or_insert which silently picked base on a
        // collision. User intent divergence dropped without a
        // peep. Now record the conflict when values differ, still
        // pick base for determinism but tell the user the other
        // branch wanted something else.
        match dst.overrides.get(&k) {
            None => {
                dst.overrides.insert(k, v);
            }
            Some(kept) if *kept != v => {
                report
                    .conflicts
                    .push(format!("override `{k}`: kept {kept} over {v}"));
            }
            Some(_) => {}
        }
    }
    for name in src.ignored_optional_dependencies {
        dst.ignored_optional_dependencies.insert(name);
    }
    for (key, incoming) in src.patched_dependencies {
        use std::collections::btree_map::Entry;
        // The hash sidecar travels with its path entry: whichever
        // side's path wins keeps that side's hash, so a `{hash, path}`
        // pair never ends up mixed across branches.
        let incoming_hash = src.patched_dependency_hashes.get(&key).cloned();
        match dst.patched_dependencies.entry(key) {
            Entry::Vacant(slot) => {
                if let Some(hash) = incoming_hash {
                    dst.patched_dependency_hashes
                        .insert(slot.key().clone(), hash);
                }
                slot.insert(incoming);
            }
            Entry::Occupied(slot) => {
                if slot.get() != &incoming {
                    report.conflicts.push(format!(
                        "patched dependency `{}`: kept {} over {}",
                        slot.key(),
                        slot.get(),
                        incoming
                    ));
                } else if let Some(hash) = incoming_hash {
                    dst.patched_dependency_hashes
                        .entry(slot.key().clone())
                        .or_insert(hash);
                }
            }
        }
    }
    let runtimes = src.runtimes.into_iter().flat_map(|(importer, pins)| {
        let named = move |(name, pin)| (importer.clone(), name, pin);
        pins.into_iter().map(named)
    });
    for (importer, name, incoming) in runtimes {
        use std::collections::btree_map::Entry;
        match dst.runtimes.entry(importer).or_default().entry(name) {
            Entry::Vacant(slot) => {
                slot.insert(incoming);
            }
            Entry::Occupied(mut slot) => {
                if slot.get().version != incoming.version {
                    report.conflicts.push(format!(
                        "runtime `{}`: kept {} over {}",
                        slot.key(),
                        slot.get().version,
                        incoming.version
                    ));
                    continue;
                }
                // Same resolved version: a silently-kept dst would
                // drop the incoming side's metadata. Surface specifier
                // disagreements and union the per-platform variants
                // (dst wins on target collisions) so a pin written on
                // another platform keeps its artifacts after a merge.
                if slot.get().specifier != incoming.specifier {
                    report.conflicts.push(format!(
                        "runtime `{}` specifier: kept {} over {}",
                        slot.key(),
                        slot.get().specifier,
                        incoming.specifier
                    ));
                }
                let dst_pin = slot.get_mut();
                for variant in incoming.variants {
                    // Push unless *every* target is already covered —
                    // `.any()` here would drop a multi-target variant
                    // whose targets are only partially covered.
                    let fully_covered = variant.targets.iter().all(|t| {
                        dst_pin
                            .variants
                            .iter()
                            .any(|dv| dv.targets.iter().any(|dt| dt == t))
                    });
                    if !fully_covered {
                        dst_pin.variants.push(variant);
                    }
                }
            }
        }
    }
    if let Some(names) = src.trusted_dependencies {
        let merged = dst.trusted_dependencies.get_or_insert_default();
        for name in names {
            if !merged.contains(&name) {
                merged.push(name);
            }
        }
    }
    for (importer_key, entries) in src.skipped_optional_dependencies {
        let merged = dst
            .skipped_optional_dependencies
            .entry(importer_key)
            .or_default();
        for (name, spec) in entries {
            merged.entry(name).or_insert(spec);
        }
    }
    for (key, incoming_time) in src.times {
        // Prefer the lexicographically-larger ISO-8601 timestamp —
        // matches "latest wins" without parsing.
        dst.times
            .entry(key)
            .and_modify(|existing| {
                if incoming_time > *existing {
                    *existing = incoming_time.clone();
                }
            })
            .or_insert(incoming_time);
    }
    for (cat_name, entries) in src.catalogs {
        // Catalog merge used to be silent first-write-wins. Two
        // branches bumping the same catalog pin (`react: ^18` vs
        // `^19`) left base untouched with zero user feedback.
        // Catalog drift is a root cause of "works on my branch,
        // fails in CI" since the bumped version never reaches the
        // merged lockfile. Record conflicts now.
        use std::collections::btree_map::Entry;
        let cat_label = cat_name.clone();
        let merged = dst.catalogs.entry(cat_name).or_default();
        for (name, entry) in entries {
            match merged.entry(name) {
                Entry::Vacant(slot) => {
                    slot.insert(entry);
                }
                Entry::Occupied(slot) => {
                    if slot.get().specifier != entry.specifier {
                        report.conflicts.push(format!(
                            "catalog `{}` entry `{}`: kept {} over {}",
                            cat_label,
                            slot.key(),
                            slot.get().specifier,
                            entry.specifier
                        ));
                    }
                }
            }
        }
    }
    dst.tell_aliases_apart();
}

fn merge_direct_deps(
    dst: &mut Vec<DirectDep>,
    incoming: Vec<DirectDep>,
    importer_key: &str,
    report: &mut MergeReport,
) {
    let mut by_name: BTreeMap<String, DirectDep> =
        dst.drain(..).map(|d| (d.name.clone(), d)).collect();
    for dep in incoming {
        match by_name.remove(&dep.name) {
            Some(existing) => {
                // Record the conflict when the user's declared
                // range differs between branches. Old code picked
                // the entry with the higher resolved dep_path
                // version silently, which overwrote the user's
                // manifest intent. If branch-A had "^1" and
                // branch-B had "^2", branch-B won but the user on
                // branch-A never learned their pin got clobbered
                // on merge.
                if existing.specifier != dep.specifier {
                    let importer_label = if importer_key.is_empty() {
                        "<root>".to_string()
                    } else {
                        importer_key.to_string()
                    };
                    let a = existing.specifier.as_deref().unwrap_or("<none>");
                    let b = dep.specifier.as_deref().unwrap_or("<none>");
                    report.conflicts.push(format!(
                        "importer `{importer_label}` dep `{}`: branches disagreed on \
                         specifier ({a} vs {b}), kept the one resolving to higher version",
                        dep.name
                    ));
                }
                let keep_existing = prefer_higher_version(
                    existing_version_from_dep_path(&existing),
                    existing_version_from_dep_path(&dep),
                );
                by_name.insert(dep.name.clone(), if keep_existing { existing } else { dep });
            }
            None => {
                by_name.insert(dep.name.clone(), dep);
            }
        }
    }
    dst.extend(by_name.into_values());
}

/// Extract the canonical `version` portion from a DirectDep's
/// `dep_path`. Used purely for "higher wins" tie-breaking during
/// direct-dep merging, so a best-effort parse is fine.
fn existing_version_from_dep_path(dep: &DirectDep) -> &str {
    // dep_path shape: `name@version` possibly followed by `(peer)...`
    // or `_<hashed-suffix>`. We want just the `version` portion
    // between the last `@` (there may be two for scoped packages) and
    // any trailing peer/hash marker.
    let after_at = match dep
        .dep_path
        .strip_prefix(&format!("{}@", dep.name))
        .or_else(|| dep.dep_path.rsplit_once('@').map(|(_, v)| v))
    {
        Some(rest) => rest,
        None => return &dep.dep_path,
    };
    // Strip peer suffix first (everything from the first `(`), then
    // the hashed marker if present.
    let after_at = plain_version(after_at);
    let without_peer = after_at.split_once('(').map(|(v, _)| v).unwrap_or(after_at);
    without_peer
        .split_once('_')
        .map(|(v, _)| v)
        .unwrap_or(without_peer)
}

/// Return `true` if `a` should be preferred over `b` (i.e. keep the
/// existing entry). Uses semver comparison; unparseable versions
/// fall back to string comparison so behavior is deterministic and
/// never panics.
fn prefer_higher_version(a: &str, b: &str) -> bool {
    match (
        node_semver::Version::parse(a),
        node_semver::Version::parse(b),
    ) {
        (Ok(va), Ok(vb)) => va >= vb,
        _ => a >= b,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::LockedPackage;

    /// Branch lockfiles merge into the lockfile an install reads, `pnpm-lock.yaml` in a
    /// project that has it, and those of the other kind stay.
    #[test]
    fn branch_lockfiles_merge_into_the_projects_own() {
        let empty = "lockfileVersion: '9.0'\n\nimporters:\n\n  .: {}\n";
        let branch = "lockfileVersion: '9.0'\n\nimporters:\n\n  .:\n    dependencies:\n      \
                      ms:\n        specifier: 2.1.3\n        version: 2.1.3\n\npackages:\n\n  \
                      ms@2.1.3:\n    resolution: {integrity: sha512-AAAA}\n\nsnapshots:\n\n  \
                      ms@2.1.3: {}\n";
        let manifest: aube_manifest::PackageJson =
            serde_json::from_str(r#"{"dependencies":{"ms":"2.1.3"}}"#).unwrap();
        for (base, merged, left) in [
            (
                "pnpm-lock.yaml",
                "pnpm-lock.feature.yaml",
                "aube-lock.feature.yaml",
            ),
            (
                "aube-lock.yaml",
                "aube-lock.feature.yaml",
                "pnpm-lock.feature.yaml",
            ),
        ] {
            let dir = tempfile::tempdir().unwrap();
            std::fs::write(dir.path().join(base), empty).unwrap();
            for file in [merged, left] {
                std::fs::write(dir.path().join(file), branch).unwrap();
            }
            let report = merge_branch_lockfiles(dir.path(), &manifest).unwrap();
            assert_eq!(report.merged_files, [dir.path().join(merged)], "{base}");
            assert!(dir.path().join(left).exists(), "{base}");
            let written = std::fs::read_to_string(dir.path().join(base)).unwrap();
            assert!(written.contains("ms@2.1.3"), "{base}: {written}");
        }
    }

    #[test]
    fn conflict_sides_are_each_side_with_what_both_share() {
        let merge = "a\n<<<<<<< HEAD\nours\n=======\ntheirs\n>>>>>>> branch\nz\n";
        let diff3 = merge.replace("=======", "||||||| base\nancestor\n=======");
        for content in [merge.to_string(), diff3, merge.replace('\n', "\r\n")] {
            let [ours, theirs] = conflict_sides(&content).unwrap();
            assert_eq!(ours.lines().collect::<Vec<_>>(), ["a", "ours", "z"]);
            assert_eq!(theirs.lines().collect::<Vec<_>>(), ["a", "theirs", "z"]);
        }
        assert!(conflict_sides("a\n=======\nb\n").is_none());
    }

    #[test]
    fn a_side_with_nothing_about_the_project_leaves_the_other() {
        let dir = tempfile::tempdir().unwrap();
        let env = "---\nimporters:\n\n  .:\n    configDependencies: {}\n\n---\n";
        let project = "lockfileVersion: '9.0'\n\nimporters:\n\n  .: {}\n\n  a: {}\n";
        let conflict = format!("{env}<<<<<<< HEAD\n=======\n{project}>>>>>>> theirs\n");
        std::fs::write(dir.path().join("pnpm-lock.yaml"), conflict).unwrap();
        let manifest = aube_manifest::PackageJson::default();
        let merged = merge_conflicted_lockfile(dir.path(), &manifest, ParseOptions::default());
        let (graph, _) = merged.unwrap().unwrap();
        assert!(graph.importers.contains_key("a"), "{:?}", graph.importers);
    }

    #[test]
    fn existing_version_from_dep_path_handles_forms() {
        let plain = DirectDep {
            name: "react".into(),
            dep_path: "react@18.2.0".into(),
            dep_type: crate::DepType::Production,
            specifier: None,
        };
        assert_eq!(existing_version_from_dep_path(&plain), "18.2.0");

        let nested = DirectDep {
            name: "react-dom".into(),
            dep_path: "react-dom@18.2.0(react@18.2.0)".into(),
            dep_type: crate::DepType::Production,
            specifier: None,
        };
        assert_eq!(existing_version_from_dep_path(&nested), "18.2.0");

        let hashed = DirectDep {
            name: "huge".into(),
            dep_path: "huge@1.0.0_abcdef0123".into(),
            dep_type: crate::DepType::Production,
            specifier: None,
        };
        assert_eq!(existing_version_from_dep_path(&hashed), "1.0.0");
    }

    #[test]
    fn merge_into_unions_disjoint_packages() {
        let mut dst = LockfileGraph::default();
        dst.packages.insert(
            "a@1.0.0".into(),
            LockedPackage {
                name: "a".into(),
                version: "1.0.0".into(),
                ..Default::default()
            },
        );
        let mut src = LockfileGraph::default();
        src.packages.insert(
            "b@2.0.0".into(),
            LockedPackage {
                name: "b".into(),
                version: "2.0.0".into(),
                ..Default::default()
            },
        );
        let mut report = MergeReport::default();
        merge_into(&mut dst, src, &mut report);
        assert!(dst.packages.contains_key("a@1.0.0"));
        assert!(dst.packages.contains_key("b@2.0.0"));
        assert!(report.conflicts.is_empty());
    }

    #[test]
    fn merge_into_keeps_an_alias_and_the_package_of_its_name_and_version() {
        let core = |alias_of: Option<&str>| {
            let dep_path = "core@1.0.0".to_string();
            let package = LockedPackage {
                name: "core".into(),
                version: "1.0.0".into(),
                integrity: Some(format!("sha512-{alias_of:?}")),
                alias_of: alias_of.map(str::to_string),
                dep_path: dep_path.clone(),
                ..Default::default()
            };
            LockfileGraph {
                packages: [(dep_path, package)].into(),
                ..Default::default()
            }
        };
        for (ours, theirs) in [(None, Some("other")), (Some("other"), None)] {
            let (mut merged, mut report) = (core(ours), MergeReport::default());
            merge_into(&mut merged, core(theirs), &mut report);
            let packages = merged.packages.iter();
            let packages: Vec<_> = packages
                .map(|(key, it)| (key.as_str(), it.alias_of.as_deref()))
                .collect();
            let expected = [
                ("core@1.0.0", None),
                ("core@npm:other@1.0.0", Some("other")),
            ];
            assert_eq!(packages, expected, "{ours:?} and {theirs:?}");
            assert!(report.conflicts.is_empty(), "{:?}", report.conflicts);
        }
    }

    #[test]
    fn merge_into_picks_higher_version_on_conflict() {
        let mut dst = LockfileGraph::default();
        dst.packages.insert(
            "pkg@1.0.0".into(),
            LockedPackage {
                name: "pkg".into(),
                version: "1.0.0".into(),
                integrity: Some("sha512-aaa".into()),
                ..Default::default()
            },
        );
        let mut src = LockfileGraph::default();
        // Same dep_path key, different version + integrity.
        src.packages.insert(
            "pkg@1.0.0".into(),
            LockedPackage {
                name: "pkg".into(),
                version: "2.0.0".into(),
                integrity: Some("sha512-bbb".into()),
                ..Default::default()
            },
        );
        let mut report = MergeReport::default();
        merge_into(&mut dst, src, &mut report);
        assert_eq!(dst.packages["pkg@1.0.0"].version, "2.0.0");
        assert_eq!(report.conflicts.len(), 1);
        assert!(report.conflicts[0].contains("2.0.0"));
    }

    #[test]
    fn prefer_higher_version_semver_order() {
        assert!(prefer_higher_version("2.0.0", "1.0.0"));
        assert!(!prefer_higher_version("1.0.0", "2.0.0"));
        // Fallback: string compare for non-semver tails.
        assert!(prefer_higher_version("workspace:z", "workspace:a"));
    }

    #[test]
    fn merge_into_preserves_patched_dependencies() {
        let mut dst = LockfileGraph::default();
        let mut src = LockfileGraph::default();
        src.patched_dependencies.insert(
            "lodash@4.17.21".into(),
            "patches/lodash@4.17.21.patch".into(),
        );
        let mut report = MergeReport::default();
        merge_into(&mut dst, src, &mut report);
        assert!(
            dst.patched_dependencies.contains_key("lodash@4.17.21"),
            "patched_dependencies entry was dropped on merge: {:?}",
            dst.patched_dependencies
        );
    }

    #[test]
    fn merge_into_preserves_trusted_dependencies() {
        let mut dst = LockfileGraph::default();
        let src = LockfileGraph {
            trusted_dependencies: Some(vec!["esbuild".into()]),
            ..Default::default()
        };
        let mut report = MergeReport::default();
        merge_into(&mut dst, src, &mut report);
        assert_eq!(dst.trusted_dependencies, Some(vec!["esbuild".to_string()]));
    }
}
