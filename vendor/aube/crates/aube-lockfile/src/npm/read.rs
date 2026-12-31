use crate::{
    DepType, DirectDep, Error, LocalSource, LockedPackage, LockfileGraph, LockfileSettings,
    UnlinkedMember,
};
use aube_util::named_registry::aliased_version;
use serde::Deserialize;
use serde_json::json;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use super::raw::{
    InstallPathInfo, RawNpmLegacyDep, RawNpmLegacyLockfile, RawNpmLockfile, RawNpmPackage,
    RawNpmPeerDepMeta,
};
/// Parse a package-lock.json or npm-shrinkwrap.json file into a LockfileGraph.
///
/// `manifest` is consulted only on the legacy (`lockfileVersion < 2` or
/// absent) path, where the lockfile carries no `""` root entry marking
/// which packages are direct deps — those come from package.json, the
/// same way the yarn-classic reader recovers importers. The v2/v3 path
/// ignores it.
pub fn parse(path: &Path, manifest: &aube_manifest::PackageJson) -> Result<LockfileGraph, Error> {
    parse_str(path, &crate::read_lockfile(path)?, manifest)
}

/// Parse `content`, which `path` names in errors.
pub(crate) fn parse_str(
    path: &Path,
    content: &str,
    manifest: &aube_manifest::PackageJson,
) -> Result<LockfileGraph, Error> {
    let raw = parse_raw(path, content, manifest)?;
    build_graph(path, content, raw, manifest, None)
}

/// Whether the lockfile at `path` has an entry that is there for a peer's sake alone, so
/// that npm made it without `legacy-peer-deps`.
pub fn marks_peers(path: &Path) -> bool {
    #[derive(Deserialize)]
    struct Marks {
        #[serde(default)]
        packages: BTreeMap<String, Mark>,
    }
    #[derive(Deserialize)]
    struct Mark {
        #[serde(default)]
        peer: bool,
    }
    let marks = crate::read_lockfile(path).ok();
    let marks = marks.and_then(|content| serde_json::from_str::<Marks>(&content).ok());
    marks.is_some_and(|marks| marks.packages.values().any(|entry| entry.peer))
}

/// [`parse`], with what each of the workspace's `projects`, and of the `linked`
/// directories its `file:` dependencies name, declares read from its manifest
/// instead of from the lockfile's copy of it. Every declaration then binds to the
/// package the lockfile places where the project looks. A project the lockfile
/// has no entry for gets no importer, and one that is not listed loses its own.
pub fn parse_for_projects(
    path: &Path,
    manifest: &aube_manifest::PackageJson,
    projects: &[(String, aube_manifest::PackageJson)],
    linked: &[(String, aube_manifest::PackageJson)],
) -> Result<LockfileGraph, Error> {
    let content = crate::read_lockfile(path)?;
    let mut raw = parse_raw(path, &content, manifest)?;
    for (importer, project) in projects.iter().chain(linked) {
        let key = if importer == "." { "" } else { importer };
        if let Some(entry) = raw.packages.get_mut(key) {
            entry.dependencies = project.dependencies.clone();
            entry
                .dependencies
                .retain(|name, _| crate::npm_reads_dependency(project, name));
            entry.dev_dependencies = project.dev_dependencies.clone();
            entry.optional_dependencies = project.optional_dependencies.clone();
            entry.peer_dependencies = project.peer_dependencies.clone();
            entry.peer_dependencies_meta = project
                .peer_dependencies
                .keys()
                .map(|name| {
                    let optional = project.peer_dependency_is_optional(name);
                    (name.clone(), RawNpmPeerDepMeta { optional })
                })
                .collect();
        }
    }
    let root = path.parent().unwrap_or(Path::new(""));
    relink_file_dependencies(&mut raw, projects.iter().chain(linked), root);
    let members = projects.iter().map(|(importer, _)| importer.as_str());
    build_graph(path, &content, raw, manifest, Some(&members.collect()))
}

/// Point each project's link to a `file:` directory at the directory its manifest
/// names. npm accepts no other target (`linkValid` in Arborist's `dep-valid.js`),
/// and a lockfile can record one that was never there. A directory the lockfile
/// has no entry for leaves the link as it is.
fn relink_file_dependencies<'a>(
    raw: &mut RawNpmLockfile,
    projects: impl Iterator<Item = &'a (String, aube_manifest::PackageJson)>,
    root: &Path,
) {
    let mut relinked: Vec<(String, String)> = Vec::new();
    for (importer, project) in projects {
        let dir = if importer == "." { "" } else { importer };
        for (name, spec) in project
            .dependencies
            .iter()
            .chain(&project.dev_dependencies)
            .chain(&project.optional_dependencies)
        {
            if !spec.starts_with("file:") && !aube_util::pkg::is_path_spec(spec) {
                continue;
            }
            let Some(target) = LocalSource::declared(spec, &root.join(importer), root) else {
                continue;
            };
            let target = target.pnpm_path();
            if let Some(link) = crate::npm::layout::resolve_nested(dir, name, &raw.packages)
                && raw.packages.contains_key(&target)
                && raw
                    .packages
                    .get(&link)
                    .is_some_and(|entry| entry.link && entry.resolved.as_ref() != Some(&target))
            {
                relinked.push((link, target));
            }
        }
    }
    for (link, target) in relinked {
        if let Some(entry) = raw.packages.get_mut(&link) {
            entry.resolved = Some(target);
        }
    }
}

/// Whether the lockfile at `path` says which `packageExtensions` or patches it was written
/// with, which npm 12 began. Version 4 doesn't tell: an older npm keeps it and drops both.
pub fn is_from_npm_12(path: &Path) -> bool {
    #[derive(serde::Deserialize)]
    struct Lockfile {
        packages: BTreeMap<String, Entry>,
    }
    #[derive(serde::Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Entry {
        package_extensions_hash: Option<serde::de::IgnoredAny>,
        patched: Option<serde::de::IgnoredAny>,
    }
    let Ok(content) = crate::read_lockfile(path) else {
        return false;
    };
    let is_newer =
        |entry: &Entry| entry.package_extensions_hash.is_some() || entry.patched.is_some();
    serde_json::from_str::<Lockfile>(&content)
        .is_ok_and(|file| file.packages.values().any(is_newer))
}

fn parse_raw(
    path: &Path,
    content: &str,
    manifest: &aube_manifest::PackageJson,
) -> Result<RawNpmLockfile, Error> {
    let mut raw: RawNpmLockfile = crate::parse_json(path, content)?;

    // Pre-npm-7 lockfiles — `package-lock.json` `lockfileVersion 1`
    // (npm 5/6) and pre-2017 `npm-shrinkwrap.json` (no `lockfileVersion`,
    // hence the `unwrap_or(1)` default) — use a nested `dependencies`
    // tree and have no flat `packages` map. Lift either into the same
    // flat install-path-keyed representation the v2/v3 reader below
    // consumes, then fall through unchanged. This is the whole legacy
    // story: one pre-pass, the battle-tested nested-resolution / hoist /
    // importer pipeline reused verbatim.
    if raw.lockfile_version.unwrap_or(1) < 2 {
        let legacy: RawNpmLegacyLockfile = crate::parse_json(path, content)?;
        raw = RawNpmLockfile {
            name: raw.name,
            version: raw.version,
            ..lift_legacy_to_packages(&legacy, manifest)
        };
    }

    // `npm install --prefix <proj>` (run from a different cwd than the
    // project) writes every `packages` key — and every `link.resolved`
    // target — as a path that *climbs out* of npm's cwd back to the
    // project: `../../../abs/path/to/proj/node_modules/debug` instead of
    // the canonical project-relative `node_modules/debug`. The whole
    // reader keys off the canonical form (`resolve_nested`,
    // `package_name_from_install_path`, the `node_modules/<name>` root
    // lookups), so the climb prefix made root direct deps resolve to
    // nothing: importers came out empty (every direct-dep specifier and
    // every hoist-tree root vanished), which then produced a pnpm-lock
    // with an empty importer `specifiers:` map and a bun.lock with
    // `"packages": {}`. Normalize each key/target down to its canonical
    // project-relative form (everything from the first `node_modules/`
    // segment) up front so the rest of the reader is climb-prefix-blind.
    normalize_install_path_prefixes(&mut raw.packages, |entry| match entry.link {
        true => entry.resolved.as_mut(),
        false => None,
    });
    Ok(raw)
}

