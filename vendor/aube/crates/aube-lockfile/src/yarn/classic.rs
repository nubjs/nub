use super::ResolutionReading;
use super::berry::{file_protocol_source, strip_hash_fragment};
use super::unlocked::{Direct, Read, left_by_an_entry, unlocked_resolutions};
use crate::{
    DepType, DirectDep, EXTRA_PRESERVE_TARBALL_URL, Error, LocalSource, LockedPackage,
    LockfileGraph, RemoteTarballSource, SectionPrecedence,
};
use aube_util::named_registry::aliased_version;
use aube_util::pkg::{NpmSpec, parse_npm_spec};
use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::{Path, PathBuf};

/// Parse a yarn classic (v1) lockfile's pre-read contents.
pub(super) fn parse_classic_str(
    path: &Path,
    content: &str,
    manifest: &aube_manifest::PackageJson,
) -> Result<LockfileGraph, Error> {
    let mut blocks = tokenize_blocks(content).map_err(|e| Error::parse(path, e))?;
    let project_dir = path.parent().unwrap_or_else(|| Path::new("."));

    // spec_to_dep_path maps each specifier (e.g. "is-odd@^3.0.0") to its
    // resolved dep_path ("is-odd@3.0.1"). Used for resolving direct deps
    // from package.json ranges and transitive dep references.
    let mut spec_to_dep_path: BTreeMap<String, String> = BTreeMap::new();
    let mut packages: BTreeMap<String, LockedPackage> = BTreeMap::new();
    // Under `strict_unsupported_source` (nub), a block whose source the
    // classic reader can't resolve (git, github shorthand, jsr, http
    // tarball, …) is RECORDED here (keyed by each of its specs) instead of
    // being reclassified to a registry `name@version` that 404s at fetch, so
    // the edge sites below can raise an eager fatal / warn+skip. Empty (and
    // inert) for standalone aube, which keeps the reclassify default.
    let strict = aube_util::embedder().strict_unsupported_source;
    let mut unsupported: BTreeMap<String, crate::UnsupportedSpec> = BTreeMap::new();
    let mut skipped_optional: BTreeMap<String, BTreeMap<String, String>> = BTreeMap::new();
    let resolution_targets = resolution_targets(manifest);
    let local_resolutions = local_resolutions(manifest);

    for block in &mut blocks {
        let version = block
            .fields
            .get("version")
            .ok_or_else(|| {
                Error::parse(
                    path,
                    format!("yarn.lock block {:?} has no version", block.specs),
                )
            })?
            .clone();

        // All specs in the key share one resolution. The first spec's name
        // classifies the source.
        let name = parse_spec_name(&block.specs[0]).ok_or_else(|| {
            Error::parse(
                path,
                format!(
                    "could not parse package name from yarn.lock spec '{}'",
                    block.specs[0]
                ),
            )
        })?;

        // A `link:` / `file:` / `portal:` spec points at a local on-disk
        // package, not a registry one — yarn records `version "0.0.0"`
        // and no `resolved` URL. Without a `LocalSource` the linker
        // treats it as a registry dep and builds a
        // `<name>/-/<name>-0.0.0.tgz` URL that 404s, aborting the whole
        // install. The dep_path is keyed by `LocalSource::dep_path` (the
        // FS-safe hashed form) exactly like the berry parser keys its
        // local packages.
        // Classify the block's source. All specs in a yarn.lock v1 block share
        // one resolution, so they classify identically; scan for the first
        // non-Registry signal (a `Local` source, or an `Unsupported` protocol).
        // The block's `resolved` URL carries the pinned commit for a git
        // source — yarn records the SHA there, not on the spec range (a
        // `github:owner/repo#7.0.0` spec resolves to a `…/tar.gz/<sha>`
        // archive) — so the classifier needs it to build a `LocalSource::Git`.
        let resolved = block.fields.get("resolved").map(String::as_str);
        let installed = installed_specs(block.specs.iter().collect(), &resolution_targets);
        let mut classic_src = installed
            .iter()
            .map(|spec| classic_local_source(spec, &name, resolved))
            .find(|source| *source != ClassicSource::Registry)
            .unwrap_or(ClassicSource::Registry);
        // Yarn fetches what `resolved` names, whatever the range is.
        if classic_src == ClassicSource::Registry
            && let Some(archive) = resolved.and_then(|it| it.strip_prefix("file:"))
        {
            classic_src = ClassicSource::Local(file_protocol_source(archive));
        }
        // A dependency that a `resolutions` entry sends to a local folder can be
        // recorded under its own pattern alone, with no `resolved`: the folder is in
        // the resolution. A link always is, with an empty `uid`, whatever the
        // dependency was.
        if resolved.is_none()
            && let Some(target) = local_resolutions.get(&name)
        {
            let linked = target.starts_with("link:")
                && block.fields.get("uid").is_some_and(|uid| uid.is_empty())
                && !matches!(classic_src, ClassicSource::Local(LocalSource::Link(_)));
            if classic_src == ClassicSource::Registry || linked {
                classic_src = classic_local_source(&format!("{name}@{target}"), &name, None);
            }
        }
        let local_source = match classic_src {
            ClassicSource::Registry => None,
            ClassicSource::Local(src) => Some(src),
            ClassicSource::Unsupported(protocol) => {
                if strict {
                    // Record under each spec and skip the block entirely (no
                    // registry package, no `spec_to_dep_path` entry), so a
                    // consumer raises a fatal / warn at the edge sites instead
                    // of resolving to a `name@version` that 404s at fetch.
                    for s in &block.specs {
                        unsupported.insert(
                            s.clone(),
                            crate::UnsupportedSpec {
                                name: name.clone(),
                                key: s.clone(),
                                protocol: protocol.clone(),
                            },
                        );
                    }
                    continue;
                }
                None
            }
        };
        if let Some(LocalSource::Directory(dir)) = &local_source {
            let deps = [&mut block.dependencies, &mut block.optional_dependencies];
            reread_local_ranges(deps, dir, project_dir);
        }
        // What follows `#` in `resolved` is an archive's SHA-1, but a git
        // source's commit.
        let (is_archive, in_repository) = match &local_source {
            None | Some(LocalSource::Tarball(_)) => (true, false),
            Some(LocalSource::RemoteTarball(tarball)) => (!tarball.git_hosted, tarball.git_hosted),
            Some(source) => (false, matches!(source, LocalSource::Git(_))),
        };
        let integrity = block.fields.get("integrity").cloned().or_else(|| {
            is_archive
                .then(|| resolved.and_then(resolved_sha1_integrity))
                .flatten()
        });
        // Yarn merges an npm alias into the block of the package it names
        // (`"string-width-cjs@npm:string-width@^4.2.0", string-width@^4.1.0:`).
        // Each name in the key gets a package of its own, as the npm and berry
        // readers give an alias one, so a spec always resolves to a package of
        // its own name. An alias keeps its name (it keys node_modules/<alias>/)
        // and carries the registry name in `alias_of`. So does each directory of
        // a git repository, which Yarn merges with the repository's root.
        let mut packages_of_block: Vec<(String, Option<LocalSource>, Vec<&String>)> = Vec::new();
        for spec in &block.specs {
            let spec_name = parse_spec_name(spec).unwrap_or_else(|| name.clone());
            let mut source = local_source.clone();
            if in_repository
                && installed.contains(&spec)
                && let ClassicSource::Local(own) = classic_local_source(spec, &spec_name, resolved)
            {
                source = Some(own);
            }
            if let Some(LocalSource::RemoteTarball(tarball)) = &mut source {
                tarball.integrity = integrity.clone().unwrap_or_default();
            }
            match packages_of_block
                .iter_mut()
                .find(|(n, s, _)| *n == spec_name && *s == source)
            {
                Some((.., specs)) => specs.push(spec),
                None => packages_of_block.push((spec_name, source, vec![spec])),
            }
        }
        for (name, local_source, specs) in packages_of_block {
            let alias_of = installed_specs(specs.clone(), &resolution_targets)
                .into_iter()
                .find_map(|s| parse_npm_alias_real_name(s))
                .filter(|real| *real != name);
            let dep_path = match (&local_source, &alias_of) {
                (Some(src), _) => src.dep_path(&name),
                (None, Some(package)) => format!("{name}@{}", aliased_version(package, &version)),
                (None, None) => format!("{name}@{version}"),
            };

            for spec in specs {
                spec_to_dep_path.insert(spec.clone(), dep_path.clone());
            }

            // Only insert the first occurrence; dedup is fine because yarn.lock
            // already guarantees unique (name, version) entries.
            if !packages.contains_key(&dep_path) {
                // Yarn records the declared ranges on each block's
                // `dependencies:` subsection exactly as they appear in the
                // package's own manifest — preserve them so re-emit keeps
                // the original specifiers.
                let declared: BTreeMap<String, String> = block
                    .dependencies
                    .iter()
                    .chain(block.optional_dependencies.iter())
                    .map(|(n, r)| (n.clone(), r.clone()))
                    .collect();
                // Without its commit a repository's web address looks like an
                // archive's.
                let tarball_url = match &local_source {
                    Some(LocalSource::Git(_)) => None,
                    _ => resolved.and_then(yarn_resolved_tarball_url),
                };
                let extra_meta = tarball_url
                    .as_deref()
                    .filter(|url| crate::is_outside_npm_registry(url))
                    .map(|_| {
                        BTreeMap::from([(
                            EXTRA_PRESERVE_TARBALL_URL.to_string(),
                            serde_json::Value::Bool(true),
                        )])
                    })
                    .unwrap_or_default();
                packages.insert(
                    dep_path.clone(),
                    LockedPackage {
                        name: name.clone(),
                        version: version.clone(),
                        version_unrecorded: super::stands_in_for_a_version(
                            local_source.as_ref(),
                            &version,
                        ),
                        integrity: integrity.clone(),
                        tarball_url,
                        // Store raw "name@range" pairs for now; resolve below.
                        dependencies: block
                            .dependencies
                            .iter()
                            .map(|(n, r)| (n.clone(), format!("{n}@{r}")))
                            .collect(),
                        optional_dependencies: block
                            .optional_dependencies
                            .iter()
                            .map(|(n, r)| (n.clone(), format!("{n}@{r}")))
                            .collect(),
                        dep_path,
                        declared_dependencies: declared,
                        declared_dependencies_known: true,
                        alias_of,
                        local_source: local_source.clone(),
                        extra_meta,
                        ..Default::default()
                    },
                );
            }
        }
    }

    // Discover the workspace members once, up front, so both the root
    // and member importers can recognize a dep on a SIBLING member.
    // Classic yarn.lock never records workspace members (they aren't
    // registry packages), so a member-to-member dependency is absent
    // from `spec_to_dep_path` and would otherwise be dropped — the
    // consumer then never gets the sibling symlinked into node_modules.
    // `member_versions` maps each member's package name → its on-disk
    // version; `member_manifests` carries the parsed manifests forward
    // so we don't re-read them when building each member's importer.
    let mut member_versions: BTreeMap<String, String> = BTreeMap::new();
    let mut member_dirs: BTreeMap<String, String> = BTreeMap::new();
    let mut projects = super::Projects::new();
    let mut member_manifests: Vec<(String, aube_manifest::PackageJson)> = Vec::new();
    let workspaces = manifest.workspaces.as_ref();
    let patterns = workspaces.map(|it| aube_workspace::yarn_1_patterns(it.patterns()));
    let matching = aube_workspace::packages_matching;
    for member_dir in super::discover_workspace_members(project_dir, patterns, matching) {
        let member_pj_path = project_dir.join(&member_dir).join("package.json");
        let Ok(member_pj) = aube_manifest::PackageJson::from_path(&member_pj_path) else {
            continue;
        };
        if let Some(name) = &member_pj.name {
            let version = member_pj.version.clone().unwrap_or_else(|| "0.0.0".into());
            let link = super::workspace_link_package(name, Path::new(&member_dir));
            let own = format!("{name}@{version}");
            projects.insert(link.dep_path, (own, PathBuf::from(&member_dir)));
            member_versions.insert(name.clone(), version);
            member_dirs.insert(name.clone(), member_dir.clone());
        }
        member_manifests.push((member_dir, member_pj));
    }

    // A dep on a workspace SIBLING links to the local member rather than
    // a registry tarball. Mirror the resolver's `named_member`
    // (aube-resolver `driver.rs`): a `workspace:`/`link:`/`portal:` spec
    // binds unconditionally for the `*`/`^`/`~`/empty sigils, and a bare
    // semver range binds when the member's version satisfies it. The callers
    // ask for it only where yarn.lock has no entry for the range.
    let workspace_link = |name: &str, range: &str| -> Option<String> {
        let version = member_versions.get(name)?;
        let matches = match range
            .strip_prefix("workspace:")
            .or_else(|| range.strip_prefix("link:"))
            .or_else(|| range.strip_prefix("portal:"))
        {
            Some("" | "*" | "^" | "~") => true,
            // `link:`/`portal:` to a member binds by name; the path tail
            // is the on-disk location, not a version constraint.
            Some(_) if range.starts_with("link:") || range.starts_with("portal:") => true,
            Some(rest) => super::version_satisfies(version, rest),
            None if range.is_empty() || range == "*" => true,
            None => super::version_satisfies(version, range),
        };
        let dir = Path::new(member_dirs.get(name)?);
        matches.then(|| super::workspace_link_package(name, dir).dep_path)
    };

    // Yarn looks for a workspace before it asks the lockfile, and leaves a frozen one with
    // an entry for a range that a workspace fits since. `resolutions` come first of all.
    let rules = resolutions(manifest);
    let member_before_entry = |name: &str, range: &str| -> Option<LockedPackage> {
        let dir = member_dirs.get(name)?;
        let (_, member) = member_manifests.iter().find(|(it, _)| it == dir)?;
        let version = member.version.as_deref()?;
        let mut rules = rules.iter().filter(|rule| rule.name == name);
        let range = match (rules.next(), rules.next()) {
            (None, _) => range,
            (Some(rule), None) if rule.is_for_every_dependency() => rule.target,
            _ => return None,
        };
        super::version_satisfies(version, range)
            .then(|| super::workspace_link_package(name, Path::new(dir)))
    };

    // Second pass: resolve transitive dep references to dep_paths. An
    // unsupported source on a `dependencies:` edge is an eager fatal; on an
    // `optionalDependencies:` edge it is warned and skipped. Active optional
    // edges are mirrored into `dependencies`, as the npm and pnpm readers do,
    // so graph walks and the linker see them while `filter_graph` can still
    // prune a platform mismatch through `optional_dependencies`.
    let mut links: BTreeMap<String, LockedPackage> = BTreeMap::new();
    let mut without_entry: BTreeSet<String> = BTreeSet::new();
    let mut resolved_deps: BTreeMap<String, BTreeMap<String, String>> = BTreeMap::new();
    let mut resolved_opts: BTreeMap<String, BTreeMap<String, String>> = BTreeMap::new();
    for (dep_path, pkg) in &packages {
        let mut deps: BTreeMap<String, String> = BTreeMap::new();
        let mut optional_deps: BTreeMap<String, String> = BTreeMap::new();
        for (name, raw_spec, optional) in pkg
            .dependencies
            .iter()
            .map(|(n, s)| (n, s, false))
            .chain(pkg.optional_dependencies.iter().map(|(n, s)| (n, s, true)))
        {
            let range = &raw_spec[name.len() + 1..];
            // Yarn binds a published package's dependency to a workspace
            // that satisfies it, and locks no entry for that.
            let mut link = member_before_entry(name, range);
            let locked =
                crate::resolve_dep_spec(raw_spec, optional, &spec_to_dep_path, &unsupported, path)?;
            if locked.is_none()
                && link.is_none()
                && workspace_link(name, range).is_some()
                && let Some(dir) = member_dirs.get(name)
            {
                link = Some(super::workspace_link_package(name, Path::new(dir)));
            }
            let tail = if let Some(link) = link {
                let tail = crate::npm::dep_path_tail(name, &link.dep_path).to_string();
                links.insert(link.dep_path.clone(), link);
                tail
            } else if let Some(resolved_path) = locked {
                crate::npm::dep_path_tail(name, &resolved_path).to_string()
            } else {
                // Keep the edge, pointing at nothing, as every reader does, so
                // `check_required_entries` reports it. An optional one stays too:
                // Yarn 1 resolves either kind from the registry instead of failing
                // (`fill_missing_entries` in the engine).
                without_entry.insert(name.clone());
                range.to_string()
            };
            if optional {
                optional_deps.insert(name.clone(), tail.clone());
            }
            deps.insert(name.clone(), tail);
        }
        resolved_deps.insert(dep_path.clone(), deps);
        resolved_opts.insert(dep_path.clone(), optional_deps);
    }
    for (dep_path, deps) in resolved_deps {
        if let Some(pkg) = packages.get_mut(&dep_path) {
            pkg.dependencies = deps;
            pkg.optional_dependencies = resolved_opts.remove(&dep_path).unwrap_or_default();
        }
    }

    // Build direct deps from the manifest, cross-referencing against
    // spec_to_dep_path; falling back to a workspace-sibling link.
    let mut direct: Vec<DirectDep> = Vec::new();
    let mut patterns: Vec<(String, String, String)> = Vec::new();
    let mut push_dep = |name: &str,
                        range: &str,
                        dep_type: DepType,
                        importer: &str,
                        into: &mut Vec<DirectDep>,
                        skipped: &mut BTreeMap<String, BTreeMap<String, String>>|
     -> Result<(), Error> {
        let locked_range = super::classic_range(range, importer, project_dir);
        let mut spec = format!("{name}@{locked_range}");
        // `nub pm use yarn` has written the root's own spelling (`file:./local/`).
        let own = format!("{name}@{range}");
        if importer == "."
            && !spec_to_dep_path.contains_key(&spec)
            && spec_to_dep_path.contains_key(&own)
        {
            spec = own;
        }
        let optional = matches!(dep_type, DepType::Optional);
        // `resolve_dep_spec`: `Some` when the spec resolves; `Err` for a
        // non-optional unsupported source (the eager fatal); `None` for a
        // genuine miss OR an optional unsupported source (warned inside).
        if let Some(mut dep_path) =
            crate::resolve_dep_spec(&spec, optional, &spec_to_dep_path, &unsupported, path)?
        {
            if let Some(link) = member_before_entry(name, range) {
                dep_path.clone_from(&link.dep_path);
                links.insert(link.dep_path.clone(), link);
            }
            patterns.push((importer.to_string(), name.to_string(), spec));
            into.push(DirectDep {
                name: name.to_string(),
                dep_path,
                dep_type,
                specifier: Some(range.to_string()),
            });
            return Ok(());
        }
        // An optional unsupported dep was warned + skipped; record it as a
        // consciously-skipped optional so a frozen install's drift check
        // tolerates the absent dep (same as a platform-filtered optional).
        if optional && unsupported.contains_key(&spec) {
            skipped
                .entry(importer.to_string())
                .or_default()
                .insert(name.to_string(), range.to_string());
            return Ok(());
        }
        if let Some(dep_path) = workspace_link(name, range) {
            patterns.push((importer.to_string(), name.to_string(), spec));
            into.push(DirectDep {
                name: name.to_string(),
                dep_path,
                dep_type,
                specifier: Some(range.to_string()),
            });
        }
        Ok(())
    };
    // A yarn.lock records a name declared in several sections once.
    let no_ignored = std::collections::BTreeSet::new();
    let yarn1 = crate::SectionPrecedence::Yarn1;
    for dep in crate::declared_dependencies(manifest, &no_ignored, yarn1, |_| false) {
        push_dep(
            dep.name,
            dep.range,
            dep.dep_type,
            ".",
            &mut direct,
            &mut skipped_optional,
        )?;
    }

    let mut importers = BTreeMap::new();
    importers.insert(".".to_string(), direct);

    // A yarn v1 yarn.lock is a flat resolution list with NO workspace /
    // importer structure — workspace membership lives only in the root
    // package.json `workspaces` globs plus the on-disk member
    // package.json files. Without reconstructing the members here, a
    // yarn-source workspace converts to a single lone `.` importer and
    // the target PM frozen-rejects (pnpm ERR_PNPM_OUTDATED_LOCKFILE on a
    // child package.json, npm "Missing" members, bun "lockfile had
    // changes"). Build each member's importer from the manifests
    // gathered above, cross-referencing its declared ranges against the
    // flat resolution list — and against the workspace siblings — the
    // same way the root importer is built.
    for (member_dir, member_pj) in &member_manifests {
        let mut member_direct: Vec<DirectDep> = Vec::new();
        for dep in crate::declared_dependencies(member_pj, &no_ignored, yarn1, |_| false) {
            push_dep(
                dep.name,
                dep.range,
                dep.dep_type,
                member_dir,
                &mut member_direct,
                &mut skipped_optional,
            )?;
        }
        importers.insert(member_dir.clone(), member_direct);
    }
    packages.extend(links);
    let direct = patterns.iter().map(|(importer, name, pattern)| {
        let mut members = member_manifests.iter();
        let member = members.find(|(dir, _)| dir == importer);
        Direct {
            importer,
            member: member.map(|(_, member)| member.name.as_deref().unwrap_or_default()),
            name,
            pattern: pattern.clone(),
        }
    });
    let read = Read {
        resolutions: &rules,
        direct: direct.collect(),
        locked: &spec_to_dep_path,
        left: left_by_an_entry(&spec_to_dep_path, &packages),
        without_entry: &without_entry,
        members: &member_versions,
    };
    let unlocked = unlocked_resolutions(&read, &mut importers, &mut packages);
    // Peers last: a candidate has to be something the declared graph installs.
    let reached = super::reached(importers.values().flatten(), &packages);
    let peers: Vec<(String, Vec<DirectDep>)> = std::iter::once((".".to_string(), manifest))
        .chain(member_manifests.iter().map(|(dir, pj)| (dir.clone(), pj)))
        .map(|(dir, pj)| {
            let peers = super::importer_peers(
                pj,
                &importers["."],
                &packages,
                &reached,
                workspace_link,
                true,
            );
            (dir, peers)
        })
        .collect();
    for (dir, peers) in peers {
        if let Some(direct) = importers.get_mut(&dir) {
            direct.extend(peers);
        }
    }
    super::settle_links(&mut importers, &mut packages, &projects);

    Ok(LockfileGraph {
        importers,
        packages,
        skipped_optional_dependencies: skipped_optional,
        unlocked_resolutions: unlocked,
        ..Default::default()
    })
}

