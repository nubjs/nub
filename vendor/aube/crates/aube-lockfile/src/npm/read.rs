use crate::{DepType, DirectDep, Error, LocalSource, LockedPackage, LockfileGraph};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use super::raw::{
    InstallPathInfo, RawNpmLegacyDep, RawNpmLegacyLockfile, RawNpmLockfile, RawNpmPackage,
};
/// Parse a package-lock.json or npm-shrinkwrap.json file into a LockfileGraph.
///
/// `manifest` is consulted only on the legacy (`lockfileVersion < 2` or
/// absent) path, where the lockfile carries no `""` root entry marking
/// which packages are direct deps — those come from package.json, the
/// same way the yarn-classic reader recovers importers. The v2/v3 path
/// ignores it.
pub fn parse(path: &Path, manifest: &aube_manifest::PackageJson) -> Result<LockfileGraph, Error> {
    let content = crate::read_lockfile(path)?;
    let mut raw: RawNpmLockfile = crate::parse_json(path, content)?;

    // Pre-npm-7 lockfiles — `package-lock.json` `lockfileVersion 1`
    // (npm 5/6) and pre-2017 `npm-shrinkwrap.json` (no `lockfileVersion`,
    // hence the `unwrap_or(1)` default) — use a nested `dependencies`
    // tree and have no flat `packages` map. Lift either into the same
    // flat install-path-keyed representation the v2/v3 reader below
    // consumes, then fall through unchanged. This is the whole legacy
    // story: one pre-pass, the battle-tested nested-resolution / hoist /
    // importer pipeline reused verbatim. Re-reading the file on this
    // rare path keeps the common v2/v3 path a single allocation-free
    // parse.
    let lifted = raw.lockfile_version.unwrap_or(1) < 2;
    if lifted {
        let content = crate::read_lockfile(path)?;
        let legacy: RawNpmLegacyLockfile = crate::parse_json(path, content)?;
        raw = lift_legacy_to_packages(&legacy, manifest);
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
    normalize_install_path_prefixes(&mut raw);

    let mut graph = LockfileGraph {
        importers: BTreeMap::new(),
        packages: BTreeMap::new(),
        ..Default::default()
    };

    // npm does not tag remote-tarball package entries separately from
    // registry packages: both use an HTTP(S) `resolved` URL. The declared
    // dependency specifier is the discriminator. Collect every URL spec so
    // matching entries retain their non-registry identity instead of later
    // being sent through packument validation.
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
    // that resolves to it, so it creates no package of its own.
    let pointer_link_target = |entry: &super::raw::RawNpmPackage| -> Option<String> {
        if !entry.link {
            return None;
        }
        let target = entry.resolved.as_deref()?;
        if !target.split('/').any(|segment| segment == "node_modules") {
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
    graph.link_slots = raw
        .packages
        .iter()
        .filter(|(_, entry)| entry.link && pointer_link_target(entry).is_none())
        .filter_map(|(install_path, entry)| Some((install_path.clone(), entry.resolved.clone()?)))
        .collect();

    // Map each install_path to the locked dep_path it resolves to. We need
    // this for the nested-resolution walk, including local/workspace links
    // whose dep_path isn't just `name@version`.
    let mut install_path_info: BTreeMap<String, InstallPathInfo> = BTreeMap::new();

    // A copy shipped inside a tarball is one placement of a package the
    // tree may also hold as itself; the package is that one, with its own
    // `resolved` and edges, so bundled copies come last to the
    // first-occurrence-wins passes below.
    let in_tree_first = || {
        let (bundled, in_tree): (Vec<_>, Vec<_>) =
            raw.packages.iter().partition(|(_, entry)| entry.in_bundle);
        in_tree.into_iter().chain(bundled)
    };
    for (install_path, entry) in in_tree_first() {
        if install_path.is_empty() {
            continue; // root project, handled separately
        }
        if link_targets.contains(install_path) {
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
            let version = entry.version.clone().ok_or_else(|| {
                Error::parse(path, format!("package '{install_name}' has no version"))
            })?;
            let local_source = entry.resolved.as_deref().and_then(|r| {
                crate::npm::source::local_git_source_from_resolved(r)
                    .or_else(|| crate::npm::source::local_file_source_from_resolved(r))
                    .or_else(|| {
                        remote_tarball_specs.contains(r).then(|| {
                            LocalSource::RemoteTarball(crate::RemoteTarballSource {
                                url: r.to_string(),
                                integrity: entry.integrity.clone().unwrap_or_default(),
                                git_hosted: false,
                            })
                        })
                    })
            });
            let dep_path = local_source.as_ref().map_or_else(
                || format!("{install_name}@{version}"),
                |l| l.dep_path(&install_name),
            );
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
                in_bundle: package_entry.in_bundle,
                deprecated: package_entry.deprecated.clone(),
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

    let mut resolved_by_dep_path: BTreeMap<String, (ResolvedDepMap, ResolvedDepMap)> =
        BTreeMap::new();
    for (install_path, entry) in in_tree_first() {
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
            if resolved.contains_key(peer_name) {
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
    attach_bundles(path, &raw, &install_path_info, &mut graph)?;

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
    let root_workspaces = raw
        .packages
        .get("")
        .and_then(|root| root.workspaces.as_ref())
        .and_then(|declared| {
            <aube_manifest::Workspaces as serde::Deserialize>::deserialize(declared).ok()
        });
    let member_patterns: Vec<String> = root_workspaces
        .as_ref()
        .or(manifest.workspaces.as_ref())
        .map(|w| w.patterns().to_vec())
        .unwrap_or_default();
    let is_member = |target: &str| {
        !member_patterns.is_empty()
            && aube_workspace::matches_member_patterns(target, &member_patterns)
    };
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
    // member is an ordinary dependency. npm records a member's name in its
    // entry only where it is not the directory's.
    let links_a_member = |dep_name: &str| {
        raw.packages
            .get(&format!("node_modules/{dep_name}"))
            .filter(|entry| entry.link)
            .and_then(|entry| entry.resolved.as_deref())
            .filter(|target| !target.is_empty() && is_member(target))
            .is_some_and(|target| {
                let name = raw
                    .packages
                    .get(target)
                    .and_then(|entry| entry.name.as_deref());
                name.unwrap_or_else(|| target.rsplit('/').next().unwrap_or(target)) == dep_name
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
    for (dep_name, specifier) in required_peers_not_declared(&root) {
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
    // member's link back to the root itself, which npm records with an empty
    // target.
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
            target.is_empty()
                || if is_member(target) {
                    !links_a_member(rest)
                } else {
                    file_targets.contains(target)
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
    // A legacy lockfile records no declarations: the root entry lifted from
    // it is the manifest itself.
    if !lifted && raw.packages.contains_key("") {
        graph
            .recorded_declarations
            .insert(".".to_string(), recorded_declarations(&root));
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
    // before that field was emitted. Without patterns, every target but an
    // outside `file:` one is kept: members may be declared outside
    // package.json (a `pnpm-workspace.yaml` project converted to npm format),
    // and dropping a real member breaks its install.
    for target in &link_targets {
        if target.is_empty() {
            continue;
        }
        let inside = inside_project(target);
        let file_target = file_targets.contains(target);
        let importer = if member_patterns.is_empty() {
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
                required_peers_not_declared(package_entry)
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
        if !lifted {
            graph
                .recorded_declarations
                .insert(target.clone(), recorded_declarations(package_entry));
        }
    }
    Ok(graph)
}

/// The dependencies `entry` declares, by section: npm writes each one an
/// importer's `package.json` declares, as npm reads it.
fn recorded_declarations(entry: &RawNpmPackage) -> BTreeMap<(DepType, String), String> {
    [
        (DepType::Production, &entry.dependencies),
        (DepType::Dev, &entry.dev_dependencies),
        (DepType::Optional, &entry.optional_dependencies),
    ]
    .into_iter()
    .flat_map(|(section, declared)| {
        declared
            .iter()
            .map(move |(name, spec)| ((section, name.clone()), spec.clone()))
    })
    .collect()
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
            if !spec.starts_with("file:") {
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
fn inside_project(path: &str) -> bool {
    !path.starts_with("../") && path != ".." && !Path::new(path).is_absolute()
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
/// is never auto-installed, so it stays out.
fn required_peers_not_declared(
    entry: &RawNpmPackage,
) -> impl Iterator<Item = (&String, &String)> + '_ {
    entry.peer_dependencies.iter().filter(|(name, _)| {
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

    lift_legacy_tree(&legacy.dependencies, "node_modules", &mut packages);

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
        for dep_name in pkg.dependencies.keys() {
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

/// Recursively flatten one level of the legacy `dependencies` tree at
/// install-path `prefix` (`node_modules` for the top level), pushing one
/// `RawNpmPackage` per entry and recursing into nested `dependencies`
/// one `node_modules` level deeper.
fn lift_legacy_tree(
    deps: &BTreeMap<String, RawNpmLegacyDep>,
    prefix: &str,
    out: &mut BTreeMap<String, RawNpmPackage>,
) {
    for (name, dep) in deps {
        let install_path = format!("{prefix}/{name}");
        // Edges come from `requires` (declared name → range), which the
        // reader uses to seed forward-refs and preserve declared ranges;
        // the second pass resolves the actual target via the nested-tree
        // walk. Pre-npm-5 shrinkwraps omit `requires` entirely and
        // express edges ONLY through nesting, so a nested child IS a
        // declared dependency of its parent — fold those names in (a `*`
        // range stands in for the unrecorded specifier; the resolved
        // target still comes from the nested-tree walk). A hoisted-to-root
        // transitive of a no-`requires` shrinkwrap has no edge anywhere in
        // the file and stays unrecoverable — a flat-layout limitation
        // documented in the PR.
        let mut dependencies = dep.requires.clone();
        for child_name in dep.dependencies.keys() {
            dependencies
                .entry(child_name.clone())
                .or_insert_with(|| "*".to_string());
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
            .filter(|(_, child)| child.bundled)
            .map(|(child_name, _)| child_name.clone())
            .collect();
        out.insert(
            install_path.clone(),
            RawNpmPackage {
                version: dep.version.clone(),
                resolved: dep.resolved.clone(),
                integrity: dep.integrity.clone(),
                dependencies,
                in_bundle: dep.bundled,
                bundle_dependencies,
                ..Default::default()
            },
        );
        if !dep.dependencies.is_empty() {
            let child_prefix = format!("{install_path}/node_modules");
            lift_legacy_tree(&dep.dependencies, &child_prefix, out);
        }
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
/// ([`LockedPackage::bundled_packages`]). The entries are kept whole, so only
/// a lockfile that has some is read a second time, as plain JSON.
fn attach_bundles(
    path: &Path,
    raw: &RawNpmLockfile,
    install_path_info: &BTreeMap<String, InstallPathInfo>,
    graph: &mut LockfileGraph,
) -> Result<(), Error> {
    if !raw.packages.values().any(|entry| entry.in_bundle) || raw.lockfile_version.unwrap_or(1) < 2
    {
        return Ok(());
    }
    let doc: serde_json::Value = crate::parse_json(path, crate::read_lockfile(path)?)?;
    let Some(packages) = doc.get("packages").and_then(serde_json::Value::as_object) else {
        return Ok(());
    };
    let packages: serde_json::Map<String, serde_json::Value> = packages
        .iter()
        .map(|(key, entry)| (canonical_install_path(key).to_string(), entry.clone()))
        .collect();
    for (bundler, records) in super::bundle::from_lockfile(&packages) {
        if let Some(info) = install_path_info.get(&bundler)
            && let Some(pkg) = graph.packages.get_mut(&info.dep_path)
            && pkg.bundled_packages.is_empty()
        {
            pkg.bundled_packages = records;
        }
    }
    Ok(())
}

/// Rewrite every `packages` key and every `link.resolved` target to its
/// canonical project-relative form (see [`canonical_install_path`]) so
/// `--prefix`-written lockfiles read identically to in-directory ones.
/// A no-op for the common case where npm wrote project-relative paths.
fn normalize_install_path_prefixes(raw: &mut super::raw::RawNpmLockfile) {
    let needs_rewrite = raw
        .packages
        .keys()
        .any(|k| canonical_install_path(k) != k.as_str())
        || raw.packages.values().any(|p| {
            p.resolved
                .as_deref()
                .is_some_and(|r| canonical_install_path(r) != r)
        });
    if !needs_rewrite {
        return;
    }

    let old = std::mem::take(&mut raw.packages);
    for (key, mut pkg) in old {
        // Only `link.resolved` is an install-path target that must be
        // canonicalized to match the rewritten keys. A non-link
        // `resolved` is a tarball URL and must be left verbatim.
        if pkg.link
            && let Some(resolved) = pkg.resolved.as_deref()
        {
            let canonical = canonical_install_path(resolved);
            if canonical != resolved {
                pkg.resolved = Some(canonical.to_string());
            }
        }
        let canonical_key = canonical_install_path(&key).to_string();
        // First write wins, mirroring the rest of the reader's
        // dedupe-by-canonical-path behavior.
        raw.packages.entry(canonical_key).or_insert(pkg);
    }
}