/// The graph of `raw`, parsed from `content`. `members` are the workspace's importer paths,
/// when the caller knows them.
fn build_graph(
    path: &Path,
    content: &str,
    mut raw: RawNpmLockfile,
    manifest: &aube_manifest::PackageJson,
    members: Option<&BTreeSet<&str>>,
) -> Result<LockfileGraph, Error> {
    let workspaces = workspaces_of(&raw, manifest);
    let member_patterns = workspaces.as_ref().map_or(&[][..], |it| it.patterns());
    let is_member = |target: &str| match members {
        Some(members) => members.contains(target),
        None => {
            !member_patterns.is_empty()
                && aube_workspace::matches_member_patterns(target, member_patterns)
        }
    };

    // Under `legacy-peer-deps` npm gives no package an edge to a peer.
    let has_peers = !aube_util::engine_context().legacy_peer_deps;
    let mut graph = LockfileGraph {
        importers: BTreeMap::new(),
        packages: BTreeMap::new(),
        unlinked_members: link_members(&mut raw, is_member),
        npm_header: crate::NpmHeader {
            lockfile_version: raw.lockfile_version,
            name: raw.name.clone(),
            version: raw.version.clone(),
            package_extensions_hash: raw
                .packages
                .get("")
                .and_then(|root| root.package_extensions_hash.clone()),
        },
        settings: LockfileSettings {
            auto_install_peers: has_peers,
            ..Default::default()
        },
        nested_peers: nested_peers(&raw),
        ..Default::default()
    };

    // npm does not tag remote-tarball package entries separately from
    // registry packages: both use an HTTP(S) `resolved` URL. The declared
    // dependency specifier is the discriminator, or the override in its place.
    // Collect every URL spec so matching entries retain their non-registry
    // identity instead of later being sent through packument validation.
    let overrides = manifest.overrides_map();
    let remote_tarball_specs: BTreeSet<&str> = raw
        .packages
        .values()
        .flat_map(|entry| {
            entry
                .dependencies
                .values()
                .chain(entry.dev_dependencies.values())
                .chain(entry.optional_dependencies.values())
        })
        .chain(overrides.values())
        .map(String::as_str)
        .filter(|spec| LocalSource::looks_like_remote_tarball_url(spec))
        .collect();

    // npm workspace links come in pairs:
    // - `node_modules/@scope/pkg: { resolved: "packages/pkg", link: true }`
    // - `packages/pkg: { name, version, dependencies, ... }`
    //
    // The `node_modules/` entry is the actual edge consumers resolve through;
    // the target path entry carries the package metadata. Skip the target-path
    // record during the main loop and let the link entry synthesize a local
    // package from it.
    //
    // One more shape, which is neither: a `link` whose target is a registry
    // package inside `node_modules`. npm writes it to point a nested
    // dependent's peer at the copy above it — puppeteer's lockfile has
    // `…/browserslist/node_modules/browserslist` linking back to
    // `…/browserslist` for update-browserslist-db's peer. The target is a
    // registry package and stays one; the link is only an install path
    // that resolves to it, so it creates no package of its own. A target
    // outside the project is a folder there, whatever its path.
    let pointer_link_target = |entry: &super::raw::RawNpmPackage| -> Option<String> {
        if !entry.link {
            return None;
        }
        let target = entry.resolved.as_deref()?;
        if !inside_project(target) || !target.split('/').any(|segment| segment == "node_modules") {
            return None;
        }
        let target_entry = raw.packages.get(target)?;
        (!target_entry.link && target_entry.version.is_some()).then(|| target.to_string())
    };
    let link_targets: BTreeSet<String> = raw
        .packages
        .values()
        .filter(|entry| pointer_link_target(entry).is_none())
        .filter_map(|entry| entry.link.then(|| entry.resolved.clone()).flatten())
        .collect();
    let mut pointer_links: Vec<(String, String)> = Vec::new();
    // One entry speaks for all copies of a version, the first one, so the project's own go
    // before those older npm lists for a linked folder outside the project, and among them
    // the ones with a hash first. Last come the copies a tarball ships: the package is the
    // one the tree holds as itself, with its own `resolved` and edges. What the root or a
    // member bundles is installed like anything else, `inBundle` though npm marks it.
    let in_bundle = |at: &str| raw.packages.get(at).is_some_and(|entry| entry.in_bundle);
    let mut entries: Vec<(&String, &RawNpmPackage, bool)> = Vec::new();
    for (path, entry) in &raw.packages {
        let bundler = entry
            .in_bundle
            .then(|| super::bundle::shipping_bundler(path, in_bundle));
        entries.push((path, entry, bundler.flatten().is_some()));
    }
    entries.sort_by_key(|(path, entry, shipped)| {
        (*shipped, !inside_project(path), entry.integrity.is_none())
    });

    // Map each install_path to the locked dep_path it resolves to. We need
    // this for the nested-resolution walk, including local/workspace links
    // whose dep_path isn't just `name@version`.
    let mut install_path_info: BTreeMap<String, InstallPathInfo> = BTreeMap::new();

    for &(install_path, entry, shipped) in &entries {
        if install_path.is_empty() {
            continue; // root project, handled separately
        }
        if link_targets.contains(install_path) {
            continue;
        }
        // A directory no link reaches installs nothing. npm keeps one it has
        // stopped linking and marks it `extraneous`.
        if !entry.link && !install_path.split('/').any(|part| part == "node_modules") {
            continue;
        }

        // The install-path segment is what every other package in the
        // tree refers to. For non-aliased deps that's the real package
        // name; for `"h3-v2": "npm:h3@..."` it's the alias `h3-v2`.
        // Keep it as the LockedPackage.name so the linker drops the
        // dep into `node_modules/<alias>/` and transitive symlinks
        // resolve by the string that appears in consumers'
        // `dependencies` maps.
        let install_name = crate::npm::layout::package_name_from_install_path(install_path)
            .or_else(|| entry.name.clone())
            .ok_or_else(|| {
                Error::parse(
                    path,
                    format!("could not determine package name for '{install_path}'"),
                )
            })?;
        // npm writes `name:` only for aliases. If present and different
        // from the install-path segment, this is `"<alias>": "npm:<real>@..."`
        // and the real name is what we hit the registry with. If absent
        // or equal, it's a regular dep.
        let alias_of = entry
            .name
            .as_ref()
            .filter(|real| real.as_str() != install_name.as_str())
            .cloned();
        if let Some(target) = pointer_link_target(entry) {
            pointer_links.push((install_path.clone(), target));
            continue;
        }
        let (package_entry, version, dep_path, local_source) = if entry.link {
            let target = entry.resolved.as_ref().ok_or_else(|| {
                Error::parse(
                    path,
                    format!("linked package '{install_name}' has no resolved target"),
                )
            })?;
            let target_entry = raw.packages.get(target).ok_or_else(|| {
                Error::parse(
                    path,
                    format!("linked package '{install_name}' points to missing target '{target}'"),
                )
            })?;
            // npm writes no `version` on a local package whose manifest
            // declares none (a test fixture linked as `file:test/fixture`
            // is the common shape — mocha ships one). The resolver
            // defaults such a package to `0.0.0` (`install::workspace`);
            // mirror that so a read graph matches a fresh resolve instead
            // of refusing a lockfile npm itself wrote.
            let version = target_entry
                .version
                .clone()
                .unwrap_or_else(|| "0.0.0".to_string());
            // npm's empty target is the root, which a resolve calls `.`.
            let local = LocalSource::Link(PathBuf::from(if target.is_empty() {
                "."
            } else {
                target.as_str()
            }));
            (
                target_entry,
                version,
                local.dep_path(&install_name),
                Some(local),
            )
        } else {
            // A package whose manifest has no version lacks one here, which only git
            // can bring, and so does one that npm 5 or 6 recorded an address for.
            let version = entry.version.clone().unwrap_or_else(|| "0.0.0".to_string());
            let local_source = entry.resolved.as_deref().and_then(|r| {
                crate::npm::source::local_git_source_from_resolved(r)
                    .or_else(|| crate::npm::source::local_file_source_from_resolved(r))
                    .or_else(|| {
                        (entry.remote_tarball || remote_tarball_specs.contains(r)).then(|| {
                            LocalSource::RemoteTarball(crate::RemoteTarballSource {
                                url: r.to_string(),
                                integrity: entry.integrity.clone().unwrap_or_default(),
                                git_hosted: false,
                            })
                        })
                    })
            });
            let dep_path = match (&local_source, &alias_of) {
                (Some(local), _) => local.dep_path(&install_name),
                (None, Some(package)) => {
                    format!("{install_name}@{}", aliased_version(package, &version))
                }
                (None, None) => format!("{install_name}@{version}"),
            };
            (entry, version.clone(), dep_path, local_source)
        };
        install_path_info.insert(
            install_path.clone(),
            InstallPathInfo {
                name: install_name.clone(),
                dep_path: dep_path.clone(),
            },
        );

        // Same (name, version) may appear at multiple nest levels; keep the first occurrence.
        if graph.packages.contains_key(&dep_path) {
            continue;
        }

        let mut deps: BTreeMap<String, String> = BTreeMap::new();
        for dep_name in package_entry
            .dependencies
            .keys()
            .chain(package_entry.optional_dependencies.keys())
        {
            // Forward references — we'll resolve them in a second pass using
            // the node nested-resolution walk.
            deps.insert(dep_name.clone(), String::new());
        }
        // Preserve the declared ranges npm writes on each nested package
        // entry. Round-tripping these is what keeps
        // `aube install --no-frozen-lockfile` from rewriting every
        // `"^4.1.0"` to `"4.3.0"` on re-emit.
        let mut declared: BTreeMap<String, String> = BTreeMap::new();
        for (k, v) in package_entry
            .dependencies
            .iter()
            .chain(package_entry.optional_dependencies.iter())
        {
            declared.insert(k.clone(), v.clone());
        }

        // Keep the `resolved` URL on every registry package so the
        // npm writer can emit `resolved:` on every entry verbatim
        // (what npm itself writes), not just the aliased /
        // JSR-specific cases where the URL is strictly unrecoverable
        // from name+version. Dropping it was the single largest
        // source of churn against npm's own output.
        let tarball_url = package_entry
            .resolved
            .as_ref()
            .filter(|_| local_source.is_none())
            .filter(|u| u.starts_with("http://") || u.starts_with("https://"))
            .cloned();

        // Peer fields are copied verbatim from the lockfile entry.
        // Downstream (`aube-resolver::apply_peer_contexts`) reads
        // these two maps to decide which packages need a peer-context
        // suffix and which sibling symlinks to create in the isolated
        // virtual store. An npm lockfile without these fields
        // populated here would silently produce a tree where
        // peer-dependent packages can't find their peers at runtime.
        let peer_dependencies = package_entry.peer_dependencies.clone();
        let peer_dependencies_meta: BTreeMap<String, crate::PeerDepMeta> = package_entry
            .peer_dependencies_meta
            .iter()
            .map(|(k, v)| {
                (
                    k.clone(),
                    crate::PeerDepMeta {
                        optional: v.optional,
                    },
                )
            })
            .collect();

        graph.packages.insert(
            dep_path.clone(),
            LockedPackage {
                name: install_name,
                version,
                version_unrecorded: package_entry.version.is_none(),
                integrity: package_entry.integrity.clone(),
                dependencies: deps,
                peer_dependencies,
                peer_dependencies_meta,
                dep_path,
                local_source,
                os: package_entry.os.clone(),
                cpu: package_entry.cpu.clone(),
                libc: package_entry.libc.clone(),
                alias_of,
                tarball_url,
                declared_dependencies: declared,
                declared_dependencies_known: true,
                declared_optional: package_entry
                    .optional_dependencies
                    .keys()
                    .cloned()
                    .collect(),
                engines: package_entry.engines.clone(),
                bin: package_entry.bin.clone(),
                license: package_entry.license.clone(),
                funding: package_entry.funding.clone(),
                npm_only: aube_manifest::NpmOnly::from_manifest(|key| match key {
                    "acceptDependencies" => package_entry.accept_dependencies.as_ref(),
                    "workspaces" => package_entry.workspaces.as_ref(),
                    _ => None,
                }),
                has_install_script: package_entry.has_install_script,
                has_shrinkwrap: package_entry.has_shrinkwrap,
                in_bundle: shipped,
                deprecated: package_entry.deprecated.clone(),
                applied_extension: (package_entry.package_extensions_applied.as_ref())
                    .map(|record| Box::new(crate::AppliedExtension::from_npm(record))),
                npm_patch: (package_entry.patched.clone())
                    .and_then(|record| serde_json::from_value(record).ok()),
                bundled_dependencies: package_entry.bundle_dependencies.clone(),
                ..Default::default()
            },
        );
    }

    // Second pass: for each raw entry, resolve its transitive deps by walking
    // the npm nesting hierarchy. For an entry at `node_modules/foo`, a dep
    // `bar` resolves to whichever of `node_modules/foo/node_modules/bar` or
    // `node_modules/bar` exists — npm hoists shared versions to the root but
    // keeps conflicting versions nested.
    //
    // We then write the resolved (name → dep_path tail) back onto the
    // LockedPackage keyed by the *first* dep_path (name@version) we
    // stored. The map value is the substring that follows `<name>@` in
    // the target dep_path (just the version for simple packages), per
    // `LockedPackage.dependencies` doc — the linker recombines the
    // name and tail with an `@` separator when walking siblings.
    // Emitting the full dep_path here doubled the name and produced
    // broken sibling symlinks like `rolldown@rolldown@1.0.0` for every
    // transitive dep. This may lose fidelity if two entries share
    // (name, version) but have different resolved transitives —
    // npm.rs's data model doesn't express that, and in practice npm
    // dedupes only when the transitives match anyway.
    type ResolvedDepMap = BTreeMap<String, String>;
    // A pointer link resolves to whatever its target resolves to, whichever
    // of the two the map visited first.
    for (install_path, target) in pointer_links {
        if let Some(target_info) = install_path_info.get(&target) {
            let info = InstallPathInfo {
                name: target_info.name.clone(),
                dep_path: target_info.dep_path.clone(),
            };
            install_path_info.insert(install_path, info);
        }
    }

    // The tree itself, as [`super::tree`] places it: without the copies a
    // package's tarball ships, which installing that package puts in place,
    // and without a copy nothing requires, which npm flags `extraneous` and no
    // install creates.
    graph.npm_tree = entries
        .iter()
        .filter(|(at, _, shipped)| !shipped && inside_project(at))
        .filter(|(at, ..)| at.starts_with("node_modules/") || at.contains("/node_modules/"))
        .filter_map(|&(at, entry, _)| {
            let node = if entry.link {
                crate::NpmNode::Link(entry.resolved.clone()?)
            } else if entry.extraneous {
                return None;
            } else {
                let dep_path = &install_path_info.get(at)?.dep_path;
                crate::NpmNode::Package(super::canonical_key_from_dep_path(dep_path))
            };
            Some((at.clone(), node))
        })
        .collect();

    let mut resolved_by_dep_path: BTreeMap<String, (ResolvedDepMap, ResolvedDepMap)> =
        BTreeMap::new();
    for &(install_path, entry, _) in &entries {
        if install_path.is_empty() {
            continue;
        }
        if link_targets.contains(install_path) {
            continue;
        }
        let Some(info) = install_path_info.get(install_path) else {
            continue;
        };
        let package_entry = if entry.link {
            let Some(target) = entry.resolved.as_ref() else {
                continue;
            };
            let Some(target_entry) = raw.packages.get(target) else {
                unreachable!("first pass validates that linked package target '{target}' exists");
            };
            target_entry
        } else {
            entry
        };
        let dep_path = info.dep_path.clone();
        let lookup_path = if entry.link {
            entry.resolved.as_deref().unwrap_or(install_path.as_str())
        } else {
            install_path.as_str()
        };

        // Skip if another occurrence already produced a resolution for this
        // dep_path (first wins, matching how we built `graph.packages`).
        if resolved_by_dep_path.contains_key(&dep_path) {
            continue;
        }

        let mut resolved: BTreeMap<String, String> = BTreeMap::new();
        let mut resolved_optional: BTreeMap<String, String> = BTreeMap::new();
        for (dep_name, range, is_optional) in package_entry
            .dependencies
            .iter()
            .map(|(name, range)| (name, range, false))
            .chain(
                package_entry
                    .optional_dependencies
                    .iter()
                    .map(|(name, range)| (name, range, true)),
            )
        {
            if let Some(target_install_path) =
                crate::npm::layout::resolve_nested(lookup_path, dep_name, &install_path_info)
                && let Some(target_info) = install_path_info.get(&target_install_path)
            {
                let tail =
                    crate::npm::dep_path_tail(&target_info.name, &target_info.dep_path).to_string();
                resolved.insert(dep_name.clone(), tail.clone());
                if is_optional {
                    resolved_optional.insert(dep_name.clone(), tail);
                }
            } else if !is_optional
                && !package_entry.in_bundle
                && !package_entry.bundle_dependencies.contains(dep_name)
                && !package_entry.optional_dependencies.contains_key(dep_name)
            {
                // A required child with no entry: the lockfile is broken. Keep
                // the edge, pointing at nothing, as a pnpm lockfile missing the
                // same entry does. A resolver seeded with this graph then fetches
                // the child, where a dropped edge would lose the dependency from
                // the parent on the next write. An optional child is legitimately
                // absent, pruned for another platform.
                resolved.insert(dep_name.clone(), range.clone());
            }
        }
        // Peers, by placement. npm records the copy of a peer each dependent
        // sees — auto-installed and hoisted to the root, or nested beside the
        // dependent when the root's copy does not satisfy it — and ties it to
        // no regular dependency edge. The graph carries that placement as a
        // dependency edge so two downstream passes see it. `filter_graph`'s
        // reachability walk keeps a peer-only package alive: `react-dom`
        // reached solely through a transitive package's peer edge was pruned,
        // and the package died at runtime with `Cannot find package`. And
        // `apply_peer_contexts` takes the recorded copy when no ancestor
        // provides a satisfying one, where it used to fall back to the newest
        // version in the graph or to an ancestor's out-of-range copy
        // (eslint-plugin-react was handed xo's eslint 10 with npm's nested
        // eslint 9 sitting in the lockfile). An ancestor that satisfies the
        // range still wins, as it does for every lockfile shape. The range is
        // deliberately not added to `declared`: the npm writer emits only
        // declared names under `dependencies`, so the round trip stays
        // byte-identical. An optional peer (`peerDependenciesMeta`) is an
        // optional edge, so a provider that is otherwise only optionally
        // reachable keeps that classification and platform pruning can still
        // drop it.
        for peer_name in package_entry.peer_dependencies.keys() {
            if !has_peers || resolved.contains_key(peer_name) {
                continue;
            }
            if let Some(target_install_path) =
                crate::npm::layout::resolve_nested(lookup_path, peer_name, &install_path_info)
                && let Some(target_info) = install_path_info.get(&target_install_path)
            {
                let tail =
                    crate::npm::dep_path_tail(&target_info.name, &target_info.dep_path).to_string();
                let optional = package_entry
                    .peer_dependencies_meta
                    .get(peer_name)
                    .is_some_and(|meta| meta.optional);
                resolved.insert(peer_name.clone(), tail.clone());
                if optional {
                    resolved_optional.insert(peer_name.clone(), tail);
                }
            }
        }
        resolved_by_dep_path.insert(dep_path, (resolved, resolved_optional));
    }
    for (dep_path, (deps, optional_deps)) in resolved_by_dep_path {
        if let Some(pkg) = graph.packages.get_mut(&dep_path) {
            pkg.dependencies = deps;
            pkg.optional_dependencies = optional_deps;
        }
    }
    attach_bundles(path, content, &raw, &install_path_info, &mut graph)?;

    // Root importer: resolve direct deps from the "" entry. For root, the
    // only possible install path for `bar` is `node_modules/bar`.
    let root = raw.packages.get("").cloned().unwrap_or_default();

    let mut direct: Vec<DirectDep> = Vec::new();
    // Carry the declared range npm wrote on the root entry's
    // `dependencies`/`devDependencies`/`optionalDependencies` value
    // through to the importer's `specifier`. Without it the pnpm
    // writer emits an empty importer `specifiers:` map and pnpm's
    // frozen install rejects the lockfile with
    // `specifiers in the lockfile don't match package.json` — the same
    // way the non-root workspace importers below already thread it.
    //
    // One row per name, first section wins, in the order npm installs from
    // (`devDependencies` > `optionalDependencies` > `dependencies`,
    // `SectionPrecedence::Npm`). A manifest may list one package under two
    // sections — promptfoo carries `@anthropic-ai/claude-agent-sdk` as both
    // a dev and an optional dep, and npm mirrors both onto the root entry.
    // Recording both rows made the section check read the optional row as
    // `manifest section is devDependencies, lockfile section is
    // optionalDependencies` and refuse every frozen install.
    let mut seen: BTreeSet<String> = BTreeSet::new();
    let mut push_direct =
        |dep_name: &str, specifier: &str, dep_type: DepType, direct: &mut Vec<DirectDep>| {
            let root_path = format!("node_modules/{dep_name}");
            if let Some(info) = install_path_info.get(&root_path)
                && seen.insert(info.name.clone())
            {
                direct.push(DirectDep {
                    name: info.name.clone(),
                    dep_path: info.dep_path.clone(),
                    dep_type,
                    specifier: Some(specifier.to_string()),
                });
            }
        };
    // The root's link to a member under the member's own name, which npm
    // installs whatever section declares it, `--omit=dev` included
    // (`aube_lockfile::declared_dependencies`). Another name linked to the
    // member is an ordinary dependency. So is the link to the root itself, which npm records
    // with an empty target, unless `workspaces` lists the root.
    let lists_root = workspaces.as_ref().is_some_and(|it| it.lists_root());
    let links_a_member = |dep_name: &str| {
        raw.packages
            .get(&format!("node_modules/{dep_name}"))
            .filter(|entry| entry.link)
            .and_then(|entry| entry.resolved.as_deref())
            .is_some_and(|target| match target {
                "" => lists_root && raw.name.as_deref() == Some(dep_name),
                _ => {
                    is_member(target)
                        && directory_name(target, raw.packages.get(target)) == dep_name
                }
            })
    };
    for (dep_name, specifier) in root
        .dependencies
        .iter()
        .chain(&root.optional_dependencies)
        .chain(&root.dev_dependencies)
        .filter(|(dep_name, _)| links_a_member(dep_name.as_str()))
    {
        push_direct(dep_name, specifier, DepType::Production, &mut direct);
    }
    for (dep_name, specifier) in &root.dev_dependencies {
        push_direct(dep_name, specifier, DepType::Dev, &mut direct);
    }
    for (dep_name, specifier) in &root.optional_dependencies {
        push_direct(dep_name, specifier, DepType::Optional, &mut direct);
    }
    for (dep_name, specifier) in &root.dependencies {
        push_direct(dep_name, specifier, DepType::Production, &mut direct);
    }
    for (dep_name, specifier) in required_peers_not_declared(&root, has_peers) {
        push_direct(dep_name, specifier, DepType::Production, &mut direct);
    }

    // npm symlinks every workspace member (and any other top-level
    // `npm install ../local-pkg` link) into the root `node_modules/`
    // regardless of what the root manifest declares. Each one shows
    // up in the lockfile as `node_modules/<name>: { link: true,
    // resolved: "<rel>" }`. Surface those as direct deps of the
    // root importer so the linker recreates the same symlinks on
    // `aube install`. Without this, builds that resolve workspace
    // packages from the repo root (Angular CLI / Nx / many monorepo
    // build tools) silently break when migrating npm-managed
    // workspaces over to aube — the root `node_modules/<ws-pkg>`
    // entry simply isn't created. Sorted by name for deterministic
    // ordering.
    //
    // Not a link to a `file:` directory that is no member, nor a link to a
    // member under another name: that one is its dependent's edge, placed at
    // the root only because npm hoists all it can, and npm leaves it out with
    // its dependent (a member's dev alias of another member under
    // `--omit=dev`). The root sees it when it declares it, which `direct`
    // covers, and a fresh resolve gives the root no other edge to it. Nor a
    // member's link back to a root that `workspaces` doesn't list.
    let file_targets = file_dependency_targets(&raw, &link_targets, &install_path_info);
    let already_added: BTreeSet<&str> = direct.iter().map(|d| d.name.as_str()).collect();
    let mut workspace_links: Vec<DirectDep> = Vec::new();
    for (install_path, raw_entry) in &raw.packages {
        if !raw_entry.link {
            continue;
        }
        let Some(rest) = install_path.strip_prefix("node_modules/") else {
            continue;
        };
        if raw_entry.resolved.as_ref().is_some_and(|target| {
            if target.is_empty() || is_member(target) {
                !links_a_member(rest)
            } else {
                members.is_some() || file_targets.contains(target)
            }
        }) {
            continue;
        }
        // Only consider top-level entries: `node_modules/<name>` or
        // `node_modules/@scope/<name>`. A nested `node_modules/`
        // segment means this is a non-hoisted nested link, not a
        // root symlink.
        if rest.contains("/node_modules/") {
            continue;
        }
        let segments = rest.split('/').count();
        let expected = if rest.starts_with('@') { 2 } else { 1 };
        if segments != expected {
            continue;
        }
        let Some(info) = install_path_info.get(install_path) else {
            continue;
        };
        if already_added.contains(info.name.as_str()) {
            continue;
        }
        workspace_links.push(DirectDep {
            name: info.name.clone(),
            dep_path: info.dep_path.clone(),
            dep_type: DepType::Production,
            specifier: None,
        });
    }
    workspace_links.sort_by(|a, b| a.name.cmp(&b.name));
    direct.extend(workspace_links);

    graph.importers.insert(".".to_string(), direct);
    if let Some(entry) = root.as_recorded {
        let recorded = super::write::recorded_fields("", entry);
        graph.recorded_projects.insert(".".to_string(), recorded);
    }

    // Importers: npm records a linked directory twice. `node_modules/<name>`
    // is the link, and the target path (`web`, `packages/app`, `vendor/local`)
    // carries the directory's own dependency sections. npm installs those
    // sections, dev dependencies included, for a workspace member, and
    // equally for a `file:` directory dependency inside the project. So each
    // is an importer, which links its `node_modules` and keeps its sections
    // on a rewrite. A `file:` target outside the project gets nothing
    // installed, so it is only a link.
    //
    // The member patterns come from the LOCKFILE's own copy first: npm
    // mirrors `workspaces` into `packages[""]`, so a lockfile is
    // self-describing. The manifest is the fallback for a lockfile written
    // before that field was emitted, and `members` replaces both. Without
    // patterns, every target but an outside `file:` one is kept: members may be
    // declared outside package.json (a `pnpm-workspace.yaml` project converted
    // to npm format), and dropping a real member breaks its install.
    for target in &link_targets {
        if target.is_empty() {
            continue;
        }
        let inside = inside_project(target);
        let file_target = file_targets.contains(target);
        let importer = if members.is_none() && member_patterns.is_empty() {
            inside || !file_target
        } else {
            is_member(target) || (inside && file_target)
        };
        if !importer {
            continue;
        }
        let Some(package_entry) = raw.packages.get(target) else {
            continue;
        };
        let mut direct = Vec::new();
        // One row per name, in npm's order, as for the root.
        let mut seen: BTreeSet<String> = BTreeSet::new();
        for (dep_name, specifier, dep_type) in package_entry
            .dev_dependencies
            .iter()
            .map(|(name, spec)| (name, spec, DepType::Dev))
            .chain(
                package_entry
                    .optional_dependencies
                    .iter()
                    .map(|(name, spec)| (name, spec, DepType::Optional)),
            )
            .chain(
                package_entry
                    .dependencies
                    .iter()
                    .map(|(name, spec)| (name, spec, DepType::Production)),
            )
            .chain(
                required_peers_not_declared(package_entry, has_peers)
                    .map(|(name, spec)| (name, spec, DepType::Production)),
            )
        {
            if let Some(target_install_path) =
                crate::npm::layout::resolve_nested(target, dep_name, &install_path_info)
                && let Some(info) = install_path_info.get(&target_install_path)
                && seen.insert(info.name.clone())
            {
                direct.push(DirectDep {
                    name: info.name.clone(),
                    dep_path: info.dep_path.clone(),
                    dep_type,
                    specifier: Some(specifier.clone()),
                });
            }
        }
        graph.importers.insert(target.clone(), direct);
        if let Some(entry) = package_entry.as_recorded.clone() {
            let recorded = super::write::recorded_fields(target, entry);
            graph.recorded_projects.insert(target.clone(), recorded);
        }
    }
    // A member that has lost its link to a package of its name is listed all the same.
    for (path, entry) in &raw.packages {
        if !path.is_empty()
            && !entry.link
            && crate::npm::layout::package_name_from_install_path(path).is_none()
            && is_member(path)
            && !graph.recorded_projects.contains_key(path)
            && let Some(entry) = entry.as_recorded.clone()
        {
            let recorded = super::write::recorded_fields(path, entry);
            graph.recorded_projects.insert(path.clone(), recorded);
        }
    }
    graph.tell_aliases_apart();
    Ok(graph)
}