/// Give the `file:` and `link:` dependencies of the folder `dir` the ranges their
/// entries have. Yarn records them as paths into its cache, where the folder's copy
/// was, and reads the folder's own manifest again on every install.
fn reread_local_ranges(deps: [&mut BTreeMap<String, String>; 2], dir: &Path, root: &Path) {
    let is_path = |range: &str| range.starts_with("file:") || range.starts_with("link:");
    if !deps
        .iter()
        .any(|it| it.values().any(|range| is_path(range)))
    {
        return;
    }
    let manifest = root.join(dir).join("package.json");
    let Ok(manifest) = aube_manifest::PackageJson::from_path(&manifest) else {
        return;
    };
    for (name, range) in deps.into_iter().flatten() {
        let optional = manifest.optional_dependencies.get(name);
        if is_path(range)
            && let Some(declared) = optional.or_else(|| manifest.dependencies.get(name))
        {
            *range = super::classic_range(declared, &dir.to_string_lossy(), root).into_owned();
        }
    }
}

#[derive(Debug)]
struct Block {
    /// Specifier keys: each is a "name@range" string.
    specs: Vec<String>,
    /// Flat scalar fields (version, resolved, integrity, etc.)
    fields: BTreeMap<String, String>,
    /// Nested dependencies section: name -> range
    dependencies: BTreeMap<String, String>,
    /// Nested `optionalDependencies:` section: name -> range. Yarn v1
    /// records every platform variant here (`@rolldown/binding-*`,
    /// `@esbuild/*`) with no `os`/`cpu`, deciding installability from
    /// each package's own manifest at install time.
    optional_dependencies: BTreeMap<String, String>,
}

