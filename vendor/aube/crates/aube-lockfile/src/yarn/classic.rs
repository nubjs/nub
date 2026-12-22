use super::berry::{file_protocol_source, strip_hash_fragment};
use crate::{
    DepType, DirectDep, EXTRA_PRESERVE_TARBALL_URL, Error, LocalSource, LockedPackage,
    LockfileGraph, RemoteTarballSource,
};
use std::collections::{BTreeMap, BTreeSet};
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
            None => (true, false),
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
            let dep_path = match &local_source {
                Some(src) => src.dep_path(&name),
                None => format!("{name}@{version}"),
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
                    .filter(|url| yarn_resolved_tarball_url_needs_preserve(url))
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
    let mut member_manifests: Vec<(String, aube_manifest::PackageJson)> = Vec::new();
    if let Some(workspaces) = &manifest.workspaces {
        for member_dir in super::discover_workspace_members(project_dir, workspaces.patterns()) {
            let member_pj_path = project_dir.join(&member_dir).join("package.json");
            let Ok(member_pj) = aube_manifest::PackageJson::from_path(&member_pj_path) else {
                continue;
            };
            if let Some(name) = &member_pj.name {
                member_versions.insert(
                    name.clone(),
                    member_pj.version.clone().unwrap_or_else(|| "0.0.0".into()),
                );
                member_dirs.insert(name.clone(), member_dir.clone());
            }
            member_manifests.push((member_dir, member_pj));
        }
    }

    // A dep on a workspace SIBLING links to the local member rather than
    // a registry tarball. Mirror the resolver's `try_workspace_link`
    // (aube-resolver `driver.rs`): a `workspace:`/`link:`/`portal:` spec
    // binds unconditionally for the `*`/`^`/`~`/empty sigils, and a bare
    // semver range binds when the member's version satisfies it. We emit
    // a DirectDep whose `dep_path` (`name@version`) has NO entry in
    // `packages` — the convention the linker keys on to symlink the
    // sibling dir (`aube-linker` link.rs: `workspace_dirs.contains_key`
    // && `!graph.packages.contains_key(dep_path)`). The real yarn.lock
    // entry, when one exists (a member that is ALSO published), still
    // wins via the `spec_to_dep_path` path checked first by the callers.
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
        matches.then(|| format!("{name}@{version}"))
    };

    // Second pass: resolve transitive dep references to dep_paths. An
    // unsupported source on a `dependencies:` edge is an eager fatal; on an
    // `optionalDependencies:` edge it is warned and skipped. Active optional
    // edges are mirrored into `dependencies`, as the npm and pnpm readers do,
    // so graph walks and the linker see them while `filter_graph` can still
    // prune a platform mismatch through `optional_dependencies`.
    let mut links: BTreeMap<String, LockedPackage> = BTreeMap::new();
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
            let tail = if let Some(resolved_path) =
                crate::resolve_dep_spec(raw_spec, optional, &spec_to_dep_path, &unsupported, path)?
            {
                crate::npm::dep_path_tail(name, &resolved_path).to_string()
            } else if workspace_link(name, range).is_some()
                && let Some(dir) = member_dirs.get(name)
            {
                // Yarn binds a published package's dependency to a workspace
                // that satisfies it, and locks no entry for that.
                let link = super::workspace_link_package(name, Path::new(dir));
                let tail = crate::npm::dep_path_tail(name, &link.dep_path).to_string();
                links.insert(link.dep_path.clone(), link);
                tail
            } else {
                // Keep the edge, pointing at nothing, as every reader does, so
                // `check_required_entries` reports it. An optional one stays too:
                // Yarn 1 resolves either kind from the registry instead of failing
                // (`fill_yarn_classic_holes` in the engine).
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
    packages.extend(links);

    // Build direct deps from the manifest, cross-referencing against
    // spec_to_dep_path; falling back to a workspace-sibling link.
    let mut direct: Vec<DirectDep> = Vec::new();
    let push_dep = |name: &str,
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
        if let Some(dep_path) =
            crate::resolve_dep_spec(&spec, optional, &spec_to_dep_path, &unsupported, path)?
        {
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
    for (name, range, dep_type) in
        crate::declared_dependencies(manifest, &no_ignored, yarn1, |_| false)
    {
        push_dep(
            name,
            range,
            dep_type,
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
        for (name, range, dep_type) in
            crate::declared_dependencies(member_pj, &no_ignored, yarn1, |_| false)
        {
            push_dep(
                name,
                range,
                dep_type,
                member_dir,
                &mut member_direct,
                &mut skipped_optional,
            )?;
        }
        importers.insert(member_dir.clone(), member_direct);
    }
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

    Ok(LockfileGraph {
        importers,
        packages,
        skipped_optional_dependencies: skipped_optional,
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
    if !yarn_resolved_tarball_url_needs_preserve(url) {
        return None;
    }
    LocalSource::looks_like_remote_tarball_url(url).then(|| url.to_string())
}

fn yarn_resolved_tarball_url_needs_preserve(url: &str) -> bool {
    let Some(host) = http_url_host(url) else {
        return false;
    };
    !matches!(host.as_str(), "registry.npmjs.org" | "registry.yarnpkg.com")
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

/// The root's `resolutions` as package names and targets. Yarn 1 keys a resolution
/// by a dependency path (`parent/**/name`), whose last segment, with its scope, is
/// the name.
fn resolutions(manifest: &aube_manifest::PackageJson) -> Vec<(String, &str)> {
    let Some(serde_json::Value::Object(rules)) = manifest.extra.get("resolutions") else {
        return Vec::new();
    };
    let rules = rules.iter().filter_map(|(path, target)| {
        let mut segments = path.rsplit('/');
        let last = segments.next().unwrap_or_default();
        let name = match segments.next() {
            Some(scope) if scope.starts_with('@') => format!("{scope}/{last}"),
            _ => last.to_string(),
        };
        Some((name, target.as_str()?))
    });
    rules.collect()
}

fn resolution_targets(manifest: &aube_manifest::PackageJson) -> BTreeSet<String> {
    let rules = resolutions(manifest).into_iter();
    rules
        .map(|(name, target)| format!("{name}@{target}"))
        .collect()
}

/// The `resolutions` that send a package to a local folder, by package name. A name
/// sent to two different places is left out.
fn local_resolutions(manifest: &aube_manifest::PackageJson) -> BTreeMap<String, String> {
    let mut targets: BTreeMap<String, Option<&str>> = BTreeMap::new();
    for (name, target) in resolutions(manifest) {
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

/// Serialize a [`LockfileGraph`] as a yarn v1 lockfile.
///
/// yarn v1 is flat — unlike npm or bun, there's no nested install
/// path. Every `(name, version)` pair gets exactly one block whose
/// header is a comma-separated list of every spec that resolves to
/// it. We always emit the exact `"name@version"` spec (so transitive
/// deps emitted as `bar "2.5.0"` round-trip), and for direct root
/// deps we *also* emit the manifest range spec (e.g. `"bar@^2.0.0"`)
/// so `yarn install` and `aube install` — both of which look up
/// manifest ranges against the block headers — find the entry.
///
/// Transitive deps that arrive through a semver *range* (e.g. `foo`
/// depends on `bar "^2.0.0"`) are still technically lossy: the
/// original range isn't preserved, so if the parent's resolved
/// `bar` version differs from what the lockfile records, reparse
/// will miss. In practice the writer only runs on a graph the
/// resolver just produced, so the resolved versions match the
/// transitive dep keys exactly and reparse finds them.
///
/// Peer-contextualized variants collapse to a single `name@version`
/// entry (yarn v1's data model has no peer context). `resolved` URLs
/// are omitted for the same reason as the npm writer: we don't
/// persist the origin URL. yarn tolerates missing `resolved`.
/// Append a dependency-map key to `out`, quoting it the way yarn v1
/// does. Yarn classic's lockfile parser treats a leading `@` as the
/// start of a scoped-package token and requires the whole key to be a
/// double-quoted string — an unquoted `@scope/name` key produces an
/// `Unknown token … INVALID` parse error. Real yarn v1 emits scoped
/// keys quoted (`"@babel/helper-validator-identifier" "^7.x"`) and
/// bare package names unquoted (`js-tokens "^4.0.0"`); we match that
/// so the lockfile we write parses under `yarn install
/// --frozen-lockfile`.
/// Record `name -> range` into `map` when `range` is a local protocol
/// descriptor (`file:`/`link:`/`portal:`), keeping the first one seen.
/// Used to recover the literal declared range for a local-source block
/// header (see [`write_classic`]).
fn note_local_range<'a>(name: &'a str, range: &'a str, map: &mut BTreeMap<&'a str, &'a str>) {
    if range.starts_with("file:") || range.starts_with("link:") || range.starts_with("portal:") {
        map.entry(name).or_insert(range);
    }
}

/// Record the consumer-declared range for a `name` whose value is a git
/// specifier (`user/repo#ref`, `github:…`, `git+https://…`, …). Used to
/// recover the ORIGINAL git descriptor a yarn v1 block header must carry
/// (see [`write_classic`]). `parse_git_spec` returns `None` for plain
/// semver / `file:` / `link:` / tarball ranges, so this only fires on a
/// genuine git range — never shadowing the local-source path above.
fn note_git_range<'a>(name: &'a str, range: &'a str, map: &mut BTreeMap<&'a str, &'a str>) {
    if crate::parse_git_spec(range).is_some() {
        map.entry(name).or_insert(range);
    }
}

/// The `resolved "<url>"` value yarn v1 writes for a git dependency.
///
/// yarn's `resolved` form depends on how the dependency was DECLARED, not
/// just where it resolves. Empirically (yarn 1.22), a hosted *shorthand*
/// (`github:owner/repo#ref`, `owner/repo#ref`) resolves to the flat codeload
/// tarball (`https://codeload.github.com/<owner>/<repo>/tar.gz/<sha>`), while
/// a *URL* git spec (`git+https://…#v1`, `git+ssh://…`, `git://…`) keeps its
/// URL as declared, with the commit as its fragment. Emitting a codeload
/// tarball for a `git+https` declaration makes yarn's GitFetcher fail
/// `Invariant Violation: Commit hash required` on a frozen install, because it
/// expects the commit on the URL fragment.
///
/// `declared` is the original descriptor recovered from the manifest (the
/// block-header range). `None` only when there is no resolved commit to pin
/// (the source never got an ls-remote pass) — the caller omits `resolved`.
fn yarn_git_resolved(git: &crate::GitSource, declared: &str) -> Option<String> {
    if git.resolved.is_empty() {
        return None;
    }
    // A URL-form git declaration keeps its URL. `parse_git_spec`
    // returns a URL only for genuine URL specs (it expands bare/`github:`
    // shorthands into a hosted URL but reports them here via the shorthand
    // check below), so gate on the literal declared prefix instead.
    let is_url_form = declared.starts_with("git+")
        || declared.starts_with("git://")
        || declared.starts_with("git@")
        || declared.starts_with("ssh://")
        || ((declared.starts_with("https://") || declared.starts_with("http://"))
            && declared.contains(".git"));
    if is_url_form {
        let (url, _) = declared.split_once('#').unwrap_or((declared, ""));
        return Some(format!("{url}#{}", git.resolved));
    }
    if let Some(hosted) = crate::parse_hosted_git(&git.url)
        && let Some(tarball) = hosted.tarball_url(&git.resolved)
    {
        return Some(tarball);
    }
    let base = git.url.strip_prefix("git+").unwrap_or(&git.url);
    Some(format!("{base}#{}", git.resolved))
}

fn push_classic_dep_key(out: &mut String, key: &str) {
    if key.starts_with('@') {
        out.push('"');
        out.push_str(key);
        out.push('"');
    } else {
        out.push_str(key);
    }
}

pub fn write_classic(
    path: &Path,
    graph: &LockfileGraph,
    manifest: &aube_manifest::PackageJson,
) -> Result<(), Error> {
    // Collapse peer-context variants: one entry per canonical (name, version).
    let canonical = crate::build_canonical_map(graph);

    // Collect every spec that points at a canonical `(name, version)` —
    // both root-manifest ranges *and* transitive declared ranges from
    // every other package's `declared_dependencies`. Yarn groups all
    // specs resolving to the same (name, version) under one block
    // header (`is-number@^6.0.0, is-number@~6.0.1:`), and reparse of
    // a transitive `bar "^2.0.0"` needs `bar@^2.0.0` to appear in
    // some block's header to find the right canonical entry.
    //
    // Keyed by canonical key; values are the extra range-form spec
    // strings to emit alongside the exact `"name@version"` one.
    // Deduped per canonical so identical ranges coming from multiple
    // consumers collapse.
    let mut extra_specs: BTreeMap<String, std::collections::BTreeSet<String>> = BTreeMap::new();
    let root_importer_specs = manifest
        .dependencies
        .iter()
        .chain(manifest.dev_dependencies.iter())
        .chain(manifest.optional_dependencies.iter())
        .chain(manifest.peer_dependencies.iter());
    for dep in graph.importers.get(".").into_iter().flatten() {
        let canonical_key = crate::npm::canonical_key_from_dep_path(&dep.dep_path);
        if !canonical.contains_key(&canonical_key) {
            continue;
        }
        // Look up the range the manifest currently uses for this dep.
        let range = root_importer_specs
            .clone()
            .find(|(n, _)| n.as_str() == dep.name.as_str())
            .map(|(_, r)| r.clone());
        if let Some(range) = range {
            let spec = format!("{}@{range}", dep.name);
            if spec != canonical_key {
                extra_specs.entry(canonical_key).or_default().insert(spec);
            }
        }
    }
    // Harvest transitive declared ranges. Each package's
    // `declared_dependencies[name] = range` is the range its own
    // manifest uses; the canonical the range resolves to is whatever
    // the resolver already placed under `pkg.dependencies[name]`.
    for pkg in canonical.values() {
        for (dep_name, range) in &pkg.declared_dependencies {
            let Some(resolved_value) = pkg.dependencies.get(dep_name) else {
                continue;
            };
            let target = crate::npm::child_canonical_key(dep_name, resolved_value);
            if !canonical.contains_key(&target) {
                continue;
            }
            let spec = format!("{dep_name}@{range}");
            if spec != target {
                extra_specs.entry(target).or_default().insert(spec);
            }
        }
    }

    // Map each local-source package name to the literal protocol range
    // its consumer declared (`file:./local-pkg`, `link:../sibling`).
    // Yarn keys a local block by the *descriptor the consumer wrote*,
    // and its `--frozen-lockfile` check compares that descriptor against
    // the manifest byte-for-byte: a synthesized `file:local-pkg` (from a
    // pnpm-lock conversion that dropped the `./`) wouldn't match the
    // manifest's `file:./local-pkg`, so yarn demands a rewrite. We
    // recover the exact declared range — from the root manifest for
    // direct deps, from a parent's `declared_dependencies` for
    // transitive ones — and prefer it over the source's reconstructed
    // specifier.
    let mut declared_local_range: BTreeMap<&str, &str> = BTreeMap::new();
    // Map each git-source package name to the ORIGINAL git specifier its
    // consumer declared (`vercel/ms#4ff48cec`, `github:user/repo#tag`,
    // `git+https://…`). Yarn v1 keys a git block by the descriptor the
    // manifest wrote and its `--frozen-lockfile` check matches that
    // descriptor against the manifest — so emitting the *expanded* resolved
    // URL (`ssh://git@github.com/vercel/ms.git#<40-char-sha>`, what an npm
    // lockfile's `resolved` carries) makes yarn reject the file with "Your
    // lockfile needs to be updated". We recover the user-written range from
    // the root manifest (direct deps) or a parent's `declared_dependencies`
    // (transitive) and key the block by it, mirroring the `file:`/`link:`
    // recovery above. A git source whose range we CAN'T recover is refused
    // outright (below) rather than written in the unmatchable expanded form.
    let mut declared_git_range: BTreeMap<&str, &str> = BTreeMap::new();
    let mut declared: BTreeSet<(&str, &str)> = BTreeSet::new();
    for (name, range) in manifest
        .dependencies
        .iter()
        .chain(manifest.dev_dependencies.iter())
        .chain(manifest.optional_dependencies.iter())
    {
        note_local_range(name, range, &mut declared_local_range);
        note_git_range(name, range, &mut declared_git_range);
        declared.insert((name, range));
    }
    for pkg in canonical.values() {
        for (name, range) in &pkg.declared_dependencies {
            note_local_range(name, range, &mut declared_local_range);
            note_git_range(name, range, &mut declared_git_range);
            declared.insert((name, range));
        }
    }

    let mut out = String::with_capacity(canonical.len().saturating_mul(256).max(4096));
    out.push_str("# THIS IS AN AUTOGENERATED FILE. DO NOT EDIT THIS FILE DIRECTLY.\n");
    out.push_str("# yarn lockfile v1\n\n\n");

    for (canonical_key, pkg) in &canonical {
        // A `file:`/`link:`/`portal:` local-source package is keyed by
        // its protocol descriptor, not `name@version`. Real yarn v1
        // writes `"local-utils@file:./local-pkg":` (the range its
        // consumer declared), with `version` but no `resolved`/
        // `integrity` — keying it `"local-utils@0.0.0"` instead makes
        // `yarn install --frozen-lockfile` reject the file with "Your
        // lockfile needs to be updated", because yarn can't reconcile
        // the `file:` range in package.json against a `name@version`
        // header. We reproduce yarn's local-source header exactly.
        // A git source is keyed by the ORIGINAL git descriptor the
        // consumer declared (`ms@vercel/ms#4ff48cec`) and carries a
        // `resolved "<codeload tarball URL>"` line — exactly what yarn v1
        // writes for a hosted git dep. We must recover the user-written
        // range: keying the block by the expanded resolved URL (the npm
        // lockfile's `resolved`) leaves yarn unable to match it against the
        // manifest's range, so `--frozen-lockfile` rejects the file. If the
        // range can't be recovered, refuse rather than emit the broken
        // expanded form (the never-silently-write-a-yarn-rejected-lockfile
        // bar).
        // A hosted-git dependency fetched through a codeload archive (or
        // recorded that way by pnpm v9+) arrives as a
        // `RemoteTarball { git_hosted: true }` rather than a
        // `LocalSource::Git`. yarn v1 keys such a dep by the declared git
        // spec with a `resolved "<codeload tarball URL>"` line — keying it
        // by the tarball URL with `version "0.0.0"` (the local-source
        // fallback below) makes `yarn install --frozen-lockfile` reject the
        // file. Normalize the stand-in tarball back to a git source so the
        // git branch renders yarn's accepted form. An archive that was declared
        // by its own URL is a tarball to yarn as well.
        let hosted_git = match &pkg.local_source {
            Some(LocalSource::RemoteTarball(rt))
                if !declared.contains(&(pkg.name.as_str(), rt.url.as_str())) =>
            {
                rt.as_hosted_git_source()
            }
            _ => None,
        };
        let git_source = match &pkg.local_source {
            Some(LocalSource::Git(git)) => Some(git.clone()),
            _ => hosted_git,
        };
        // Yarn passes over an entry without `resolved` when it has something to fetch,
        // and takes whatever the archive's URL serves by then.
        let mut resolved = match &pkg.local_source {
            Some(LocalSource::RemoteTarball(archive)) => Some(archive.url.clone()),
            _ => None,
        };
        let header = if let Some(git) = &git_source {
            let range = declared_git_range.get(pkg.name.as_str()).ok_or_else(|| {
                Error::parse(
                    path,
                    format!(
                        "dependency `{}` is a git dependency whose original \
                         specifier could not be recovered from package.json, so it \
                         can't be written to a yarn v1 lockfile that yarn would \
                         accept. Declare it in package.json (e.g. \
                         `\"{}\": \"<owner>/<repo>#<ref>\"`) before migrating to yarn.",
                        pkg.name, pkg.name
                    ),
                )
            })?;
            if let Some(subpath) = &git.subpath {
                return Err(Error::parse(
                    path,
                    format!(
                        "dependency `{}` is the directory `{subpath}` of a git \
                         repository, which yarn v1 can't install: it would install \
                         the repository's root instead. Depend on a published \
                         version of it before migrating to yarn.",
                        pkg.name
                    ),
                ));
            }
            resolved = yarn_git_resolved(git, range);
            format!("{}@{}", pkg.name, range)
        } else if let Some(src) = &pkg.local_source {
            // `file:`/`link:`/`portal:` — keyed by the declared protocol
            // descriptor (recovered, else the source's reconstructed spec).
            let range = declared_local_range
                .get(pkg.name.as_str())
                .map(|s| s.to_string())
                .unwrap_or_else(|| src.specifier());
            format!("{}@{}", pkg.name, range)
        } else {
            canonical_key.clone()
        };

        // Header: `"name@version"[, "name@range"]*:` — always start
        // with the exact spec so transitive reparse works, then
        // append any manifest range specs pointing at this entry.
        out.push('"');
        out.push_str(&header);
        out.push('"');
        if let Some(extras) = extra_specs.get(canonical_key) {
            for spec in extras {
                out.push_str(", \"");
                out.push_str(spec);
                out.push('"');
            }
        }
        out.push_str(":\n");

        // `  version "..."`. A `bun.lock` has the URL there for a package without a
        // registry version. Yarn takes the archive's own, but refuses the file over one
        // that is none.
        let version = match node_semver::Version::parse(&pkg.version) {
            Ok(_) => pkg.version.as_str(),
            Err(_) => "0.0.0",
        };
        out.push_str("  version \"");
        out.push_str(version);
        out.push_str("\"\n");

        // A git source carries `resolved "<codeload tarball URL>"`; a
        // `file:`/`link:`/`portal:` source carries no `resolved`/`integrity`
        // (yarn v1 emits only `version` for those); a registry source and an
        // archive carry their integrity.
        if let Some(resolved) = &resolved {
            out.push_str("  resolved \"");
            out.push_str(resolved);
            out.push_str("\"\n");
        }
        let from_archive = matches!(pkg.local_source, None | Some(LocalSource::RemoteTarball(_)))
            && git_source.is_none();
        if from_archive && let Some(integ) = &pkg.integrity {
            out.push_str("  integrity ");
            out.push_str(integ);
            out.push('\n');
        }

        // `  dependencies:` then `  optionalDependencies:` — yarn's own
        // section order. Optional edges are mirrored into `dependencies`
        // in the graph, so they are split back out here; writing one under
        // `dependencies:` would make yarn treat a foreign-platform binding
        // as required. Prefer the declared range from the package's own
        // manifest (what yarn itself writes) over the resolved pin. Falls
        // back to the pin when the source lockfile didn't carry declared
        // ranges (e.g. pnpm → yarn).
        let mut deps: BTreeMap<&str, String> = BTreeMap::new();
        let mut optional_deps: BTreeMap<&str, String> = BTreeMap::new();
        for (n, v) in pkg
            .dependencies
            .iter()
            .chain(pkg.optional_dependencies.iter())
        {
            let key = crate::npm::child_canonical_key(n, v);
            if !canonical.contains_key(&key) {
                continue;
            }
            let rendered = pkg
                .declared_dependencies
                .get(n)
                .cloned()
                .unwrap_or_else(|| crate::npm::dep_value_as_version(n, v).to_string());
            if pkg.optional_dependencies.contains_key(n) {
                optional_deps.insert(n.as_str(), rendered);
            } else {
                deps.insert(n.as_str(), rendered);
            }
        }
        for (section, entries) in [
            ("dependencies", &deps),
            ("optionalDependencies", &optional_deps),
        ] {
            if entries.is_empty() {
                continue;
            }
            out.push_str("  ");
            out.push_str(section);
            out.push_str(":\n");
            for (dep_name, dep_version) in entries {
                out.push_str("    ");
                push_classic_dep_key(&mut out, dep_name);
                out.push_str(" \"");
                out.push_str(dep_version);
                out.push_str("\"\n");
            }
        }

        out.push('\n');
    }

    crate::atomic_write_lockfile(path, out.as_bytes(), crate::LockfileKind::Yarn)?;
    Ok(())
}