/// [`LockfileGraph::unlinked_members`] of the npm lockfile at `path` alone.
pub fn unlinked_members(path: &Path) -> Result<BTreeSet<UnlinkedMember>, Error> {
    let mut raw: RawNpmLockfile = crate::parse_json(path, &crate::read_lockfile(path)?)?;
    let workspaces = workspaces_of(&raw, &Default::default());
    let patterns = workspaces.as_ref().map_or(&[][..], |it| it.patterns());
    Ok(link_members(&mut raw, |path| {
        aube_workspace::matches_member_patterns(path, patterns)
    }))
}

/// The root's `workspaces`, from the lockfile's own copy where it has one.
fn workspaces_of(
    raw: &RawNpmLockfile,
    manifest: &aube_manifest::PackageJson,
) -> Option<aube_manifest::Workspaces> {
    raw.packages
        .get("")
        .and_then(|root| root.workspaces.as_ref())
        .and_then(|declared| aube_manifest::Workspaces::deserialize(declared).ok())
        .or_else(|| manifest.workspaces.clone())
}

/// The package name of the directory at `path`, which npm records in its entry
/// only where it isn't the directory's own.
fn directory_name<'a>(path: &'a str, entry: Option<&'a RawNpmPackage>) -> &'a str {
    entry
        .and_then(|entry| entry.name.as_deref())
        .unwrap_or_else(|| super::folder_name(path))
}