/// Tokenize the yarn.lock body into blocks. This is a line-based parser that
/// recognizes:
/// - Comments (`# …`) and blank lines
/// - Header lines ending in `:` (block keys)
/// - Fields indented with 2 spaces
/// - Nested `dependencies:` / `optionalDependencies:` sections indented with 4 spaces
fn tokenize_blocks(content: &str) -> Result<Vec<Block>, String> {
    #[derive(Clone, Copy, PartialEq)]
    enum Section {
        None,
        Deps,
        OptionalDeps,
    }
    let mut blocks: Vec<Block> = Vec::new();
    let mut current: Option<Block> = None;
    let mut section = Section::None;

    for (lineno, raw_line) in content.lines().enumerate() {
        let line_num = lineno + 1;

        // Strip trailing whitespace but preserve leading indentation
        let line = raw_line.trim_end();
        if line.trim().is_empty() || line.trim_start().starts_with('#') {
            continue;
        }

        let indent = line.len() - line.trim_start().len();

        // Top-level: block header (one or more comma-separated specs ending in `:`)
        if indent == 0 {
            if let Some(b) = current.take() {
                blocks.push(b);
            }
            section = Section::None;

            let header = line.trim_end_matches(':').trim();
            if !line.ends_with(':') {
                return Err(format!(
                    "line {line_num}: expected block header ending in ':', got '{line}'"
                ));
            }

            let specs = parse_header_specs(header).map_err(|e| format!("line {line_num}: {e}"))?;
            current = Some(Block {
                specs,
                fields: BTreeMap::new(),
                dependencies: BTreeMap::new(),
                optional_dependencies: BTreeMap::new(),
            });
            continue;
        }

        let block = current.as_mut().ok_or_else(|| {
            format!("line {line_num}: unexpected indented content before any block header")
        })?;

        if indent == 2 {
            section = Section::None;
            let body = line.trim_start();

            // Nested section markers. Any other 2-space section header
            // (`peerDependencies:`, …) is skipped along with its entries.
            if body.ends_with(':') {
                section = match body.trim_end_matches(':').trim() {
                    "dependencies" => Section::Deps,
                    "optionalDependencies" => Section::OptionalDeps,
                    _ => Section::None,
                };
                continue;
            }

            let (key, value) = split_key_value(body)
                .ok_or_else(|| format!("line {line_num}: could not parse '{body}'"))?;
            block.fields.insert(key, value);
        } else if indent >= 4 && section != Section::None {
            let body = line.trim_start();
            let (name, range) = split_key_value(body)
                .ok_or_else(|| format!("line {line_num}: could not parse dep '{body}'"))?;
            if section == Section::Deps {
                block.dependencies.insert(name, range);
            } else {
                block.optional_dependencies.insert(name, range);
            }
        }
        // Deeper indents outside a tracked section are ignored.
    }

    if let Some(b) = current.take() {
        blocks.push(b);
    }

    Ok(blocks)
}