/// Turn the entries of [`LockfileGraph::unlinked_members`] into the links npm has
/// there, and return them.
///
/// npm links every member at the root, whatever version is asked for there, and at
/// any other place whose range the member meets. The entry can name a version that
/// the member had before. That it has no `resolved` and no `integrity` isn't enough:
/// npm leaves out both for a registry package too, when it writes the lockfile from
/// an existing `node_modules`.
fn link_members(
    raw: &mut RawNpmLockfile,
    is_member: impl Fn(&str) -> bool,
) -> BTreeSet<UnlinkedMember> {
    use crate::npm::layout::package_name_from_install_path;

    let members: BTreeMap<&str, (&str, &str)> = raw
        .packages
        .iter()
        .filter(|(path, entry)| {
            !path.is_empty()
                && !entry.link
                && package_name_from_install_path(path).is_none()
                && is_member(path)
        })
        .map(|(path, entry)| {
            let version = entry.version.as_deref().unwrap_or("0.0.0");
            (directory_name(path, Some(entry)), (path.as_str(), version))
        })
        .collect();
    let member_at = |path: &str, entry: &RawNpmPackage| {
        if entry.link || entry.in_bundle || entry.resolved.is_some() || entry.integrity.is_some() {
            return None;
        }
        let name = package_name_from_install_path(path)?;
        if entry.name.as_ref().is_some_and(|real| *real != name) {
            return None;
        }
        let (dir, current) = *members.get(name.as_str())?;
        let version = entry.version.clone()?;
        let parent = path.strip_suffix(&format!("node_modules/{name}"))?;
        let meets = || {
            let parent = raw.packages.get(parent.trim_end_matches('/'))?;
            let range = [
                &parent.dependencies,
                &parent.optional_dependencies,
                &parent.dev_dependencies,
                &parent.peer_dependencies,
            ]
            .into_iter()
            .find_map(|declared| declared.get(&name))?;
            Some(aube_semver::Range::parse(range)?.satisfies_str(current))
        };
        (parent.is_empty() || version == current || meets() == Some(true)).then(|| UnlinkedMember {
            dir: dir.to_string(),
            name,
            version,
        })
    };
    let found: Vec<(String, UnlinkedMember)> = raw
        .packages
        .iter()
        .filter_map(|(path, entry)| Some((path.clone(), member_at(path, entry)?)))
        .collect();
    let mut linked = BTreeSet::new();
    for (path, member) in found {
        let link = RawNpmPackage {
            link: true,
            resolved: Some(member.dir.clone()),
            ..Default::default()
        };
        raw.packages.insert(path, link);
        linked.insert(member);
    }
    linked
}

/// [`LockfileGraph::nested_peers`] of `raw`. A copy that the package's own archive ships
/// isn't one, and neither is a dependency that the package lists as a peer too.
fn nested_peers(raw: &RawNpmLockfile) -> BTreeSet<String> {
    let requires = |package: &RawNpmPackage, peer: &str| {
        let optional = package.peer_dependencies_meta.get(peer);
        !package.dependencies.contains_key(peer)
            && !package.optional_dependencies.contains_key(peer)
            && !optional.is_some_and(|meta| meta.optional)
            && (package.peer_dependencies.get(peer))
                // The writer can't place a peer by another kind of range.
                .is_some_and(|range| aube_semver::Range::parse_loose(range).is_some())
    };
    let is_nested = |path: &str| {
        let above = crate::npm::layout::split_last_node_modules(path);
        above.is_some_and(|(above, name)| {
            crate::npm::layout::package_name_from_install_path(above).is_some()
                && (raw.packages.get(above)).is_some_and(|package| requires(package, name))
        })
    };
    let entries = raw.packages.iter().filter(|(_, entry)| !entry.in_bundle);
    let nested = entries.filter(|(path, _)| is_nested(path));
    nested.map(|(path, _)| path.clone()).collect()
}

/// The link targets of the `file:` dependencies the project declares, in the
/// root entry and each target entry inside the project, which hold the
/// declarations: what the link each one resolves to from its directory
/// points at. A specifier spells the directory as its author wrote it,
/// relative to the declaring directory or absolute, while the link records
/// it relative to the project.
fn file_dependency_targets(
    raw: &RawNpmLockfile,
    link_targets: &BTreeSet<String>,
    install_path_info: &BTreeMap<String, InstallPathInfo>,
) -> BTreeSet<String> {
    let mut targets = BTreeSet::new();
    for (dir, entry) in raw.packages.iter().filter(|(path, _)| {
        path.is_empty() || (link_targets.contains(*path) && inside_project(path))
    }) {
        for (name, spec) in entry
            .dependencies
            .iter()
            .chain(&entry.dev_dependencies)
            .chain(&entry.optional_dependencies)
        {
            if !spec.starts_with("file:") && !aube_util::pkg::is_path_spec(spec) {
                continue;
            }
            if let Some(target) = crate::npm::layout::resolve_nested(dir, name, install_path_info)
                .and_then(|link| raw.packages.get(&link))
                .filter(|link| link.link)
                .and_then(|link| link.resolved.as_ref())
                && link_targets.contains(target)
            {
                targets.insert(target.clone());
            }
        }
    }
    targets
}