/// Parse a header like `"foo@^1.0.0", "foo@^1.1.0"` or `foo@^1.0.0` into specs.
fn parse_header_specs(header: &str) -> Result<Vec<String>, String> {
    let mut specs = Vec::new();
    // A range can hold a comma of its own (`"foo@>=1.0.0, <2.0.0"`). Yarn quotes
    // any spec that does.
    let mut quoted = false;
    for raw in header.split(|c| {
        quoted ^= c == '"';
        c == ',' && !quoted
    }) {
        let s = raw.trim();
        let unquoted = unquote_yarn_scalar(s);
        if unquoted.is_empty() {
            return Err(format!("empty spec in header '{header}'"));
        }
        specs.push(unquoted.to_string());
    }
    if specs.is_empty() {
        return Err(format!("no specs parsed from header '{header}'"));
    }
    Ok(specs)
}

/// Split a body line like `version "1.2.3"` or `foo "^1.0.0"` into (key, value).
/// Values may be quoted or unquoted.
fn split_key_value(line: &str) -> Option<(String, String)> {
    let (key, rest) = line.split_once(char::is_whitespace)?;
    let value = rest.trim();
    Some((
        unquote_yarn_scalar(key).to_string(),
        unquote_yarn_scalar(value).to_string(),
    ))
}

fn unquote_yarn_scalar(value: &str) -> &str {
    if (value.starts_with('"') && value.ends_with('"') && value.len() >= 2)
        || (value.starts_with('\'') && value.ends_with('\'') && value.len() >= 2)
    {
        &value[1..value.len() - 1]
    } else {
        value
    }
}

/// The `sha1-` SRI of a `resolved "<url>#<sha1>"` fragment: what Yarn 1
/// verifies the tarball against when the entry has no `integrity`, as every
/// lockfile written before Yarn 1.10 does.
pub(super) fn resolved_sha1_integrity(resolved: &str) -> Option<String> {
    use base64::Engine;
    let (_, hex) = resolved.rsplit_once('#')?;
    if hex.len() != 40 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let digest: Vec<u8> = (0..40)
        .step_by(2)
        .map(|i| u8::from_str_radix(&hex[i..i + 2], 16))
        .collect::<Result<_, _>>()
        .ok()?;
    Some(format!(
        "sha1-{}",
        base64::engine::general_purpose::STANDARD.encode(digest)
    ))
}

fn yarn_resolved_tarball_url(resolved: &str) -> Option<String> {
    let url = resolved.split_once('#').map_or(resolved, |(url, _)| url);
    if crate::parse_git_spec(url).is_some() {
        return None;
    }
    if !crate::is_outside_npm_registry(url) {
        return None;
    }
    LocalSource::looks_like_remote_tarball_url(url).then(|| url.to_string())
}

fn http_url_host(url: &str) -> Option<String> {
    let rest = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))?;
    let authority = rest
        .split_once('/')
        .map_or(rest, |(authority, _)| authority);
    let host_port = authority
        .rsplit_once('@')
        .map_or(authority, |(_, host)| host);
    Some(
        host_port
            .split_once(':')
            .map_or(host_port, |(host, _)| host)
            .to_ascii_lowercase(),
    )
}

/// The specs of a block that say what is installed: all of them, or those that are a
/// target of `resolutions`, which replaces what the others ask for. Yarn 1 lists the
/// target as the manifest spells it.
fn installed_specs<'a>(mut specs: Vec<&'a String>, targets: &BTreeSet<String>) -> Vec<&'a String> {
    if specs.iter().any(|spec| targets.contains(*spec)) {
        specs.retain(|spec| targets.contains(*spec));
    }
    specs
}

/// One of the root's `resolutions`. Yarn 1 keys it by a glob for a dependency path
/// (`parent/**/name`), whose last segment, with its scope, is the name. A bare name
/// stands for `**/name`.
pub(super) struct Resolution<'a> {
    pub key: &'a str,
    pub name: String,
    path: Vec<&'a str>,
    pub target: &'a str,
}

impl<'a> Resolution<'a> {
    fn new(key: &'a str, target: &'a str) -> Self {
        let mut path: Vec<&str> = key.split('/').collect();
        let name = match path.as_slice() {
            [.., scope, last] if scope.starts_with('@') => format!("{scope}/{last}"),
            [.., last] => last.to_string(),
            [] => String::new(),
        };
        if name == key {
            path.insert(0, "**");
        }
        Self {
            key,
            name,
            path,
            target,
        }
    }

    pub fn is_for_every_dependency(&self) -> bool {
        self.path.join("/") == format!("**/{}", self.name)
    }

    /// What Yarn has the target under in the lockfile, whatever the dependency asks for.
    pub fn pattern(&self) -> String {
        format!("{}@{}", self.name, self.target)
    }

    /// Whether Yarn goes by it. It leaves out, with a warning, a path that ends in a slash
    /// or an asterisk and a value that is neither a range nor a place, such as a tag.
    pub fn is_followed(&self) -> bool {
        let is_path = !self.key.ends_with(['/', '*']) && !self.key.contains("//");
        let is_target = match classic_local_source(&self.pattern(), &self.name, None) {
            ClassicSource::Registry => {
                let range = self.target.trim();
                range.is_empty()
                    || range.starts_with("npm:")
                    || aube_semver::parse_range(range).is_ok()
            }
            ClassicSource::Local(source) => !matches!(source, LocalSource::Portal(_)),
            ClassicSource::Unsupported(protocol) => protocol == "git",
        };
        is_path && is_target
    }

    /// Whether `package` is what this asks for, also where the lockfile has it under another
    /// pattern alone. A link can be to the workspace member of that name, which has the version
    /// `member`. The commit of a repository is only known from an entry of its own.
    pub fn can_be(&self, package: &LockedPackage, member: Option<&str>) -> bool {
        let source = package.local_source.as_ref();
        match classic_local_source(&self.pattern(), &self.name, None) {
            ClassicSource::Registry => {
                let (name, range) = match parse_npm_spec(self.target) {
                    Some(NpmSpec::Alias { name, range }) => (name, range.unwrap_or_default()),
                    Some(NpmSpec::Range(range)) => (self.name.as_str(), range),
                    None => (self.name.as_str(), self.target),
                };
                let version = match source {
                    None if package.registry_name() == name => Some(package.version.as_str()),
                    Some(LocalSource::Link(_)) if self.name == name => member,
                    _ => None,
                };
                version.is_some_and(|version| super::version_satisfies(version, range))
            }
            ClassicSource::Local(target) => {
                source.is_some_and(|it| it.dep_path(&self.name) == target.dep_path(&self.name))
            }
            ClassicSource::Unsupported(_) => false,
        }
    }

    /// Where in the path the package `name` leads from any place in `at`, and past its
    /// end where the path names that package.
    fn enter(&self, at: &BTreeSet<usize>, name: &str) -> BTreeSet<usize> {
        name.split('/').fold(at.clone(), |at, segment| {
            let mut next = BTreeSet::new();
            for mut place in at {
                while self.path.get(place) == Some(&"**") {
                    next.insert(place);
                    place += 1;
                }
                let is_match = self.path.get(place).is_some_and(|it| {
                    let is_glob = it.contains(['*', '?', '[']);
                    let glob = is_glob.then(|| glob::Pattern::new(it));
                    glob.map_or(*it == segment, |it| it.is_ok_and(|it| it.matches(segment)))
                });
                if is_match {
                    next.insert(place + 1);
                }
            }
            next
        })
    }
}

fn resolutions(manifest: &aube_manifest::PackageJson) -> Vec<Resolution<'_>> {
    let Some(serde_json::Value::Object(rules)) = manifest.extra.get("resolutions") else {
        return Vec::new();
    };
    let rules = rules
        .iter()
        .filter_map(|(key, target)| Some(Resolution::new(key, target.as_str()?)));
    rules.collect()
}

/// A range in the key gets to be a part of the package's name, which none has.
pub(super) fn read_resolution(key: &str, target: &str) -> ResolutionReading {
    let entry = Resolution::new(key, target);
    let has_range = entry.name.chars().skip(1).any(|it| it == '@');
    match entry.is_followed() {
        false => ResolutionReading::Ignored,
        true if has_range => ResolutionReading::Refused,
        true => ResolutionReading::Followed,
    }
}

fn resolution_targets(manifest: &aube_manifest::PackageJson) -> BTreeSet<String> {
    let rules = resolutions(manifest).into_iter();
    rules
        .map(|rule| format!("{}@{}", rule.name, rule.target))
        .collect()
}

/// The `resolutions` that send a package to a local folder, by package name. A name
/// sent to two different places is left out.
fn local_resolutions(manifest: &aube_manifest::PackageJson) -> BTreeMap<String, String> {
    let mut targets: BTreeMap<String, Option<&str>> = BTreeMap::new();
    for Resolution { name, target, .. } in resolutions(manifest) {
        if !["link:", "file:", "portal:"]
            .iter()
            .any(|p| target.starts_with(p))
        {
            continue;
        }
        targets
            .entry(name)
            .and_modify(|t| {
                if *t != Some(target) {
                    *t = None;
                }
            })
            .or_insert(Some(target));
    }
    targets
        .into_iter()
        .filter_map(|(name, target)| Some((name, target?.to_string())))
        .collect()
}

/// Extract the package name from a spec like `foo@^1.0.0` or `@scope/pkg@^1.0.0`.
pub(super) fn parse_spec_name(spec: &str) -> Option<String> {
    if let Some(rest) = spec.strip_prefix('@') {
        // Scoped package: find the '@' that comes after the '/'
        let slash = rest.find('/')?;
        let after_slash = &rest[slash + 1..];
        let at = after_slash.find('@')?;
        Some(format!("@{}", &rest[..slash + 1 + at]))
    } else {
        let at = spec.find('@')?;
        Some(spec[..at].to_string())
    }
}

/// How the classic reader classifies a spec's source.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum ClassicSource {
    /// A registry-resolvable spec: a semver range, a dist-tag, or an `npm:`
    /// alias (the real name rides on `alias_of`). Resolves via `name@version`.
    Registry,
    /// A source outside the registry: a local one (`link:`/`file:`/`portal:`)
    /// the linker materializes directly, a git dep, or a tarball URL.
    Local(LocalSource),
    /// A source the classic reader cannot resolve from a yarn.lock — `jsr:`,
    /// an unknown protocol, or a git dep whose `resolved` URL carries no
    /// pinned commit. Reclassifying it to `name@version` would 404 at fetch.
    /// Carries the protocol token for the diagnostic. Git deps with a pinned
    /// `resolved` are NOT here — they classify as [`ClassicSource::Local`]
    /// via [`classic_git_source`].
    Unsupported(String),
}

/// Build the git [`LocalSource`] for a classic block from its `resolved`
/// field. yarn 1.22 records the pinned commit on `resolved`, not the spec
/// range, in two shapes: a `git+<transport>://…#<sha>` URL → a plain
/// `LocalSource::Git` (cloned + checked out at the SHA); and a hosted-
/// shorthand's flat codeload archive (`https://codeload.<host>/…/<sha>`) →
/// `RemoteTarball { git_hosted: true }`, the same stand-in the pnpm v9 reader
/// produces and the yarn/npm writers re-derive a git form from. Returns
/// `None` when `resolved` is absent or holds no pinned commit, so the caller
/// keeps the block `Unsupported` (a frozen install can't reproduce an
/// unpinned git source).
fn classic_git_source(resolved: Option<&str>) -> Option<LocalSource> {
    let resolved = resolved?;
    if let Some(git) = crate::npm::local_git_source_from_resolved(resolved) {
        return Some(git);
    }
    crate::parse_hosted_git_tarball(resolved).map(|_| {
        LocalSource::RemoteTarball(RemoteTarballSource {
            url: resolved.to_string(),
            integrity: String::new(),
            git_hosted: true,
        })
    })
}

/// Whether Yarn 1 takes an `http(s)` range for a repository, whose `resolved`
/// ends in the commit, and not for a tarball, whose `resolved` ends in its
/// SHA-1. Nothing else in the block tells the two apart, so this is Yarn's own
/// rule (`GitResolver.isVersion`): a path that ends in `.git`, or two segments
/// after a host it knows.
fn yarn_clones(range: &str) -> bool {
    let url = strip_hash_fragment(range);
    let on_git_host = http_url_host(url).is_some_and(|host| {
        ["github.com", "gitlab.com", "bitbucket.com", "bitbucket.org"].contains(&host.as_str())
    });
    let after_scheme = url.split_once("://").map_or(url, |(_, rest)| rest);
    let segments = after_scheme
        .split('/')
        .filter(|segment| !segment.is_empty());
    url.ends_with(".git") || (on_git_host && segments.count() == 3)
}