/// Whether a project-relative path from the lockfile lies inside the project.
pub(super) fn inside_project(path: &str) -> bool {
    !path.starts_with("../") && path != ".." && !Path::new(path).is_absolute()
}

/// Whether npm links the folder at `path`, from the project root, that `spec` asks for, and
/// doesn't copy it. Under `install-links` it links only what lies inside the project, and
/// only for a specifier that starts with a dot (`#nodeFromSpec` in arborist). A workspace's
/// projects are linked whatever this says.
pub fn links_folder(spec: &str, path: &str) -> bool {
    !aube_util::engine_context().npm_copies_folders
        || (spec.starts_with("file:./") || spec.starts_with("file:../")) && inside_project(path)
}

/// An importer's required peers that no dependency section already
/// declares, as (name, range) — the ones npm 7+ auto-installs into an
/// ancestor `node_modules/` and that aube's own resolver seeds onto the
/// importer as a `Production` direct dep carrying the peer range
/// (`auto_install_peers`). The reader has to surface them the same way:
/// the freshness check compares the manifest's required peers against the
/// importer's recorded specifiers, so leaving them out read every
/// workspace member with a peer as `manifest adds <peer>@<range>` under
/// `--frozen-lockfile` (apollo-server's `@apollo/cache-control-types`,
/// socket.io's cluster adapter). An optional peer (`peerDependenciesMeta`)
/// is never auto-installed, so it stays out, and so does every peer without
/// `has_peers`.
fn required_peers_not_declared(
    entry: &RawNpmPackage,
    has_peers: bool,
) -> impl Iterator<Item = (&String, &String)> + '_ {
    let peers = has_peers.then_some(&entry.peer_dependencies);
    peers.into_iter().flatten().filter(|(name, _)| {
        !entry
            .peer_dependencies_meta
            .get(*name)
            .is_some_and(|meta| meta.optional)
            && !entry.dependencies.contains_key(*name)
            && !entry.dev_dependencies.contains_key(*name)
            && !entry.optional_dependencies.contains_key(*name)
    })
}