/// Classify a yarn-classic spec's source. Classic encodes the protocol in
/// the spec *range* (`name@link:./path`, `name@user/repo#ref`,
/// `name@git+https://…`) rather than a separate `resolution:` field the way
/// berry does. `resolved` is the block's `resolved` URL — the only place the
/// pinned git commit lives — passed through so a git range resolves to a
/// proper `LocalSource::Git` instead of an abort.
pub(super) fn classic_local_source(
    spec: &str,
    name: &str,
    resolved: Option<&str>,
) -> ClassicSource {
    let Some(range) = spec.strip_prefix(name).and_then(|r| r.strip_prefix('@')) else {
        // Not a `name@…` spec (malformed block); keep the historical
        // registry default rather than inventing an unsupported source.
        return ClassicSource::Registry;
    };
    // A git range is resolvable: pin it from the block's `resolved` URL.
    // Falls back to `Unsupported("git")` only when no commit is recorded.
    let git = || {
        classic_git_source(resolved).map_or_else(
            || ClassicSource::Unsupported("git".to_string()),
            |source| ClassicSource::Local(crate::source::with_declared_subpath(source, range)),
        )
    };
    match range.split_once(':') {
        // `C:\lib`: a drive, which would pass for a protocol below.
        Some(_) if aube_util::pkg::is_path_spec(range) => {
            ClassicSource::Local(file_protocol_source(range))
        }
        Some(("link", body)) => {
            ClassicSource::Local(LocalSource::Link(PathBuf::from(strip_hash_fragment(body))))
        }
        Some(("file", body)) => ClassicSource::Local(file_protocol_source(body)),
        Some(("portal", body)) => ClassicSource::Local(LocalSource::Portal(PathBuf::from(
            strip_hash_fragment(body),
        ))),
        // `npm:` is a registry alias (resolves via `alias_of`) — NOT a local
        // or unsupported source. Must be matched before the github-shorthand
        // rule below, since an alias body can contain `/` (`npm:@scope/x@1`).
        Some(("npm", _)) => ClassicSource::Registry,
        // A `user/repo#semver:<range>` github shorthand splits on the
        // `#semver:` colon, so its "protocol" carries the `/` — same git
        // source as the no-colon `user/repo#ref` form below.
        Some((protocol, _)) if protocol.contains('/') => git(),
        Some(("http" | "https", _)) if yarn_clones(range) => git(),
        Some(("http" | "https", _)) => {
            ClassicSource::Local(LocalSource::RemoteTarball(RemoteTarballSource {
                url: strip_hash_fragment(range).to_string(),
                integrity: String::new(),
                git_hosted: false,
            }))
        }
        // An explicit protocol that maps to a git spec (git+https/git+ssh/
        // git/ssh/github:/gitlab:/bitbucket:) is a resolvable git source;
        // anything else (jsr/unknown) the classic reader genuinely can't
        // resolve from yarn.lock.
        Some((_, _)) if crate::parse_git_spec(range).is_some() => git(),
        Some((protocol, _)) => ClassicSource::Unsupported(protocol.to_string()),
        // No protocol colon: a bare semver/dist-tag is registry-resolvable, but
        // a `/`-bearing range is a github shorthand (`user/repo#ref`) — a git
        // source — or a path from the root (`./local`). A registry range never
        // contains `/`.
        None if range.contains('/') => match crate::parse_git_spec(range) {
            Some(_) => git(),
            None => ClassicSource::Local(file_protocol_source(range)),
        },
        None => ClassicSource::Registry,
    }
}

/// Detect a yarn npm-protocol alias spec like
/// `<alias>@npm:<real-name>@<version-or-range>` and return the real
/// registry name. Returns `None` for non-aliased specs (the common case).
///
/// Yarn lets a consumer rename a dep on import — `react-loadable: "npm:@docusaurus/react-loadable@5.5.2"`
/// installs `@docusaurus/react-loadable` under `node_modules/react-loadable/`.
/// The lockfile records the alias as the spec key; without surfacing the
/// real name into [`LockedPackage::alias_of`], every registry/store call
/// site would hit the alias-qualified URL and 404.
pub(super) fn parse_npm_alias_real_name(spec: &str) -> Option<String> {
    let after_alias = if let Some(rest) = spec.strip_prefix('@') {
        let slash = rest.find('/')?;
        let after_slash = &rest[slash + 1..];
        let at = after_slash.find('@')?;
        &after_slash[at + 1..]
    } else {
        let at = spec.find('@')?;
        &spec[at + 1..]
    };
    let after_protocol = after_alias.strip_prefix("npm:")?;
    if let Some(rest) = after_protocol.strip_prefix('@') {
        let slash = rest.find('/')?;
        let after_slash = &rest[slash + 1..];
        let at = after_slash.find('@')?;
        Some(format!("@{}", &rest[..slash + 1 + at]))
    } else {
        let at = after_protocol.find('@')?;
        Some(after_protocol[..at].to_string())
    }
}

// ---------------------------------------------------------------------------
// Writer: flat LockfileGraph → yarn.lock v1
// ---------------------------------------------------------------------------

/// Whether `range` asks for a git repository, a hosted one's page
/// (`https://github.com/user/repo#ref`) included, which every package manager clones.
fn is_git_range(range: &str) -> bool {
    let url = range.split_once('#').map_or(range, |(url, _)| url);
    crate::parse_git_spec(range).is_some() || crate::parse_hosted_git(url).is_some()
}

/// The `resolved "<url>"` value yarn v1 writes for a git dependency: which one goes by
/// how `declared`, the block's range, asks for it.
///
/// A hosted shorthand (`owner/repo#ref`, `github:owner/repo#ref`) gets the host's
/// archive of the commit, which yarn fetches as a tarball. A URL is repeated with the
/// commit for its fragment, and yarn's GitFetcher fails with `Commit hash required`
/// without one. `None` when the source has no commit to pin.
fn yarn_git_resolved(git: &crate::GitSource, declared: &str) -> Option<String> {
    let commit = &git.resolved;
    if commit.is_empty() {
        return None;
    }
    if declared.contains("://") || declared.starts_with("git@") {
        let url = declared.split_once('#').map_or(declared, |(url, _)| url);
        return Some(format!("{url}#{commit}"));
    }
    let archive = crate::parse_hosted_git(&git.url).and_then(|host| host.tarball_url(commit));
    // bun records seven digits of the commit, which only git can look up, and yarn
    // reads the address as git's by its `git+`.
    archive.or_else(|| {
        let url = git.url.strip_prefix("git+").unwrap_or(&git.url);
        Some(format!("git+{url}#{commit}"))
    })
}

/// `text` as yarn v1 writes a key or a value: quoted unless it starts with a letter
/// and holds nothing its parser would stop at.
fn classic_token(text: &str) -> String {
    let bare = text.starts_with(|c: char| c.is_ascii_alphabetic())
        && !text.starts_with("true")
        && !text.starts_with("false")
        && !text.contains(|c: char| c.is_whitespace() || ":\\\",[]".contains(c));
    if bare {
        return text.to_string();
    }
    serde_json::Value::from(text).to_string()
}

/// A lookup yarn makes, and the key of the package the lockfile has for it.
struct Request {
    /// The key of the package whose entry asks, `None` where the manifest of a project or
    /// of a linked or copied folder does.
    asker: Option<String>,
    name: String,
    range: String,
    key: String,
}