/// Lift a pre-npm-7 nested-`dependencies` tree into the flat,
/// install-path-keyed `RawNpmLockfile.packages` representation the
/// v2/v3 reader consumes. npm's nesting encodes the install path
/// exactly as the v2/v3 `packages` keys do — a top-level
/// `dependencies.foo` lives at `node_modules/foo`; a nested
/// `dependencies.foo.dependencies.bar` (npm nests only the conflicting
/// version, hoisting the shared one to the top) lives at
/// `node_modules/foo/node_modules/bar` — so the synthesized paths feed
/// `resolve_nested` and the hoist walk with no special-casing.
///
/// v1 lockfiles list every resolved package (direct + hoisted
/// transitive) flat at the top level and carry no `""` root entry
/// marking which are direct, so the root importer's deps are taken from
/// the manifest (the yarn-classic precedent). Reading the manifest is
/// the *correct* source, not a shortcut: mislabeling a hoisted
/// transitive as a root direct dep would over-hoist it into aube's
/// isolated root `node_modules/` and break the phantom-dep guarantee.
pub(super) fn lift_legacy_to_packages(
    legacy: &RawNpmLegacyLockfile,
    manifest: &aube_manifest::PackageJson,
) -> RawNpmLockfile {
    let mut packages: BTreeMap<String, RawNpmPackage> = BTreeMap::new();

    // The `""` root entry: the v2/v3 reader reads the project's direct
    // deps (and their declared ranges, used as importer specifiers) from
    // its `dependencies`/`devDependencies`/`optionalDependencies`
    // sections. Synthesize them from the manifest. name/version are
    // unused by the reader for the root entry, so they stay defaulted.
    packages.insert(
        String::new(),
        RawNpmPackage {
            dependencies: manifest.dependencies.clone(),
            dev_dependencies: manifest.dev_dependencies.clone(),
            optional_dependencies: manifest.optional_dependencies.clone(),
            ..Default::default()
        },
    );

    lift_legacy_tree(&legacy.dependencies, "", false, &mut packages);

    // As npm 7 does: an optional entry is an optional dependency of what requires it,
    // unless that is optional too, which leaves it open.
    let optional: Vec<(String, String)> = packages
        .iter()
        .filter(|(path, entry)| !path.is_empty() && !entry.optional)
        .flat_map(|(path, entry)| entry.dependencies.keys().map(move |name| (path, name)))
        .filter(|(path, name)| {
            crate::npm::layout::resolve_nested(path, name, &packages)
                .is_some_and(|dependency| packages[&dependency].optional)
        })
        .map(|(path, name)| (path.clone(), name.clone()))
        .collect();
    for (path, name) in optional {
        if let Some(entry) = packages.get_mut(&path)
            && let Some(range) = entry.dependencies.remove(&name)
        {
            entry.optional_dependencies.insert(name, range);
        }
    }

    // Honesty diagnostic for the pre-npm-5 flat-shrinkwrap limitation
    // (see `legacy_unreferenced_top_level`): a fully-hoisted npm 3/4
    // shrinkwrap omits `requires`, so a top-level transitive whose incoming
    // edge is recorded nowhere is unreachable and the writer's reachability
    // walk drops it — it will not install. Surface it rather than silently
    // shipping a broken tree. Legacy-path-only: never runs for v2/v3.
    let orphans = legacy_unreferenced_top_level(legacy, &packages, manifest);
    if !orphans.is_empty() {
        let list = orphans.join(", ");
        tracing::warn!(
            code = aube_codes::warnings::WARN_AUBE_LOCKFILE_LEGACY_INCOMPLETE_GRAPH,
            "legacy lockfile omits dependency edges for {} hoisted package(s) ({list}); they are unreachable from the project's dependencies and will not be installed. Re-lock with a modern npm for a complete graph.",
            orphans.len(),
        );
    }

    RawNpmLockfile {
        lockfile_version: Some(1),
        name: None,
        version: None,
        packages,
    }
}

/// Top-level legacy packages with NO incoming edge — referenced by neither
/// the project manifest nor any lifted package's recorded dependencies
/// (`requires` plus nesting-derived edges). Such a package is unreachable
/// from the project's dependencies, so the reachability-pruning writer drops
/// it and it never installs. The cause is structural: a fully-hoisted npm
/// 3/4 `npm-shrinkwrap.json` records transitives at the top level but omits
/// the `requires` links that say which package needs them, so the edge
/// exists nowhere in the file and is unrecoverable from the lockfile alone
/// (npm 3 rebuilt it by reading each fetched package.json — a thing a
/// lockfile reader cannot do). Returning the list lets the caller warn.
pub(super) fn legacy_unreferenced_top_level(
    legacy: &RawNpmLegacyLockfile,
    packages: &BTreeMap<String, RawNpmPackage>,
    manifest: &aube_manifest::PackageJson,
) -> Vec<String> {
    let mut referenced: BTreeSet<&str> = BTreeSet::new();
    for k in manifest
        .dependencies
        .keys()
        .chain(manifest.dev_dependencies.keys())
        .chain(manifest.optional_dependencies.keys())
    {
        referenced.insert(k.as_str());
    }
    for (install_path, pkg) in packages {
        if install_path.is_empty() {
            continue;
        }
        for dep_name in pkg
            .dependencies
            .keys()
            .chain(pkg.optional_dependencies.keys())
        {
            referenced.insert(dep_name.as_str());
        }
    }
    legacy
        .dependencies
        .keys()
        .filter(|name| !referenced.contains(name.as_str()))
        .cloned()
        .collect()
}

/// Recursively flatten one level of the legacy `dependencies` tree, the
/// packages installed under `parent` (empty for the project), pushing one
/// `RawNpmPackage` per entry and recursing into nested `dependencies`
/// one `node_modules` level deeper.
///
/// In a linked folder (`in_folder`) npm 5 marks all of them as bundled, which is
/// wrong: no archive has them.
fn lift_legacy_tree(
    deps: &BTreeMap<String, RawNpmLegacyDep>,
    parent: &str,
    in_folder: bool,
    out: &mut BTreeMap<String, RawNpmPackage>,
) {
    for (name, dep) in deps {
        let mut location = if parent.is_empty() {
            format!("node_modules/{name}")
        } else {
            format!("{parent}/node_modules/{name}")
        };
        let address = dep.version.as_deref().and_then(LegacyAddress::parse);
        let children_in_folder =
            matches!(address, Some(LegacyAddress::Folder(_))) || in_folder && dep.is_bundled();
        // Edges come from `requires` (declared name → range), which the
        // reader uses to seed forward-refs and preserve declared ranges;
        // the second pass resolves the actual target via the nested-tree
        // walk. Next to those, a nested child is only where npm put a
        // dependency of a dependency. Pre-npm-5 shrinkwraps omit `requires`
        // entirely and express edges ONLY through nesting, so there a nested
        // child IS a declared dependency of its parent — take those names (a
        // `*` range stands in for the unrecorded specifier; the resolved
        // target still comes from the nested-tree walk). A hoisted-to-root
        // transitive of a no-`requires` shrinkwrap has no edge anywhere in
        // the file and stays unrecoverable — a flat-layout limitation
        // documented in the PR.
        let mut dependencies = dep.requires.clone();
        if dependencies.is_empty() {
            let nested = dep.dependencies.keys();
            dependencies.extend(nested.map(|child| (child.clone(), "*".to_string())));
        }
        // v1 records bundled deps only as a per-entry `bundled: true`
        // flag on each nested child; it has no parent-level
        // `bundleDependencies` array the way v3 does. The install path
        // keys off the parent's `bundled_dependencies` to avoid fetching
        // the bundled closure (it ships inside the parent's tarball), so
        // reconstruct that array here from the direct `bundled` children
        // — otherwise a v1 restore promotes the whole bundled subtree to
        // registry-fetch nodes and breaks `--offline`.
        let bundle_dependencies: Vec<String> = dep
            .dependencies
            .iter()
            .filter(|(_, child)| child.is_bundled() && !children_in_folder)
            .map(|(child_name, _)| child_name.clone())
            .collect();
        let mut entry = RawNpmPackage {
            version: dep.version.clone(),
            resolved: match &dep.resolved {
                Some(serde_json::Value::String(url)) => Some(url.clone()),
                _ => None,
            },
            integrity: dep.integrity.clone(),
            dependencies,
            optional: dep.optional,
            in_bundle: dep.is_bundled() && !in_folder,
            bundle_dependencies,
            ..Default::default()
        };
        match address {
            Some(LegacyAddress::Registry {
                name,
                version,
                archive,
            }) => {
                entry.name = Some(name);
                entry.version = Some(version.to_string());
                entry.resolved = archive.map(str::to_string).or(entry.resolved);
            }
            Some(LegacyAddress::Package { address, archive }) => {
                entry.version = None;
                entry.resolved = Some(address.to_string());
                entry.remote_tarball = archive;
            }
            // npm 7 writes a link to the folder, and what the folder has
            // installed goes under the folder's own path.
            Some(LegacyAddress::Folder(folder)) => {
                let link = RawNpmPackage {
                    link: true,
                    optional: dep.optional,
                    resolved: Some(folder.clone()),
                    ..Default::default()
                };
                out.insert(location, link);
                location = folder;
                entry.version = None;
            }
            None => {}
        }
        // Two links can have the same folder, and a folder can be the project itself.
        out.entry(location.clone()).or_insert(entry);
        lift_legacy_tree(&dep.dependencies, &location, children_in_folder, out);
    }
}