/// What each project asks yarn for, the root first, and what yarn looks up for the root's
/// `resolutions`: the target of each, whatever the dependents ask for. The root's
/// `manifest` may hold an unsaved edit. For a member that can't be read the lockfile's
/// specifier stands in, which can be an override's.
///
/// The second value has the target of a rule by the key of the package it names, for one
/// that isn't the registry's.
fn project_requests(
    graph: &LockfileGraph,
    canonical: &BTreeMap<String, &LockedPackage>,
    manifest: &aube_manifest::PackageJson,
    root: &Path,
) -> (VecDeque<Request>, BTreeMap<String, String>) {
    let mut requests = VecDeque::new();
    let mut targets = BTreeMap::new();
    let mut direct = Vec::new();
    for (importer, deps) in &graph.importers {
        let member = (importer != ".")
            .then(|| root.join(importer).join("package.json"))
            .and_then(|path| aube_manifest::PackageJson::from_path(&path).ok());
        let manifest = match importer.as_str() {
            "." => Some(manifest),
            _ => member.as_ref(),
        };
        let ignored = BTreeSet::new();
        let declared: Option<BTreeMap<&str, &str>> = manifest.map(|manifest| {
            crate::declared_dependencies(manifest, &ignored, SectionPrecedence::Yarn1, |_| false)
                .map(|dep| (dep.name.as_str(), dep.range.as_str()))
                .collect()
        });
        let project = (importer != ".").then(|| {
            let name = member.as_ref().and_then(|member| member.name.clone());
            name.unwrap_or_default()
        });
        for dep in deps {
            let key = crate::npm::canonical_key_from_dep_path(&dep.dep_path);
            direct.push((project.clone(), dep.name.as_str(), key));
            let range = match &declared {
                Some(declared) => declared.get(dep.name.as_str()).copied(),
                None => dep.specifier.as_deref(),
            };
            if let Some(range) = range {
                requests.push_back(Request {
                    asker: None,
                    name: dep.name.clone(),
                    range: super::classic_range(range, importer, root).into_owned(),
                    key: crate::npm::canonical_key_from_dep_path(&dep.dep_path),
                });
            }
        }
    }
    let rules = resolutions(manifest);
    let locked = resolved_to(&rules, &direct, canonical, root);
    for (rule, locked) in rules.into_iter().zip(locked) {
        let answers = |(_, pkg): &(&String, &&LockedPackage)| {
            pkg.name == rule.name && graph.may_be_pick(pkg, rule.target)
        };
        // yarn looks up one that names no dependency too.
        let named = canonical.iter().filter(|(key, _)| locked.contains(*key));
        let newest =
            |found: &(&String, &&LockedPackage)| node_semver::Version::parse(&found.1.version).ok();
        let pick = named.filter(answers).max_by_key(newest);
        let pick = pick.or_else(|| canonical.iter().filter(answers).max_by_key(newest));
        if let Some((key, _)) = pick {
            if LocalSource::parse(rule.target, root).is_some() {
                let target = targets.entry(key.clone());
                target.or_insert_with(|| rule.target.to_string());
            }
            requests.push_back(Request {
                asker: None,
                key: key.clone(),
                range: rule.target.to_string(),
                name: rule.name,
            });
        }
    }
    (requests, targets)
}

/// The keys of the packages that the dependencies each of `rules` decides are locked to.
/// The first rule that names a dependency decides it.
///
/// `direct` has the dependencies of the projects, with the project's name for a member.
/// yarn puts a package of its own above the members, so only a path that opens with `**`
/// names what is below one. What the root itself depends on is not up for resolution.
fn resolved_to(
    rules: &[Resolution],
    direct: &[(Option<String>, &str, String)],
    canonical: &BTreeMap<String, &LockedPackage>,
    root: &Path,
) -> Vec<BTreeSet<String>> {
    let mut locked = vec![BTreeSet::new(); rules.len()];
    let mut by_name: BTreeMap<&str, Vec<usize>> = BTreeMap::new();
    for (index, rule) in rules.iter().enumerate() {
        by_name.entry(&rule.name).or_default().push(index);
    }
    let mut below: BTreeMap<String, Vec<(&str, Option<String>)>> = BTreeMap::new();
    for (name, indexes) in by_name {
        let resolutions: Vec<_> = indexes.iter().map(|index| &rules[*index]).collect();
        let walk = Walk {
            name,
            resolutions: &resolutions,
            is_whole: false,
        };
        let direct = direct.iter();
        let direct =
            direct.map(|(project, dep, key)| (project.as_deref(), *dep, Some(key.clone())));
        let edges = |key: &str| {
            let Some(pkg) = canonical.get(key) else {
                return Vec::new();
            };
            let edges = below.entry(key.to_string()).or_insert_with(|| {
                let edges = classic_edges(pkg, canonical, root).into_iter();
                edges.map(|(name, (_, to))| (name, Some(to))).collect()
            });
            edges.clone()
        };
        follow(&walk, direct, edges, |_, key, rule| {
            if let (Some(key), Some(rule)) = (key, rule) {
                locked[indexes[rule]].insert(key.to_string());
            }
        });
    }
    locked
}

/// Who has a dependency: a project, by the place of the dependency among the direct ones, or
/// the package with this key.
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Asker {
    Project(usize),
    Package(String),
}

pub(super) struct Walk<'a> {
    pub name: &'a str,
    /// Those for `name`.
    pub resolutions: &'a [&'a Resolution<'a>],
    /// Whether to go on where none of them can be for anything further down.
    pub is_whole: bool,
}

/// Goes from the `direct` dependencies of the projects, with the project's name for a member,
/// through the `edges` of each package, and tells `found` of every dependency on a package of
/// that name: who has it, the key it leads to, and the first of the resolutions that is for it.
pub(super) fn follow<'a>(
    walk: &Walk<'_>,
    direct: impl Iterator<Item = (Option<&'a str>, &'a str, Option<String>)>,
    mut edges: impl FnMut(&str) -> Vec<(&'a str, Option<String>)>,
    mut found: impl FnMut(&Asker, Option<&str>, Option<usize>),
) {
    let enter = |at: &[BTreeSet<usize>], package: &str| -> Vec<BTreeSet<usize>> {
        let resolutions = walk.resolutions.iter().zip(at);
        resolutions.map(|(it, at)| it.enter(at, package)).collect()
    };
    let top = vec![BTreeSet::from([0]); walk.resolutions.len()];
    let mut seen = BTreeSet::new();
    let mut queue: Vec<_> = direct
        .enumerate()
        .map(|(index, (project, dep, key))| {
            let above = match project {
                Some(project) => enter(&enter(&top, "workspace-aggregator"), project),
                None => top.clone(),
            };
            (Asker::Project(index), above, project.is_some(), dep, key)
        })
        .collect();
    while let Some((asker, above, resolvable, dep, key)) = queue.pop() {
        let at = enter(&above, dep);
        if dep == walk.name {
            let mut ends = walk.resolutions.iter().zip(&at);
            let first = ends.position(|(it, at)| at.contains(&it.path.len()));
            found(&asker, key.as_deref(), first.filter(|_| resolvable));
        }
        let Some(key) = key else {
            continue;
        };
        let can_match = walk.is_whole || !at.iter().all(BTreeSet::is_empty);
        if can_match && seen.insert((key.clone(), at.clone())) {
            let below = edges(&key).into_iter();
            queue.extend(below.map(|(dep, to)| {
                let asker = Asker::Package(key.clone());
                (asker, at.clone(), true, dep, to)
            }));
        }
    }
}

/// What `pkg`'s entry lists under its dependencies: by name, the range asked for and the
/// key of the package it got. yarn installs no peers and does not look them up.
fn classic_edges<'a>(
    pkg: &'a LockedPackage,
    canonical: &BTreeMap<String, &LockedPackage>,
    root: &Path,
) -> BTreeMap<&'a str, (String, String)> {
    let folder = match &pkg.local_source {
        Some(LocalSource::Directory(dir)) => dir.to_string_lossy(),
        _ => Cow::Borrowed("."),
    };
    let edges = pkg.dependencies.iter().chain(&pkg.optional_dependencies);
    edges
        .filter(|(name, _)| !pkg.is_peer_edge(name))
        .filter_map(|(name, tail)| {
            let key = crate::npm::canonical_child(canonical, name, tail)?;
            let range = match pkg.declared_dependencies.get(name) {
                Some(range) => super::classic_range(range, &folder, root).into_owned(),
                None => canonical[&key].exact_range(),
            };
            Some((name.as_str(), (range, key)))
        })
        .collect()
}

/// Whether yarn takes `pkg` from its entry. That of a folder has no archive to name.
fn resolved_by_entry(pkg: &LockedPackage) -> bool {
    !matches!(
        pkg.local_source,
        Some(
            LocalSource::Directory(_)
                | LocalSource::Link(_)
                | LocalSource::Portal(_)
                | LocalSource::Exec(_)
        )
    )
}