/// Where the tree of a version 1 lockfile has each package and link, as the entries of a later
/// one. They have what tells a copy, and nothing else.
pub(super) fn version_1_places(
    dependencies: &serde_json::Map<String, serde_json::Value>,
) -> BTreeMap<String, super::existing::Entry> {
    let mut packages = BTreeMap::new();
    let tree = serde_json::Value::Object(dependencies.clone());
    if let Ok(tree) = serde_json::from_value(tree) {
        lift_legacy_tree(&tree, "", false, &mut packages);
    }
    let places = packages.into_iter().map(|(at, package)| {
        let entry = if package.link {
            json!({ "resolved": package.resolved, "link": true })
        } else {
            // The graph has a package without a version under this one too.
            let version = package.version.as_deref().unwrap_or("0.0.0");
            json!({ "version": version, "inBundle": package.in_bundle })
        };
        (at, entry)
    });
    places
        .filter_map(|(at, entry)| Some((at, entry.as_object()?.clone())))
        .collect()
}

/// What npm 5 and 6 write as the `version` of an entry that isn't the registry's
/// `name@version`. npm 7 and later have it in the entry's `name` and `resolved`, and
/// `version` is from the package's manifest.
enum LegacyAddress<'a> {
    /// An alias, `npm:is-number@7.0.0`, or the archive that the registry has of a
    /// version, which is how the first npm 5 wrote every package.
    Registry {
        name: String,
        version: &'a str,
        archive: Option<&'a str>,
    },
    /// `file:packages/tool`, as the path of the folder.
    Folder(String),
    /// A git repository at a commit, or an archive: by URL, or by `file:` path.
    Package { address: &'a str, archive: bool },
}

impl<'a> LegacyAddress<'a> {
    /// `None` for a version, and for an address of a kind that npm didn't write.
    fn parse(version: &'a str) -> Option<Self> {
        if let Some(alias) = version.strip_prefix("npm:") {
            let (name, version) = alias.rsplit_once('@')?;
            return Some(Self::Registry {
                name: name.to_string(),
                version,
                archive: None,
            });
        }
        if let Some(path) = version.strip_prefix("file:")
            && !LocalSource::path_looks_like_tarball(Path::new(path))
        {
            let folder = aube_util::path::normalize_dep_path(path);
            // npm's path of the project itself is empty.
            let is_project = folder == ".";
            return Some(Self::Folder(if is_project {
                String::new()
            } else {
                folder
            }));
        }
        let git = crate::npm::source::local_git_source_from_resolved(version).is_some();
        let archive = !git && LocalSource::looks_like_remote_tarball_url(version);
        if archive
            && let Some((name, published)) = aube_util::url::registry_tarball_package(version)
            && node_semver::Version::parse(published).is_ok()
        {
            return Some(Self::Registry {
                name,
                version: published,
                archive: Some(version),
            });
        }
        (git || archive || version.starts_with("file:")).then_some(Self::Package {
            address: version,
            archive,
        })
    }
}

/// Canonical project-relative form of an npm `packages` install path
/// (or a `link.resolved` target). `--prefix` installs prepend a climb
/// out of npm's cwd back to the project dir
/// (`../../../abs/proj/node_modules/foo`) instead of the canonical
/// project-relative spelling (`node_modules/foo`). Only those outside-root
/// paths are stripped. Workspace-member install paths such as
/// `packages/cli/node_modules/commander` are already project-relative and
/// must be preserved so member-local dependencies do not collapse onto the
/// root hoist slot.
fn canonical_install_path(install_path: &str) -> &str {
    if install_path.starts_with("node_modules/") || !looks_outside_project_prefix(install_path) {
        return install_path;
    }
    match install_path.find("node_modules/") {
        Some(idx) => &install_path[idx..],
        None => install_path,
    }
}

fn looks_outside_project_prefix(path: &str) -> bool {
    path.starts_with("../")
        || path.starts_with('/')
        || path.starts_with("\\\\")
        || path.as_bytes().get(1) == Some(&b':')
}

/// Hang each package's bundle, as the lockfile records it, on the package
/// ([`LockedPackage::bundled_packages`]). The entries are kept whole, so a
/// lockfile that has some is parsed a second time, those alone as plain JSON.
fn attach_bundles(
    path: &Path,
    content: &str,
    raw: &RawNpmLockfile,
    install_path_info: &BTreeMap<String, InstallPathInfo>,
    graph: &mut LockfileGraph,
) -> Result<(), Error> {
    // Version 1 has the marks and not the names, which are taken from them.
    if raw.lockfile_version.unwrap_or(1) < 2 {
        return Ok(());
    }
    for pkg in graph.packages.values_mut() {
        pkg.bundled_packages = Some(Vec::new());
    }
    if !raw.packages.values().any(|entry| entry.in_bundle) {
        return Ok(());
    }
    let unparsed: UnparsedEntries = serde_json::from_str(content)
        .map_err(|err| Error::parse_json_err(path, content.to_string(), &err))?;
    let mut packages = serde_json::Map::new();
    for (key, entry) in unparsed.packages.0 {
        let install_path = canonical_install_path(&key);
        if raw.packages.get(install_path).is_some_and(|e| e.in_bundle) {
            let entry = crate::parse_json(path, entry.get())?;
            packages.insert(install_path.to_string(), entry);
        }
    }
    for (bundler, records) in super::bundle::from_lockfile(&packages) {
        if let Some(info) = install_path_info.get(&bundler)
            && let Some(pkg) = graph.packages.get_mut(&info.dep_path)
            && pkg.bundled().is_empty()
        {
            pkg.bundled_packages = Some(records);
        }
    }
    Ok(())
}

/// An npm lockfile's entries as text, in the file's order.
#[derive(serde::Deserialize)]
struct UnparsedEntries<'a> {
    #[serde(borrow, default)]
    packages: Members<'a>,
}

#[derive(Default)]
struct Members<'a>(Vec<(String, &'a serde_json::value::RawValue)>);

impl<'de: 'a, 'a> serde::Deserialize<'de> for Members<'a> {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Visitor;
        impl<'de> serde::de::Visitor<'de> for Visitor {
            type Value = Members<'de>;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a map of lockfile entries")
            }

            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                mut map: A,
            ) -> Result<Self::Value, A::Error> {
                let mut members = Vec::new();
                while let Some(member) = map.next_entry()? {
                    members.push(member);
                }
                Ok(Members(members))
            }
        }
        deserializer.deserialize_map(Visitor)
    }
}

/// Rewrite every `packages` key and every link's target to its canonical
/// project-relative form (see [`canonical_install_path`]) so
/// `--prefix`-written lockfiles read identically to in-directory ones.
/// A no-op where npm wrote project-relative paths. There a path that climbs
/// belongs to a linked folder outside the project, whose own
/// `../shared/node_modules/foo` must not pass for the project's `foo`.
///
/// `link_target` gives the `resolved` of a link. That of any other package is an address,
/// which stays as it is.
pub(super) fn normalize_install_path_prefixes<E>(
    packages: &mut BTreeMap<String, E>,
    link_target: impl Fn(&mut E) -> Option<&mut String>,
) {
    let mut installed = packages
        .keys()
        .filter(|path| path.contains("node_modules/"));
    if installed.any(|path| canonical_install_path(path) == path.as_str()) {
        return;
    }
    for (path, mut entry) in std::mem::take(packages) {
        if let Some(target) = link_target(&mut entry) {
            *target = canonical_install_path(target).to_string();
        }
        // First write wins, mirroring the rest of the reader's
        // dedupe-by-canonical-path behavior.
        packages
            .entry(canonical_install_path(&path).to_string())
            .or_insert(entry);
    }
}