/// The `resolved` value of the entry that answers `range` with `pkg`. One git source can
/// have two, since the spelling of `range` decides where yarn fetches it from.
fn classic_resolved(
    path: &Path,
    pkg: &LockedPackage,
    range: &str,
) -> Result<Option<String>, Error> {
    let git = match &pkg.local_source {
        None => return Ok(pkg.tarball_url.clone()),
        Some(LocalSource::Git(git)) => git.clone(),
        // The host's archive of a commit, which is how pnpm records a hosted repository.
        Some(LocalSource::RemoteTarball(archive)) => match archive.as_hosted_git_source() {
            Some(git) if range != archive.url => git,
            _ => return Ok(Some(archive.url.clone())),
        },
        Some(archive @ LocalSource::Tarball(_)) => {
            return Ok(Some(match super::is_path(range) {
                true => range.to_string(),
                false => archive.specifier(),
            }));
        }
        Some(_) => return Ok(None),
    };
    let name = &pkg.name;
    if let Some(subpath) = &git.subpath {
        return Err(Error::parse(
            path,
            format!(
                "dependency `{name}` is the directory `{subpath}` of a git repository, which \
                 yarn v1 can't install: it would install the repository's root instead. Depend \
                 on a published version of it before migrating to yarn."
            ),
        ));
    }
    if is_git_range(range) {
        return Ok(yarn_git_resolved(&git, range));
    }
    Err(Error::parse(
        path,
        format!(
            "`{name}@{range}` is locked to a git dependency, which yarn v1 accepts only for a \
             dependency declared as one. Declare it in package.json (e.g. \
             `\"{name}\": \"<owner>/<repo>#<ref>\"`) before migrating to yarn."
        ),
    ))
}

/// Write `graph` as yarn v1 writes its own `yarn.lock`, so that yarn installs what it
/// says and leaves the file as it is.
///
/// yarn takes an entry by the pattern a dependent asks with, and only if the entry has
/// the `resolved` archive to fetch. Without one it picks a version afresh, `--frozen-lockfile`
/// included, so a registry package's `tarball_url` has to be known by now.
pub fn write_classic(
    path: &Path,
    graph: &LockfileGraph,
    manifest: &aube_manifest::PackageJson,
) -> Result<(), Error> {
    let text = render_classic(path, graph, manifest)?;
    crate::atomic_write_lockfile(path, text.as_bytes(), crate::LockfileKind::Yarn)
}

/// The text [`write_classic`] puts in the file.
pub(crate) fn render_classic(
    path: &Path,
    graph: &LockfileGraph,
    manifest: &aube_manifest::PackageJson,
) -> Result<String, Error> {
    let root = path.parent().unwrap_or_else(|| Path::new("."));
    let canonical = super::canonical_packages(path, graph)?;

    // The lookups yarn makes, from the projects down, and the entry that answers each. A
    // pattern has one version, so where two dependents got different ones the first
    // stands. Another package's entry then asks for the version it got, which yarn
    // follows. A project's manifest can't, so it gets the first one's, as in
    // `yarn import`, and what only its own needs is not looked up.
    let (mut requests, targets) = project_requests(graph, &canonical, manifest, root);
    let mut answered: BTreeMap<String, String> = BTreeMap::new();
    let mut overruled: BTreeSet<(String, String, String)> = BTreeSet::new();
    let mut entries: BTreeMap<(String, Option<String>), BTreeSet<String>> = BTreeMap::new();
    let mut walked: BTreeSet<String> = BTreeSet::new();
    let mut exact: BTreeSet<(String, String)> = BTreeSet::new();
    while let Some(request) = requests.pop_front() {
        let Request {
            asker,
            name,
            range,
            key,
        } = request;
        let Some(pkg) = canonical.get(&key) else {
            continue;
        };
        // yarn links a project itself, and lists only one asked for by its path.
        if graph.is_project(pkg) && !super::is_path(&range) {
            continue;
        }
        let pattern = format!("{name}@{range}");
        if let Some(held) = answered.get(&pattern) {
            match asker {
                _ if *held == key => {}
                Some(asker) if range != pkg.exact_range() => {
                    exact.insert((asker.clone(), name.clone()));
                    requests.push_back(Request {
                        asker: Some(asker),
                        range: pkg.exact_range(),
                        name,
                        key,
                    });
                }
                _ => {
                    overruled.insert((pattern, held.clone(), key));
                }
            }
            continue;
        }
        // A range that a rule answers shares the entry of the rule's own pattern.
        let target = (targets.get(&key)).filter(|_| LocalSource::parse(&range, root).is_none());
        let resolved = classic_resolved(path, pkg, target.unwrap_or(&range))?;
        answered.insert(pattern.clone(), key.clone());
        if walked.insert(key.clone()) {
            let edges = classic_edges(pkg, &canonical, root).into_iter();
            // yarn reads a folder's own manifest again, not its entry.
            let asker = resolved_by_entry(pkg).then(|| key.clone());
            requests.extend(edges.map(|(name, (range, to))| Request {
                asker: asker.clone(),
                name: name.to_string(),
                range,
                key: to,
            }));
        }
        entries.entry((key, resolved)).or_default().insert(pattern);
    }
    let locked_to = |key: &str| match &canonical[key].local_source {
        Some(source) => aube_util::url::redact_url(&source.specifier()),
        None => canonical[key].version.clone(),
    };
    for (pattern, held, other) in overruled {
        let (held, other) = (locked_to(&held), locked_to(&other));
        tracing::warn!(
            code = aube_codes::warnings::WARN_AUBE_YARN_ONE_VERSION_PER_RANGE,
            "`{pattern}` was locked to {held} and {other}; yarn v1 locks it once, so all of \
             them get {held}",
        );
    }

    let mut blocks: BTreeMap<String, String> = BTreeMap::new();
    for ((key, resolved), patterns) in entries {
        let pkg = canonical[&key];
        let mut out = String::with_capacity(256);
        let header: Vec<String> = patterns.iter().map(|it| classic_token(it)).collect();
        out.push_str(&header.join(", "));
        out.push_str(":\n");
        let field = |out: &mut String, name: &str, value: &str| {
            out.push_str(&format!("  {name} {}\n", classic_token(value)));
        };
        // bun's lockfile has no version for a git or URL package. yarn takes the
        // archive's own, but refuses the file over one that is none.
        let version = match node_semver::Version::parse(&pkg.version) {
            Ok(_) => pkg.version.as_str(),
            Err(_) => "0.0.0",
        };
        field(&mut out, "version", version);
        if let Some(resolved) = &resolved {
            field(&mut out, "resolved", resolved);
        }
        let from_archive = match &pkg.local_source {
            None | Some(LocalSource::Tarball(_)) => true,
            Some(LocalSource::RemoteTarball(archive)) => resolved.as_ref() == Some(&archive.url),
            Some(_) => false,
        };
        if let Some(integrity) = pkg.integrity.as_ref().filter(|_| from_archive) {
            field(&mut out, "integrity", integrity);
        }
        // Optional edges are mirrored into `dependencies` in the graph. One written there
        // would make yarn take a foreign platform's binding for a required package.
        let (optional, required): (Vec<_>, Vec<_>) = classic_edges(pkg, &canonical, root)
            .into_iter()
            .partition(|(name, _)| pkg.optional_dependencies.contains_key(*name));
        for (section, edges) in [
            ("dependencies", required),
            ("optionalDependencies", optional),
        ] {
            if !edges.is_empty() {
                out.push_str(&format!("  {section}:\n"));
            }
            for (name, (range, to)) in edges {
                let range = match exact.contains(&(key.clone(), name.to_string())) {
                    true => canonical[&to].exact_range(),
                    false => range,
                };
                let (name, range) = (classic_token(name), classic_token(&range));
                out.push_str(&format!("    {name} {range}\n"));
            }
        }
        blocks.insert(patterns.into_iter().next().unwrap_or_default(), out);
    }

    let mut out =
        String::from("# THIS IS AN AUTOGENERATED FILE. DO NOT EDIT THIS FILE DIRECTLY.\n");
    out.push_str("# yarn lockfile v1\n\n\n");
    let blocks: Vec<String> = blocks.into_values().collect();
    out.push_str(&blocks.join("\n"));
    Ok(out)
}
