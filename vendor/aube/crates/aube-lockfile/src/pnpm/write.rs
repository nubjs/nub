use super::dep_path::{
    dep_path_tail, mark_patched_peers, parse_dep_path, peerless_dep_path, remove_suffix,
    rewrite_peer_suffix, version_to_dep_path, with_patch_hash,
};
use super::format::to_pnpm_yaml;
use super::project_fields::{DEPENDENCIES_META, LINK_DIRECTORY, PUBLISH_DIRECTORY};
use crate::patch_groups::PatchResolveError;
use crate::place::Frame;
use crate::{
    BundledDeclaration, DepType, Error, LocalSource, LockedPackage, LockfileGraph,
    LockfileSettings, link_from_importer,
};
use aube_manifest::PackageJson;
use aube_util::overrides::OverrideMap;
use serde::Serialize;
use serde::ser::{SerializeMap, Serializer};
use std::collections::BTreeMap;
use std::path::Path;

/// Serialized form of one `patchedDependencies:` entry. pnpm 9 and 10 write
/// a `{ hash, path }` mapping (`is-odd@3.0.1:\n  hash: dcac…\n  path:
/// patches/is-odd@3.0.1.patch`) and a frozen install compares the whole
/// object against the resolved manifest/workspace declaration — a bare
/// hash scalar or a hash-only object is rejected with
/// `ERR_PNPM_LOCKFILE_CONFIG_MISMATCH`. So we emit the full object
/// whenever we know the path, except where the project's pnpm writes the bare
/// hash ([`patches_record_path`](aube_util::EngineContext::patches_record_path)).
/// `HashOnly` is the degenerate fallback for
/// a graph parsed from a pnpm lockfile (which discards the path) and
/// re-emitted without re-resolving the patch from disk; a real install
/// always resolves the path first via `record_patches_on_graph`, so the
/// `{ hash, path }` form is what ships. A bare path is a hash-less
/// selector (a bun.lock conversion that never computed the sha256).
#[derive(Debug, Serialize)]
#[serde(untagged)]
enum WritablePatchedDependency {
    HashAndPath { hash: String, path: String },
    HashOnly { hash: String },
    Bare(String),
}

/// The version of a catalog entry is the one the project that uses it has, and
/// pnpm refuses a lockfile where the two differ. With a registry in the key, pnpm 11
/// leaves it out here and takes either spelling, and pnpm 12 wants it. A path has no
/// version: it starts at the project, so the entry repeats its own specifier.
fn version_in_catalog(pkg: &LockedPackage) -> Option<String> {
    match &pkg.local_source {
        None if aube_util::engine_context().pnpm_reaches((12, 0, 0)) => {
            Some(pkg.version_in_key().into_owned())
        }
        None => Some(pkg.version.clone()),
        Some(remote @ (LocalSource::Git(_) | LocalSource::RemoteTarball(_))) => {
            Some(remote.pnpm_specifier())
        }
        Some(_) => None,
    }
}

/// The name `packages:` and `snapshots:` key `pkg` by: its own, where the format
/// spells an alias on the edge.
fn key_name(pkg: &LockedPackage, native_pnpm_aliases: bool) -> &str {
    let own = pkg.alias_of.as_deref().filter(|_| native_pnpm_aliases);
    own.unwrap_or(&pkg.name)
}

/// Write a LockfileGraph as pnpm-lock.yaml v9 format.
pub fn write(path: &Path, graph: &LockfileGraph, manifest: &PackageJson) -> Result<(), Error> {
    let text = render(path, graph, manifest)?;
    // Atomic via tempfile + persist. Crash, Ctrl+C, or AV
    // quarantine during the write used to leave the user with a
    // truncated pnpm-lock.yaml on disk, next install failed to
    // parse and the user thought their lockfile was gone. See
    // atomic_write_lockfile for full rationale.
    crate::atomic_write_lockfile(path, text.as_bytes(), crate::LockfileKind::Pnpm)
}

/// Whether `path` is pnpm's lockfile, and not one of Nub's own in the same format.
fn is_pnpms(path: &Path) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.starts_with("pnpm-lock.") && name.ends_with(".yaml"))
}

/// The text [`write`] puts in the file.
pub(crate) fn render(
    path: &Path,
    graph: &LockfileGraph,
    manifest: &PackageJson,
) -> Result<String, Error> {
    let Built { lockfile, .. } = build(path, graph, manifest)?;
    let writer = aube_util::engine_context().pnpm_yaml_writer;
    let mut yaml =
        to_pnpm_yaml(&lockfile, writer).map_err(|e| Error::parse(path, e.to_string()))?;
    // The env document (pnpm 11+'s package-manager pin) belongs to the
    // package-manager sync, not to this writer: carry the one on disk
    // across, as pnpm's `save_value_to_path` does. Nub's own lockfile has none, so
    // one that was renamed from pnpm's loses it here.
    if is_pnpms(path)
        && let Some(env) = super::env::preserved_env_document(path)
    {
        yaml = super::env::compose_with_env_document(&env, &yaml);
    }
    Ok(yaml)
}

/// Project a `LockfileGraph` onto pnpm's v9 lockfile schema without
/// serializing it. Split out of [`write`] so the pnpmfile hook view
/// ([`super::hook_view`]) hands hooks the exact same projection the
/// writer puts on disk — dep-path translation, patch-hash suffixes,
/// alias recovery and all — instead of a second, drifting one.
/// `path` decides `pnpm-lock.yaml`-only behavior (native alias
/// encoding) and roots the workspace-member manifest reads.
/// [`build`]'s output: the projection, plus the key correspondence a
/// pnpmfile hook round-trip needs.
pub(super) struct Built {
    pub lockfile: WritablePnpmLockfile,
    /// `snapshots:` key -> the graph `dep_path` it was derived from.
    ///
    /// The two spellings diverge for anything that is not a plain
    /// registry dep: pnpm keys on the resolved specifier
    /// (`is-obj@https://codeload…/tar.gz/<sha>`) while the graph keys on
    /// an FS-safe hashed dep_path (`is-obj@url+f5ca9b17a622e185`). A
    /// hook is handed the pnpm spelling, so an edit it makes to
    /// `packages[<pnpm key>]` cannot be applied back to the graph
    /// without this map. Derived in the snapshot loop below, where both
    /// spellings are in hand, rather than re-computed by a second copy
    /// of the key rules that could drift from it.
    pub snapshot_keys: BTreeMap<String, String>,
}

pub(super) fn build(
    path: &Path,
    graph: &LockfileGraph,
    manifest: &PackageJson,
) -> Result<Built, Error> {
    // `pnpm-lock.<branch>.yaml` under `gitBranchLockfile`.
    let native_pnpm_aliases = is_pnpms(path);
    let plain = match graph.names_registries() {
        true => None,
        false => graph.without_registries(),
    };
    let (graph, plain_keys) = match &plain {
        Some((plain, keys)) => (plain, Some(keys)),
        None => (graph, None),
    };
    let engines_verbatim = aube_util::engine_context().pnpm_engines_verbatim;
    let records_empty_bundled = aube_util::engine_context().pnpm_records_empty_bundled_dependencies;
    let dependencies_first = aube_util::engine_context().pnpm_puts_dependencies_first;
    // pnpm never records workspace members in `packages:`/`snapshots:`;
    // the consuming importer carries `version: link:<dir relative to
    // that importer>` with the manifest's `workspace:` specifier
    // preserved. The resolver's workspace-link path records such deps
    // with a registry-style `name@version` dep_path and no package
    // entry, so recover each member's directory from the sibling
    // importers' manifests (read best-effort from disk, same pattern
    // as the bun writer). Key: `name@version` → importer path.
    let project_dir = path.parent().unwrap_or_else(|| Path::new("."));
    // Every path but a project's `link:` starts where the file is.
    let frame = Frame::writing(path);
    let path_in_file = |path: &str| match &frame {
        Some(frame) => frame.path(path),
        None => path.to_string(),
    };
    let source_in_file = |local: &LocalSource| {
        let source = local.pnpm_specifier();
        let moved = frame.as_ref().and_then(|it| it.source(&source));
        moved.unwrap_or(source)
    };
    let mut workspace_member_dirs: BTreeMap<String, String> = BTreeMap::new();
    let mut member_manifests: BTreeMap<&str, PackageJson> = BTreeMap::new();
    // `workspace:` reaches the root too.
    if let Some(name) = &manifest.name {
        let version = manifest.version.as_deref().unwrap_or("0.0.0");
        workspace_member_dirs.insert(format!("{name}@{version}"), ".".to_string());
    }
    for importer_path in graph.importers.keys() {
        if importer_path == "." {
            continue;
        }
        let pj_path = project_dir.join(importer_path).join("package.json");
        let pj = PackageJson::from_path(&pj_path).unwrap_or_default();
        member_manifests.insert(importer_path.as_str(), pj.clone());
        // A versionless member resolves to a dep_path of `name@0.0.0`
        // (the resolver defaults a missing `version` to "0.0.0" in
        // install::workspace) — mirror that default here so the
        // `name@version` lookup matches and the importer edge serializes
        // as `link:<dir>` rather than the bare `0.0.0` version, which
        // pnpm rejects under `--frozen-lockfile` (no `foo@0.0.0` entry).
        if let Some(name) = pj.name {
            let version = pj.version.as_deref().unwrap_or("0.0.0");
            workspace_member_dirs.insert(format!("{name}@{version}"), importer_path.clone());
        }
    }
    // pnpm 10 stamps every patched package's dep path with a
    // `(patch_hash=<sha256-hex>)` suffix — on the importer's resolved
    // version, on the `snapshots:` key, and on dependents' dependency
    // tails — while the `packages:` key stays the clean `name@version`.
    // Resolve which versions are patched once, up front.
    let hashes = crate::patch_groups::patch_hashes(graph).map_err(|e| match e {
        PatchResolveError::InvalidRange(e) => Error::PatchNonSemverRange(e.message()),
        PatchResolveError::Conflict(c) => Error::PatchKeyConflict {
            message: c.message(),
            hint: c.hint(),
        },
    })?;
    // A peer suffix names an aliased package by its own name, and in a file from
    // before that by the installed one, which can be another package's own.
    let own_names: std::collections::BTreeSet<String> = match hashes.is_empty() {
        true => Default::default(),
        false => {
            let packages = graph.packages.values();
            packages
                .filter(|pkg| pkg.local_source.is_none())
                .map(|pkg| version_to_dep_path(pkg.registry_name(), &pkg.version))
                .collect()
        }
    };
    let mut patched_peers: BTreeMap<String, &str> = BTreeMap::new();
    let mut patched_without_peers = std::collections::BTreeSet::new();
    for (dep_path, hash) in &hashes {
        let pkg = &graph.packages[*dep_path];
        for name in [pkg.registry_name(), &pkg.name] {
            let key = version_to_dep_path(name, dep_path_tail(dep_path, &pkg.name));
            let version = remove_suffix(&key);
            if name != pkg.registry_name() && own_names.contains(version) {
                continue;
            }
            patched_peers.insert(version.to_string(), hash);
            if !key.contains('(') {
                patched_without_peers.insert(key);
            }
        }
    }
    // The graph's dep paths hold no hash: the reader takes them all out.
    let patch_of_peer = |dep_path: &str| -> Option<&str> {
        let version = remove_suffix(dep_path);
        // A package with peers, spelled without them, is a peer that a cycle
        // cut short. pnpm writes no hash there.
        let cut_short = version == dep_path && !patched_without_peers.contains(dep_path);
        patched_peers.get(version).copied().filter(|_| !cut_short)
    };
    let decorate_patch_hash = |value: &str, pkg: Option<&crate::LockedPackage>| -> String {
        let hash = pkg.and_then(|pkg| hashes.get(pkg.dep_path.as_str()));
        with_patch_hash(value, hash.copied())
    };
    // Reads the suffix as the graph spells it, so it comes before
    // `peer_suffix_to_spec`. Peers under `dedupePeers` carry no hash.
    let mark_peers = |value: &str| -> String {
        if patched_peers.is_empty() || graph.settings.dedupe_peers {
            value.to_string()
        } else {
            mark_patched_peers(value, &patch_of_peer)
        }
    };
    // A peer suffix names a package from outside the registry by its own name and
    // the hash that keys it in the graph (`request@url+<hash>`), where pnpm writes
    // the source: `request@https://codeload.…/tar.gz/<sha>`. A file from before the
    // own name was used has the installed one there. The reader's
    // `spec_peer_to_hashed` is the inverse.
    let peer_specs: BTreeMap<String, String> = graph
        .packages
        .iter()
        .filter_map(|(key, pkg)| {
            let local = pkg.local_source.as_ref().filter(|local| {
                matches!(
                    local,
                    LocalSource::Git(_)
                        | LocalSource::RemoteTarball(_)
                        | LocalSource::Directory(_)
                        | LocalSource::Tarball(_)
                )
            })?;
            let own = pkg.registry_name();
            let hash = dep_path_tail(key.split('(').next()?, &pkg.name);
            let spec = format!("{own}@{}", source_in_file(local));
            Some([own, &pkg.name].map(|name| (format!("{name}@{hash}"), spec.clone())))
        })
        .flatten()
        .collect();
    let peer_suffix_to_spec = |head: &str| peer_specs.get(head).cloned();
    // A package's key carries its peers, and pnpm spells them after the specifier:
    // `file:vendor/a(react@18.2.0)`. `link:` has none.
    let local_spelling = |local: &LocalSource, key: &str| match local {
        LocalSource::Directory(_)
        | LocalSource::Tarball(_)
        | LocalSource::Git(_)
        | LocalSource::RemoteTarball(_) => {
            let peers = key.find('(').map_or("", |i| &key[i..]);
            format!(
                "{}{}",
                source_in_file(local),
                rewrite_peer_suffix(peers, &peer_suffix_to_spec)
            )
        }
        _ => source_in_file(local),
    };
    // An edge to a package keyed by a name the edge doesn't have says which:
    // `db: '@acme/database@file:packages/database'`.
    let named_ref = |pkg: &LockedPackage, spelling: String| {
        let name = key_name(pkg, native_pnpm_aliases);
        if name == pkg.name {
            spelling
        } else {
            format!("{name}@{spelling}")
        }
    };
    let mut importers = BTreeMap::new();
    let mut catalog_versions = BTreeMap::new();
    let exclude_links = graph.settings.exclude_links_from_lockfile;
    for (importer_path, deps) in &graph.importers {
        let field = |name: &str| {
            let fields = graph.workspace_extra_fields.get(importer_path)?;
            fields.get(name).cloned()
        };
        let mut importer = WritableImporter {
            dependencies_first,
            dependencies_meta: field(DEPENDENCIES_META),
            link_directory: field(LINK_DIRECTORY),
            publish_directory: field(PUBLISH_DIRECTORY),
            ..Default::default()
        };
        // pnpm records a project's link to itself as a bare `link:`.
        let link_to = |dir: &str| match link_from_importer(importer_path, dir).as_str() {
            "." => "link:".to_string(),
            path => format!("link:{path}"),
        };

        for dep in deps {
            // Workspace-linked deps carry no package entry — match
            // them by `name@version` against the sibling importers.
            let workspace_link_dir = (!graph.packages.contains_key(&dep.dep_path))
                .then(|| workspace_member_dirs.get(&dep.dep_path))
                .flatten();
            // npm symlinks every workspace member into the root
            // `node_modules/` and the npm reader surfaces those links as
            // direct deps of the `.` importer so the linker recreates the
            // symlinks. But pnpm never records a workspace member as a
            // `link:` dependency of the root unless the root manifest
            // actually declares it — members are importers, not deps of
            // the root. Emitting the phantom `link:` deps makes the root
            // importer's specifiers diverge from the root package.json,
            // so pnpm's frozen check rejects the converted lockfile with
            // ERR_PNPM_OUTDATED_LOCKFILE. A member shows up two ways: as
            // a `workspace_link_dir` match (no package entry) or, on the
            // npm-reader path, as a `LocalSource::Link` package whose
            // target directory is itself a sibling importer. Drop either
            // form on the root unless the root manifest declares it, as a
            // peer only where the install adds those.
            let links_to_sibling_importer = graph
                .packages
                .get(&dep.dep_path)
                .and_then(|p| p.local_source.as_ref())
                .and_then(|src| match src {
                    LocalSource::Link(target) => target.to_str(),
                    _ => None,
                })
                .is_some_and(|target| graph.importers.contains_key(target));
            if importer_path == "."
                && (workspace_link_dir.is_some() || links_to_sibling_importer)
                && manifest.direct_dependency_range(&dep.name).is_none()
                && !(graph.settings.auto_install_peers
                    && manifest.peer_dependencies.contains_key(&dep.name))
            {
                continue;
            }
            // Specifier sources, in priority order:
            //   1. The specifier recorded on the DirectDep. Hoisted
            //      auto-installed peers also use this path.
            //   2. The importer's own manifest, for a graph read from a
            //      lockfile that records no specifiers (yarn 2+, bun).
            //   3. Fall back to `*` as a last resort.
            let importer_manifest = match importer_path.as_str() {
                "." => Some(manifest),
                member => member_manifests.get(member),
            };
            let manifest_specifier = importer_manifest
                .and_then(|pj| match dep.dep_type {
                    DepType::Production => pj.dependencies.get(&dep.name),
                    DepType::Dev => pj.dev_dependencies.get(&dep.name),
                    DepType::Optional => pj.optional_dependencies.get(&dep.name),
                })
                .map(|s| s.as_str());
            let specifier = dep
                .specifier
                .as_deref()
                .or(manifest_specifier)
                .unwrap_or("*");
            if let Some(catalog) = specifier.strip_prefix("catalog:") {
                let catalog = if catalog.is_empty() {
                    "default"
                } else {
                    catalog
                };
                let version = graph
                    .packages
                    .get(&dep.dep_path)
                    .and_then(version_in_catalog);
                catalog_versions.insert((catalog, dep.name.as_str()), version);
            }
            if exclude_links
                && !super::excluded_links::is_recorded(&graph.catalogs, &dep.name, specifier)
                && (workspace_link_dir.is_some()
                    || matches!(
                        graph
                            .packages
                            .get(&dep.dep_path)
                            .and_then(|p| p.local_source.as_ref()),
                        Some(LocalSource::Link(_))
                    ))
            {
                continue;
            }

            // Local deps render with the canonical `file:<path>` /
            // `link:<path>` specifier, not the FS-safe encoded form
            // that lives in `dep_path`.
            let dep_path = mark_peers(&dep.dep_path);
            let mut version = if let Some(pkg) = graph.packages.get(&dep.dep_path)
                && let Some(local) = &pkg.local_source
            {
                // `link:` paths are stored project-root-relative on
                // the graph (the parser rebases them); pnpm renders
                // them relative to the consuming importer
                // (`link:../core` from `packages/app`). `file:` paths
                // stay root-relative — that's pnpm's own shape.
                match local {
                    LocalSource::Link(_) => link_to(&local.pnpm_path()),
                    _ => named_ref(pkg, local_spelling(local, &dep_path)),
                }
            } else if let Some(member_dir) = workspace_link_dir {
                link_to(member_dir)
            } else {
                // Registry dep: the tail may carry a `(git/tarball@hash)`
                // peer suffix that must render as the resolved spec.
                let tail = dep_path_tail(&dep_path, &dep.name);
                let spelling = rewrite_peer_suffix(tail, &peer_suffix_to_spec);
                match graph.packages.get(&dep.dep_path) {
                    Some(pkg) => named_ref(pkg, spelling),
                    None => spelling,
                }
            };
            let target = graph
                .packages
                .get(&dep.dep_path)
                .or_else(|| graph.packages.get(&peerless_dep_path(&dep.name, &version)));
            version = decorate_patch_hash(&version, target);

            let spec = WritableDepSpec {
                specifier: specifier.to_string(),
                version,
            };

            // pnpm has a project's optional peer among its `dependencies`.
            let is_peer =
                importer_manifest.is_some_and(|m| m.own_optional_peer(&dep.name).is_some());
            match dep.dep_type {
                DepType::Optional if is_peer => {
                    importer
                        .dependencies
                        .get_or_insert_with(BTreeMap::new)
                        .insert(dep.name.clone(), spec);
                }
                DepType::Production => {
                    importer
                        .dependencies
                        .get_or_insert_with(BTreeMap::new)
                        .insert(dep.name.clone(), spec);
                }
                DepType::Dev => {
                    importer
                        .dev_dependencies
                        .get_or_insert_with(BTreeMap::new)
                        .insert(dep.name.clone(), spec);
                }
                DepType::Optional => {
                    importer
                        .optional_dependencies
                        .get_or_insert_with(BTreeMap::new)
                        .insert(dep.name.clone(), spec);
                }
            }
        }

        // Runtime pins render as synthetic deps of the importer whose
        // manifest declares them (pnpm 10.14+ shape):
        // `node: {specifier: runtime:^24.4.0, version: runtime:24.4.1}`.
        for (name, pin) in graph.runtimes.get(importer_path).into_iter().flatten() {
            let spec = WritableDepSpec {
                specifier: format!("runtime:{}", pin.specifier),
                version: format!("runtime:{}", pin.version),
            };
            let slot = if pin.dev {
                importer.dev_dependencies.get_or_insert_with(BTreeMap::new)
            } else {
                importer.dependencies.get_or_insert_with(BTreeMap::new)
            };
            slot.insert(name.clone(), spec);
        }

        if let Some(skipped) = graph.skipped_optional_dependencies.get(importer_path)
            && !skipped.is_empty()
        {
            let mut map: BTreeMap<String, WritableDepSpec> = BTreeMap::new();
            for (name, specifier) in skipped {
                map.insert(
                    name.clone(),
                    WritableDepSpec {
                        specifier: specifier.clone(),
                        // No installed version on this platform — use a
                        // sentinel that's still parseable as a dep_path
                        // tail by `parse_dep_path` if older code happens
                        // to walk it.
                        version: "0.0.0".to_string(),
                    },
                );
            }
            importer.skipped_optional_dependencies = Some(map);
        }

        importers.insert(path_in_file(importer_path), importer);
    }

    // pnpm v9 splits the lockfile into two sections:
    //   `packages:` — keyed by the canonical `name@version` (no peer suffix),
    //                 holds the integrity hash and declared peer deps. The
    //                 same package-version with two different peer contexts
    //                 dedupes to a single entry here.
    //   `snapshots:` — keyed by the full contextualized dep_path including
    //                  any `(peer@ver)` suffix, holds the resolved
    //                  `dependencies:` map that the linker walks.
    //
    // We dedupe the packages map via BTreeMap::insert so repeated canonical
    // keys (one per peer context) collapse cleanly, and we take the last
    // writer's integrity/peer decls — they should all agree because they
    // come from the same canonical package.
    let context = aube_util::engine_context();
    let mut packages = BTreeMap::new();
    for pkg in graph.packages.values() {
        // Local deps use the canonical specifier in their key (e.g.
        // `foo@file:./vendor/foo`) so pnpm can read the lockfile.
        // `link:` deps are omitted from the packages section entirely,
        // matching pnpm. `exec:` has no pnpm resolution analogue, so
        // keep it out too instead of writing a package key with no
        // resolution block.
        // Non-registry transitive entries (github overrides, remote
        // tarballs fetched by URL) keep the URL in their dep-path key
        // and carry the real semver on `pkg.version`. `tarball_url`
        // carries the URL through the graph — when the dep-path's
        // version segment is that same URL, the entry was parsed from
        // a URL-keyed pnpm snapshot and needs to round-trip under the
        // same URL key. Paired with the parser's `version_is_http_url
        // && tarball_url.is_some()` gate.
        let url_keyed = pkg
            .tarball_url
            .as_ref()
            .is_some_and(|url| parse_dep_path(&pkg.dep_path).is_some_and(|(_, v)| v == *url));
        let canonical = match pkg.local_source.as_ref() {
            Some(LocalSource::Link(_)) | Some(LocalSource::Exec(_)) => continue,
            Some(local) => {
                let name = key_name(pkg, native_pnpm_aliases);
                format!("{name}@{}", source_in_file(local))
            }
            None => {
                if native_pnpm_aliases && let Some(real_name) = pkg.alias_of.as_deref() {
                    version_to_dep_path(real_name, &pkg.version_in_key())
                } else if url_keyed {
                    // Strip any peer suffix; the packages section keys the
                    // canonical form (no peer contexts), the snapshots
                    // section keys the full dep_path.
                    let (name, version) = parse_dep_path(&pkg.dep_path)
                        .unwrap_or_else(|| (pkg.name.clone(), pkg.version.clone()));
                    format!("{name}@{version}")
                } else {
                    version_to_dep_path(&pkg.name, &pkg.version_in_key())
                }
            }
        };
        // pnpm records a `peerDependencies: { x: '*' }` entry for every
        // `peerDependenciesMeta` key a package declares without an explicit
        // range (the classic case is debug's optional `supports-color`,
        // shipped only under `peerDependenciesMeta`). `LockedPackage`'s
        // helper folds those `*` ranges in so the packages entry matches
        // pnpm byte-for-byte; doing it at write time keeps the optional
        // peer out of peer-context resolution (which would bind it to an
        // unrelated copy in the tree and grow spurious dep-path suffixes).
        let peer_deps = {
            let deps = pkg.peer_dependencies_with_meta_defaults();
            if deps.is_empty() { None } else { Some(deps) }
        };
        // Only `optional: true` peers are recorded. pnpm's resolver
        // drops a non-optional `peerDependenciesMeta` entry outright
        // (`peerDependenciesWithoutOwn` skips `peerMeta.optional !== true`),
        // so its lockfile type is `{ optional: true }` and every entry
        // carries the field. pnpm 12's reader models that as a required
        // `bool` and fails the whole file with ERR_PNPM_BROKEN_LOCKFILE
        // on an empty mapping, which is what emitting the non-optional
        // entries with the false flag skipped used to produce (real case:
        // vitest declaring `vite: { optional: false }`).
        let peer_meta: BTreeMap<String, WritablePeerDepMeta> = pkg
            .peer_dependencies_meta
            .iter()
            .filter(|(_, v)| v.optional)
            .map(|(k, _)| (k.clone(), WritablePeerDepMeta { optional: true }))
            .collect();
        let peer_meta = if peer_meta.is_empty() {
            None
        } else {
            Some(peer_meta)
        };
        // Always render the path through `LocalSource::pnpm_path` so the
        // lockfile uses forward slashes regardless of the host OS —
        // a lockfile written on Windows must resolve identically on
        // Unix and vice versa. `Path::display()` honors the host
        // separator, so it would leak `\` into the YAML.
        let is_jsr_registry_pkg = pkg.registry_name().starts_with("@jsr/");
        // The key of a package from a named registry says where to look, so any other
        // address is recorded, whatever it looks like.
        let is_told_by_its_key = pkg.named_registry().map(|alias| {
            let Some(address) = &pkg.tarball_url else {
                return true;
            };
            let bare = |url: &str| url.split_once("://").map(|it| it.1.replace("%2f", "/"));
            context.named_registries.get(alias).is_some_and(|registry| {
                let told = registry.address_of(pkg.registry_name(), &pkg.version);
                bare(address) == bare(&told)
            })
        });
        let preserve_tarball_url = graph.settings.lockfile_include_tarball_url
            || is_jsr_registry_pkg
            || is_told_by_its_key.map_or_else(
                || {
                    // A pnpm `namedRegistries` package resolved to a non-default host:
                    // the derivable `/-/…tgz` shape would reconstruct against the wrong
                    // (default) registry, so the URL must be persisted verbatim.
                    pkg.force_tarball_url
                        || pkg
                            .extra_meta
                            .get(crate::EXTRA_PRESERVE_TARBALL_URL)
                            .and_then(|v| v.as_bool())
                            .unwrap_or(false)
                        || pkg.tarball_url.as_deref().is_some_and(|url| {
                            let name = pkg.registry_name();
                            crate::registry_tarball_url_is_not_derivable(name, &pkg.version, url)
                        })
                },
                |is_told| !is_told,
            );
        debug_assert!(
            !is_jsr_registry_pkg || pkg.tarball_url.is_some(),
            "JSR packages must preserve dist.tarball for cold lockfile installs"
        );
        let resolution = match pkg.local_source.as_ref() {
            Some(local @ LocalSource::Directory(_)) => Some(WritableResolution {
                integrity: None,
                git_hosted: false,
                directory: Some(path_in_file(&local.pnpm_path())),
                tarball: None,
                commit: None,
                repo: None,
                type_: Some("directory".to_string()),
                path: None,
                variants: None,
            }),
            Some(local @ LocalSource::Tarball(_)) => Some(WritableResolution {
                integrity: pkg.integrity.clone(),
                git_hosted: false,
                directory: None,
                tarball: Some(source_in_file(local)),
                commit: None,
                repo: None,
                type_: None,
                path: None,
                variants: None,
            }),
            Some(LocalSource::Link(_)) | Some(LocalSource::Exec(_)) => None,
            Some(local @ LocalSource::Portal(_)) => Some(WritableResolution {
                integrity: None,
                git_hosted: false,
                directory: Some(path_in_file(&local.pnpm_path())),
                tarball: None,
                commit: None,
                repo: None,
                type_: Some("directory".to_string()),
                path: None,
                variants: None,
            }),
            Some(LocalSource::Git(g)) => Some(WritableResolution {
                integrity: g
                    .integrity
                    .clone()
                    .or_else(|| pkg.integrity.clone())
                    .filter(|_| g.is_hashed()),
                // Only an archive's marker: pnpm 12 can't read a lockfile that
                // has it on a clone.
                git_hosted: false,
                directory: None,
                tarball: None,
                commit: Some(g.resolved.clone()),
                repo: Some(pnpm_repo(&g.url)),
                type_: Some("git".to_string()),
                // pnpm v9 emits `path: /<sub>` (with leading `/`) on
                // the resolution block when a git dep was installed
                // with a `&path:/<sub>` selector. Keep the same shape
                // so byte-identical round-trips survive.
                path: g.subpath.as_ref().map(|s| format!("/{s}")),
                variants: None,
            }),
            Some(LocalSource::RemoteTarball(t)) => Some(WritableResolution {
                integrity: if t.integrity.is_empty() {
                    None
                } else {
                    Some(t.integrity.clone())
                },
                git_hosted: t.git_hosted || super::tarball_url_is_hosted_git(&t.url),
                directory: None,
                tarball: Some(t.url.clone()),
                commit: None,
                repo: None,
                type_: None,
                path: None,
                variants: None,
            }),
            None if url_keyed => {
                // URL-keyed transitive entries (github overrides, etc.)
                // typically carry no integrity — just the tarball URL
                // in `resolution:`. Gating on `pkg.integrity` would
                // silently drop the tarball on round-trip, and a
                // re-parse would then have no way to fetch the package.
                Some(WritableResolution {
                    integrity: pkg.integrity.clone(),
                    git_hosted: pkg.registry_git_hosted
                        || pkg
                            .tarball_url
                            .as_deref()
                            .is_some_and(super::tarball_url_is_hosted_git),
                    directory: None,
                    tarball: pkg.tarball_url.clone(),
                    commit: None,
                    repo: None,
                    type_: None,
                    path: None,
                    variants: None,
                })
            }
            None if pkg.integrity.is_some() || preserve_tarball_url => Some(WritableResolution {
                integrity: pkg.integrity.clone(),
                git_hosted: pkg.registry_git_hosted
                    || pkg
                        .tarball_url
                        .as_deref()
                        .is_some_and(super::tarball_url_is_hosted_git),
                directory: None,
                // Emit the full registry tarball URL when the setting
                // opts in. JSR packages are the exception: npm.jsr.io
                // uses opaque `dist.tarball` paths that cannot be
                // reconstructed from package name + version, so the
                // URL must be preserved for cold installs from the
                // lockfile.
                tarball: if preserve_tarball_url {
                    pkg.tarball_url.clone()
                } else {
                    None
                },
                commit: None,
                repo: None,
                type_: None,
                path: None,
                variants: None,
            }),
            None => None,
        };
        // Mirror pnpm (`shouldRecordVersion`): an entry whose key is a
        // source rather than a version records the package's own `version:`,
        // a directory excepted. Registry entries skip it, since the key
        // already carries the version. A lockfile an earlier release wrote
        // has git entries without one, and those stay as they are.
        let write_version = if url_keyed
            || matches!(
                pkg.local_source,
                Some(LocalSource::Git(_) | LocalSource::RemoteTarball(_) | LocalSource::Tarball(_))
            ) {
            pkg.recorded_version().map(str::to_string)
        } else {
            None
        };
        packages.insert(
            canonical,
            WritablePackageInfo {
                resolution,
                version: write_version,
                engines: pnpm_engines(&pkg.engines, engines_verbatim),
                cpu: pkg.cpu.declared().map(std::borrow::Cow::into_owned),
                os: pkg.os.declared().map(std::borrow::Cow::into_owned),
                libc: pkg.libc.declared().map(std::borrow::Cow::into_owned),
                deprecated: pkg
                    .extra_meta
                    .get("deprecated")
                    .and_then(|v| v.as_str())
                    .map(str::to_string),
                has_bin: !pkg.bin.is_empty(),
                peer_dependencies: peer_deps,
                peer_dependencies_meta: peer_meta,
                bundled_dependencies: match pkg.bundled_dependencies_declared {
                    BundledDeclaration::All => Some(serde_json::Value::Bool(true)),
                    BundledDeclaration::Empty => {
                        records_empty_bundled.then(|| serde_json::Value::Array(Vec::new()))
                    }
                    BundledDeclaration::Names => (!pkg.bundled_dependencies.is_empty())
                        .then(|| serde_json::json!(pkg.bundled_dependencies)),
                },
                alias_of: (!native_pnpm_aliases)
                    .then(|| pkg.alias_of.clone())
                    .flatten(),
            },
        );
    }

    // Runtime pin packages entries: `node@runtime:24.4.1` with a
    // `variations` resolution carrying one binary artifact per
    // platform (pnpm 10.14+ shape). The matching snapshot entry is
    // empty — runtimes have no dependencies.
    for (name, pin) in graph.runtimes.values().flatten() {
        let variants: Vec<WritableRuntimeVariant> = pin
            .variants
            .iter()
            .map(|v| WritableRuntimeVariant {
                resolution: WritableRuntimeBinaryResolution {
                    archive: v.archive.clone(),
                    bin: if v.bin_is_bare_string && v.bin.len() == 1 {
                        WritableRuntimeBin::Single(
                            v.bin
                                .values()
                                .next()
                                .expect("bin.len() == 1 checked above")
                                .clone(),
                        )
                    } else {
                        WritableRuntimeBin::Map(v.bin.clone())
                    },
                    integrity: if v.integrity.is_empty() {
                        None
                    } else {
                        Some(v.integrity.clone())
                    },
                    prefix: v.prefix.clone(),
                    type_: "binary",
                    url: v.url.clone(),
                },
                targets: v
                    .targets
                    .iter()
                    .map(|t| WritableRuntimeTarget {
                        cpu: t.cpu.clone(),
                        libc: t.libc.clone(),
                        os: t.os.clone(),
                    })
                    .collect(),
            })
            .collect();
        packages.insert(
            format!("{name}@runtime:{}", pin.version),
            WritablePackageInfo {
                resolution: Some(WritableResolution {
                    integrity: None,
                    git_hosted: false,
                    directory: None,
                    tarball: None,
                    commit: None,
                    repo: None,
                    type_: Some("variations".to_string()),
                    path: None,
                    variants: Some(variants),
                }),
                version: Some(pin.version.clone()),
                engines: None,
                cpu: None,
                os: None,
                libc: None,
                deprecated: None,
                has_bin: pin.has_bin,
                peer_dependencies: None,
                peer_dependencies_meta: None,
                bundled_dependencies: None,
                alias_of: None,
            },
        );
    }

    // Translate internal dep_path tails (`git+<hash>`, `url+<hash>`,
    // `file+<hash>`) to the specifier form pnpm expects in snapshot
    // dependency maps (`<url>#<sha>` for git, raw URL for tarball,
    // `file:<path>` for local). Registry deps keep their plain semver
    // values. The target package's `local_source` is authoritative:
    // the tail alone doesn't encode the URL.
    let rewrite_local_deps = |deps: BTreeMap<String, String>| -> BTreeMap<String, String> {
        deps.into_iter()
            .map(|(name, value)| {
                let dp = version_to_dep_path(&name, &value);
                // The reader keeps the URL on an edge to a git or tarball package.
                let target = graph
                    .packages
                    .get(&dp)
                    .or_else(|| graph.packages.get(&peerless_dep_path(&name, &value)))
                    .or_else(|| {
                        let key = crate::shared_local_dep_path(&name, &value)?;
                        graph.packages.get(&key)
                    });
                let value = mark_peers(&value);
                let spelling = match target.and_then(|target| target.local_source.as_ref()) {
                    // A `link:` path is relative to the lockfile directory on every
                    // parent, where pnpm links it from. It has no `packages:` entry.
                    Some(local) => local_spelling(local, &value),
                    // Registry dep whose value may carry a
                    // `(git/tarball@hash)` peer suffix — render the suffix
                    // as the resolved spec (`1.1.4(request@https://…)`).
                    None => rewrite_peer_suffix(&value, &peer_suffix_to_spec),
                };
                let rewritten = match target {
                    Some(target) => named_ref(target, spelling),
                    None => spelling,
                };
                let rewritten = decorate_patch_hash(&rewritten, target);
                (name, rewritten)
            })
            .collect()
    };
    let mut snapshots = BTreeMap::new();
    let mut snapshot_keys = BTreeMap::new();
    for (dep_path, pkg) in &graph.packages {
        // `link:` deps are omitted from snapshots (pnpm parity). `exec:`
        // is omitted for the same reason it is omitted from packages:
        // pnpm has no resolution shape for generated packages.
        // Other local deps use the canonical specifier key so pnpm's
        // parser lines them up with the packages entry above.
        let marked = mark_peers(dep_path);
        let mut key = match pkg.local_source.as_ref() {
            Some(LocalSource::Link(_)) | Some(LocalSource::Exec(_)) => continue,
            Some(local) => {
                let name = key_name(pkg, native_pnpm_aliases);
                format!("{name}@{}", local_spelling(local, &marked))
            }
            None => {
                // Registry snapshot key whose `(git/tarball@hash)` peer
                // suffix must render as the resolved spec to match pnpm
                // (`request-promise-core@1.1.4(request@https://…)`).
                let key = rewrite_peer_suffix(&marked, &peer_suffix_to_spec);
                let name = key_name(pkg, native_pnpm_aliases);
                if name == pkg.name {
                    key
                } else {
                    format!("{name}@{}", dep_path_tail(&key, &pkg.name))
                }
            }
        };
        key = decorate_patch_hash(&key, Some(pkg));
        // pnpm writes the version of every package whose key has a colon, also where only
        // a peer brings it.
        if pkg.local_source.is_none()
            && pkg.named_registry().is_none()
            && key.contains(':')
            && let Some(package) = packages.get_mut(remove_suffix(&key))
        {
            package.version = Some(pkg.version.clone());
        }
        let graph_key = plain_keys.and_then(|keys| keys.get(dep_path));
        snapshot_keys.insert(key.clone(), graph_key.unwrap_or(dep_path).clone());
        let pkg_deps = rewrite_local_deps(pkg.dependencies.clone());
        let pkg_opt_deps = rewrite_local_deps(pkg.optional_dependencies.clone());
        snapshots.insert(
            key,
            WritableSnapshot {
                dependencies: {
                    let mut deps = pkg_deps;
                    for name in pkg_opt_deps.keys() {
                        deps.remove(name);
                    }
                    if deps.is_empty() { None } else { Some(deps) }
                },
                optional_dependencies: if pkg_opt_deps.is_empty() {
                    None
                } else {
                    Some(pkg_opt_deps)
                },
                transitive_peer_dependencies: if pkg.transitive_peer_dependencies.is_empty() {
                    None
                } else {
                    Some(pkg.transitive_peer_dependencies.clone())
                },
                optional: if pkg.optional { Some(true) } else { None },
            },
        );
    }

    // Empty snapshot entries for runtime pins (`node@runtime:24.4.1: {}`),
    // matching pnpm's writer.
    for (name, pin) in graph.runtimes.values().flatten() {
        snapshots.insert(
            format!("{name}@runtime:{}", pin.version),
            WritableSnapshot {
                dependencies: None,
                optional_dependencies: None,
                transitive_peer_dependencies: None,
                optional: None,
            },
        );
    }

    let time = pruned_time_entries(graph, native_pnpm_aliases);

    let catalogs = if graph.catalogs.is_empty() {
        None
    } else {
        Some(
            graph
                .catalogs
                .iter()
                .map(|(name, entries)| {
                    let inner: BTreeMap<String, WritableCatalogEntry> = entries
                        .iter()
                        .map(|(pkg, e)| {
                            let version = match catalog_versions.get(&(name.as_str(), pkg.as_str()))
                            {
                                Some(version) => version.as_ref().unwrap_or(&e.specifier),
                                None => &e.version,
                            };
                            (
                                pkg.clone(),
                                WritableCatalogEntry {
                                    specifier: e.specifier.clone(),
                                    version: version.clone(),
                                },
                            )
                        })
                        .collect();
                    (name.clone(), inner)
                })
                .collect(),
        )
    };

    let resolution = graph.settings.resolution;
    let lockfile = WritablePnpmLockfile {
        lockfile_version: "9.0".to_string(),
        settings: WritableSettings {
            add_missing_peer_types: graph.settings.add_missing_peer_types,
            auto_dedupe: resolution.map(|s| s.auto_dedupe),
            dedupe_injected_deps: resolution.map(|s| s.dedupe_injected_deps),
            dedupe_peer_dependents: resolution.map(|s| s.dedupe_peer_dependents),
            link_workspace_packages: resolution
                .map(|s| super::raw::link_workspace_packages(s.plain_ranges)),
            auto_install_peers: graph.settings.auto_install_peers,
            exclude_links_from_lockfile: graph.settings.exclude_links_from_lockfile,
            inject_workspace_packages: graph.settings.inject_workspace_packages,
            dedupe_peers: graph.settings.dedupe_peers,
            peers_suffix_max_length: Some(graph.settings.peers_suffix_max_length)
                .filter(|max| *max != LockfileSettings::default().peers_suffix_max_length),
            lockfile_include_tarball_url: graph.settings.lockfile_include_tarball_url,
        },
        catalogs,
        // Skipped at serialization time when empty so the YAML stays
        // byte-identical to a no-overrides install.
        overrides: if graph.overrides.is_empty() {
            None
        } else {
            Some(graph.overrides.clone())
        },
        // Already `sha256-`-prefixed (or `None`) on the graph; emitted
        // verbatim. pnpm omits these when absent, and `skip_serializing_if`
        // mirrors that.
        package_extensions_checksum: graph.package_extensions_checksum.clone(),
        pnpmfile_checksum: graph.pnpmfile_checksum.clone(),
        ignored_optional_dependencies: if graph.ignored_optional_dependencies.is_empty() {
            None
        } else {
            Some(
                graph
                    .ignored_optional_dependencies
                    .iter()
                    .cloned()
                    .collect(),
            )
        },
        // pnpm 9 and 10 record each patch as a `{ hash, path }` object, and a
        // frozen install rejects any other shape (a bare hash scalar or a
        // hash-only object) with `ERR_PNPM_LOCKFILE_CONFIG_MISMATCH`. We
        // emit the full object whenever both are known — a real install
        // resolves the path via `record_patches_on_graph` before writing,
        // so this is the form that ships. A hash-only entry (a graph
        // parsed from a pnpm lockfile and re-emitted without re-resolving
        // the patch) keeps just the hash, and a hash-less selector
        // (bun.lock conversion) falls back to the path string. The
        // selector set is the union of the path and hash maps so neither
        // a path-only nor a hash-only graph drops its entries. Skipped
        // when empty to keep parity with no-patch installs.
        patched_dependencies: {
            let selectors: std::collections::BTreeSet<&String> = graph
                .patched_dependencies
                .keys()
                .chain(graph.patched_dependency_hashes.keys())
                .collect();
            let records_path = aube_util::engine_context().patches_record_path;
            if selectors.is_empty() {
                None
            } else {
                Some(
                    selectors
                        .into_iter()
                        .map(|selector| {
                            let hash = graph.patched_dependency_hashes.get(selector);
                            let path = graph.patched_dependencies.get(selector);
                            let entry = match (hash, path) {
                                (Some(hash), _) if !records_path => {
                                    WritablePatchedDependency::Bare(hash.clone())
                                }
                                (Some(hash), Some(path)) => {
                                    WritablePatchedDependency::HashAndPath {
                                        hash: hash.clone(),
                                        path: path_in_file(path),
                                    }
                                }
                                (Some(hash), None) => {
                                    WritablePatchedDependency::HashOnly { hash: hash.clone() }
                                }
                                (None, Some(path)) => {
                                    WritablePatchedDependency::Bare(path_in_file(path))
                                }
                                // Selector came from the union of both maps;
                                // it must appear in at least one.
                                (None, None) => unreachable!(
                                    "patched-dependency selector {selector:?} in neither map"
                                ),
                            };
                            (selector.clone(), entry)
                        })
                        .collect(),
                )
            }
        },
        time,
        importers,
        packages,
        snapshots,
    };

    Ok(Built {
        lockfile,
        snapshot_keys,
    })
}

/// The `repo:` of a git package. pnpm goes through hosted-git-info for the
/// hosts it knows, which spells an SSH clone `git@host:owner/repo.git`. An
/// install takes only the host and path from it
/// ([`git_remote_urls`](crate::git_remote_urls)).
fn pnpm_repo(url: &str) -> String {
    match crate::parse_hosted_git(url) {
        Some(hosted) if url.starts_with("ssh://") => hosted.scp_url(),
        _ => url.to_string(),
    }
}

fn pruned_time_entries(
    graph: &LockfileGraph,
    native_pnpm_aliases: bool,
) -> Option<BTreeMap<String, String>> {
    if graph.times.is_empty() {
        return None;
    }

    let mut time = BTreeMap::new();
    for deps in graph.importers.values() {
        for dep in deps {
            let Some(pkg) = graph.packages.get(&dep.dep_path) else {
                tracing::debug!(
                    dep_path = %dep.dep_path,
                    "direct importer dep missing from package table while pruning pnpm time entries"
                );
                continue;
            };
            if pkg.local_source.is_some() {
                continue;
            }
            let name = if native_pnpm_aliases {
                pkg.alias_of.as_deref().unwrap_or(dep.name.as_str())
            } else {
                dep.name.as_str()
            };
            let tail = dep_path_tail(&dep.dep_path, &dep.name);
            let version = tail.split('(').next().unwrap_or(tail);
            let key = version_to_dep_path(name, version);
            let internal_key = version_to_dep_path(&dep.name, version);
            let value = graph
                .times
                .get(&key)
                .or_else(|| graph.times.get(&internal_key))
                .or_else(|| {
                    (!native_pnpm_aliases)
                        .then_some(pkg.alias_of.as_deref())
                        .flatten()
                        .and_then(|real_name| {
                            graph.times.get(&version_to_dep_path(real_name, version))
                        })
                });
            if let Some(value) = value {
                time.insert(key, value.clone());
            }
        }
    }

    (!time.is_empty()).then_some(time)
}

// -- Writable serde types for pnpm-lock.yaml v9 --

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct WritablePnpmLockfile {
    lockfile_version: String,
    settings: WritableSettings,
    /// pnpm v9 emits a top-level `catalogs:` map immediately after
    /// `settings:` and before `overrides:` — see pnpm's
    /// `sortLockfileKeys` ROOT_KEYS order (lockfileVersion, settings,
    /// catalogs, overrides, packageExtensionsChecksum, pnpmfileChecksum,
    /// patchedDependencies, importers, packages). Field order matters
    /// because it is the order the dumper writes. Skipped when empty so a
    /// no-catalogs install stays byte-identical to pnpm output.
    #[serde(skip_serializing_if = "Option::is_none")]
    catalogs: Option<BTreeMap<String, BTreeMap<String, WritableCatalogEntry>>>,
    // pnpm v9 places `overrides:` after `catalogs:` and before
    // `packageExtensionsChecksum:`. Field order is the order the dumper
    // writes (the field is skipped when empty).
    #[serde(skip_serializing_if = "Option::is_none")]
    overrides: Option<OverrideMap>,
    /// pnpm v9's top-level `packageExtensionsChecksum:` — emitted right
    /// after `overrides:` and before `pnpmfileChecksum:` when the
    /// effective config declares any `packageExtensions`. Already
    /// carries pnpm's `sha256-` prefix. Skipped when absent so a
    /// no-extensions install stays byte-identical to pnpm.
    #[serde(skip_serializing_if = "Option::is_none")]
    package_extensions_checksum: Option<String>,
    /// pnpm v9's top-level `pnpmfileChecksum:` — emitted immediately
    /// after `packageExtensionsChecksum:` and before
    /// `patchedDependencies:` when a local pnpmfile participates.
    /// Skipped when absent for byte-identical output.
    #[serde(skip_serializing_if = "Option::is_none")]
    pnpmfile_checksum: Option<String>,
    /// pnpm v9+ top-level `patchedDependencies:` — preserved so a
    /// bun→aube-lock conversion keeps the user's patches and a
    /// re-emit doesn't strip the block. pnpm emits this block right
    /// after `pnpmfileChecksum:` and before `importers:`, so the field
    /// order here follows the same sequence for byte-identical output.
    #[serde(skip_serializing_if = "Option::is_none")]
    patched_dependencies: Option<BTreeMap<String, WritablePatchedDependency>>,
    /// pnpm v9 emits a top-level `time:` map when `resolution-mode=time-based`
    /// is active. Keyed by canonical `name@version`; values are ISO-8601
    /// publish timestamps pulled from the registry packument. Placed
    /// after `overrides:` and before `importers:` to match pnpm's
    /// field order.
    #[serde(skip_serializing_if = "Option::is_none")]
    time: Option<BTreeMap<String, String>>,
    importers: BTreeMap<String, WritableImporter>,
    /// pnpm leaves `packages:` and `snapshots:` out when they are empty.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    packages: BTreeMap<String, WritablePackageInfo>,
    /// pnpm v9 emits a top-level `ignoredOptionalDependencies:` array
    /// after `packages:` and before `snapshots:` when the root
    /// manifest's `pnpm.ignoredOptionalDependencies` is non-empty.
    /// Skipped when empty so a no-ignored install stays byte-for-byte
    /// identical to pnpm's output.
    #[serde(skip_serializing_if = "Option::is_none")]
    ignored_optional_dependencies: Option<Vec<String>>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    snapshots: BTreeMap<String, WritableSnapshot>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct WritableSettings {
    /// Written only when true, as pnpm writes it.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    add_missing_peer_types: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    auto_dedupe: Option<bool>,
    auto_install_peers: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    dedupe_injected_deps: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    dedupe_peer_dependents: Option<bool>,
    /// Written only when true, as pnpm writes it.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    dedupe_peers: bool,
    exclude_links_from_lockfile: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    inject_workspace_packages: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    link_workspace_packages: Option<serde_json::Value>,
    /// Written only when it isn't pnpm's default.
    #[serde(skip_serializing_if = "Option::is_none")]
    peers_suffix_max_length: Option<u64>,
    /// Skipped at serialization time when false so pnpm-parity
    /// projects that don't opt into the tarball-URL recording keep
    /// byte-identical lockfiles.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    lockfile_include_tarball_url: bool,
}

#[derive(Debug, Default)]
struct WritableImporter {
    /// See [`pnpm_puts_dependencies_first`](aube_util::EngineContext::pnpm_puts_dependencies_first).
    dependencies_first: bool,
    dependencies: Option<BTreeMap<String, WritableDepSpec>>,
    dependencies_meta: Option<serde_json::Value>,
    dev_dependencies: Option<BTreeMap<String, WritableDepSpec>>,
    link_directory: Option<serde_json::Value>,
    optional_dependencies: Option<BTreeMap<String, WritableDepSpec>>,
    publish_directory: Option<serde_json::Value>,
    /// Optionals the resolver intentionally skipped on this importer's
    /// platform — round-tripped so drift detection can distinguish
    /// "previously skipped" from "newly added". Aube-specific extension
    /// to pnpm v9's importer schema; the field is omitted when empty so
    /// no-skip projects stay byte-identical to pnpm output.
    skipped_optional_dependencies: Option<BTreeMap<String, WritableDepSpec>>,
}

impl Serialize for WritableImporter {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        fn put<M: SerializeMap>(
            map: &mut M,
            key: &str,
            value: &Option<impl Serialize>,
        ) -> Result<(), M::Error> {
            match value {
                Some(value) => map.serialize_entry(key, value),
                None => Ok(()),
            }
        }
        let mut map = serializer.serialize_map(None)?;
        put(&mut map, "dependencies", &self.dependencies)?;
        if self.dependencies_first {
            put(
                &mut map,
                "optionalDependencies",
                &self.optional_dependencies,
            )?;
            put(&mut map, "devDependencies", &self.dev_dependencies)?;
            put(&mut map, "dependenciesMeta", &self.dependencies_meta)?;
            put(&mut map, "linkDirectory", &self.link_directory)?;
        } else {
            put(&mut map, "dependenciesMeta", &self.dependencies_meta)?;
            put(&mut map, "devDependencies", &self.dev_dependencies)?;
            put(&mut map, "linkDirectory", &self.link_directory)?;
            put(
                &mut map,
                "optionalDependencies",
                &self.optional_dependencies,
            )?;
        }
        put(&mut map, "publishDirectory", &self.publish_directory)?;
        let skipped = &self.skipped_optional_dependencies;
        put(&mut map, "skippedOptionalDependencies", skipped)?;
        map.end()
    }
}

#[derive(Debug, Serialize)]
struct WritableDepSpec {
    specifier: String,
    version: String,
}

#[derive(Debug, Serialize)]
struct WritableCatalogEntry {
    specifier: String,
    version: String,
}

// Field order is alphabetical by *serialized* key name to match pnpm's
// sorted-key lockfile emitter (it runs every `resolution:` map through
// `sortKeys`). The cases this spans:
//   registry  → {integrity}  /  {integrity, tarball}
//   directory → {directory, type: directory}
//   git       → {commit, integrity?, path?, repo, type: git}
//   codeload  → {gitHosted, integrity, tarball}   (hosted-git tarball)
//   runtime   → {type: variations, variants}
// Serde serializes in declaration order regardless of `rename`, so the
// fields are declared in the order of their renamed names (`gitHosted`,
// `type`) — not the Rust identifiers.
#[derive(Debug, Serialize)]
struct WritableResolution {
    // Git resolution fields (pnpm v9 `{type: git, repo, commit}` form).
    #[serde(skip_serializing_if = "Option::is_none")]
    commit: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    directory: Option<String>,
    #[serde(skip_serializing_if = "std::ops::Not::not", rename = "gitHosted")]
    git_hosted: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    integrity: Option<String>,
    /// pnpm `&path:/<sub>` selector — emitted with leading `/` to
    /// match pnpm's own writer.
    #[serde(skip_serializing_if = "Option::is_none")]
    path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    repo: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tarball: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none", rename = "type")]
    type_: Option<String>,
    /// `type: variations` artifact list for runtime pins. `None` for
    /// every ordinary package resolution.
    #[serde(skip_serializing_if = "Option::is_none")]
    variants: Option<Vec<WritableRuntimeVariant>>,
}

/// One `variants:` entry of a runtime pin's `variations` resolution.
/// Field order is alphabetical (`resolution` before `targets`),
/// matching pnpm's sorted-key lockfile emitter.
#[derive(Debug, Serialize)]
struct WritableRuntimeVariant {
    resolution: WritableRuntimeBinaryResolution,
    targets: Vec<WritableRuntimeTarget>,
}

/// pnpm `BinaryResolution` — alphabetical field order to match pnpm's
/// sorted-key emitter.
#[derive(Debug, Serialize)]
struct WritableRuntimeBinaryResolution {
    archive: String,
    bin: WritableRuntimeBin,
    #[serde(skip_serializing_if = "Option::is_none")]
    integrity: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    prefix: Option<String>,
    #[serde(rename = "type")]
    type_: &'static str,
    url: String,
}

#[derive(Debug, Serialize)]
#[serde(untagged)]
enum WritableRuntimeBin {
    /// Bare-string form (`bin: bin/node`) — a single executable named
    /// after the runtime itself.
    Single(String),
    Map(BTreeMap<String, String>),
}

#[derive(Debug, Serialize)]
struct WritableRuntimeTarget {
    cpu: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    libc: Option<String>,
    os: String,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct WritablePeerDepMeta {
    // Always `true` — the writer filters non-optional peers out of the
    // map rather than emitting them with the field skipped, because an
    // empty mapping is not a valid `peerDependenciesMeta` value.
    optional: bool,
}

/// What pnpm records of a package's declared `engines`, without the
/// entries whose value is exactly `*` (`updateLockfile.ts`). pnpm 9 to 11
/// (`verbatim`) record `Object.entries` of the value: a legacy array
/// `["node >= 0.8.0"]` becomes `{'0': node >= 0.8.0}`, a string one entry
/// per character, and a number or a nested map stays as declared. pnpm 12
/// records the string ranges of the object form. Keys at every depth are in
/// the order pnpm's sorted object keeps them ([`js_key_order`]).
pub(super) fn pnpm_engines(
    engines: &aube_manifest::Engines,
    verbatim: bool,
) -> Option<serde_json::Map<String, serde_json::Value>> {
    use serde_json::{Map, Value};
    fn ordered(entries: impl IntoIterator<Item = (String, Value)>) -> Map<String, Value> {
        let mut entries: Vec<_> = entries
            .into_iter()
            .filter(|(_, value)| value != "*")
            .map(|(key, value)| (key, nested(value)))
            .collect();
        entries.sort_by(|(a, _), (b, _)| js_key_order(a, b));
        entries.into_iter().collect()
    }
    fn nested(value: Value) -> Value {
        match value {
            Value::Object(map) => {
                let mut entries: Vec<_> = map.into_iter().map(|(k, v)| (k, nested(v))).collect();
                entries.sort_by(|(a, _), (b, _)| js_key_order(a, b));
                Value::Object(entries.into_iter().collect())
            }
            Value::Array(items) => Value::Array(items.into_iter().map(nested).collect()),
            other => other,
        }
    }
    let entries = match engines.declared()? {
        _ if !verbatim => ordered(
            engines
                .iter()
                .map(|(engine, range)| (engine.to_string(), Value::from(range))),
        ),
        Value::Object(map) => ordered(map.clone()),
        Value::Array(items) => ordered(
            items
                .iter()
                .enumerate()
                .map(|(i, value)| (i.to_string(), value.clone())),
        ),
        Value::String(s) => ordered(
            s.chars()
                .enumerate()
                .map(|(i, c)| (i.to_string(), Value::String(c.to_string()))),
        ),
        _ => return None,
    };
    (!entries.is_empty()).then_some(entries)
}

/// The order a JavaScript object keeps its keys in, which is how pnpm's
/// lockfile sort leaves them: array-index keys first, numerically (`'9'`
/// before `'10'`), then the rest by code unit.
fn js_key_order(a: &str, b: &str) -> std::cmp::Ordering {
    fn index(key: &str) -> Option<u32> {
        key.parse::<u32>()
            .ok()
            .filter(|n| *n != u32::MAX && n.to_string() == key)
    }
    match (index(a), index(b)) {
        (Some(a), Some(b)) => a.cmp(&b),
        (Some(_), None) => std::cmp::Ordering::Less,
        (None, Some(_)) => std::cmp::Ordering::Greater,
        (None, None) => a.cmp(b),
    }
}

// Field order matches pnpm v9's `packages:` entries: resolution, then
// engines, then os/cpu/libc, then hasBin, then peerDependencies /
// peerDependenciesMeta. Don't reorder.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct WritablePackageInfo {
    #[serde(skip_serializing_if = "Option::is_none")]
    resolution: Option<WritableResolution>,
    /// Real semver for non-registry entries (remote tarball / git),
    /// where the dep-path key is a URL rather than a version. pnpm
    /// emits this field so tooling that reads lockfile entries by
    /// `(name, version)` still finds the right semver. Omitted for
    /// ordinary registry entries — the version lives in the key.
    #[serde(skip_serializing_if = "Option::is_none")]
    version: Option<String>,
    /// [`pnpm_engines`], right after `resolution:`.
    #[serde(skip_serializing_if = "Option::is_none")]
    engines: Option<serde_json::Map<String, serde_json::Value>>,
    // pnpm v9 emits `cpu`, then `os`, then `libc` after `engines` and
    // before `hasBin` (see pnpm's `sortLockfileKeys` ORDERED_KEYS:
    // cpu=6, os=7, libc=8). Keep this order to stay byte-identical with
    // pnpm-written lockfiles for native packages. As the package declares
    // them, which pnpm copies: `os: darwin` stays a string and napi-rs's
    // `libc: [null]` is kept.
    #[serde(skip_serializing_if = "Option::is_none")]
    cpu: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    os: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    libc: Option<serde_json::Value>,
    /// Registry deprecation reason. pnpm emits `deprecated: <reason>`
    /// right after `cpu`/`os`/`libc` and before `hasBin` (verified
    /// against pnpm v11 output for `request` / `coffee-script` /
    /// `fsevents`). Skipped when absent so non-deprecated packages stay
    /// byte-identical to pnpm.
    #[serde(skip_serializing_if = "Option::is_none")]
    deprecated: Option<String>,
    /// pnpm emits `hasBin: true` only when the package has executables;
    /// `hasBin: false` is never written. Skip the default to match.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    has_bin: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    peer_dependencies: Option<BTreeMap<String, String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    peer_dependencies_meta: Option<BTreeMap<String, WritablePeerDepMeta>>,
    /// The declared names, or `true`, or `[]` (pnpm before 11.19.0). Last, as
    /// pnpm sorts a key outside its priority list after the listed ones.
    #[serde(skip_serializing_if = "Option::is_none")]
    bundled_dependencies: Option<serde_json::Value>,
    /// Real registry name for npm-alias deps. Aube-specific extension
    /// (pnpm encodes aliases in the snapshot key itself — e.g.
    /// `odd-alias@npm:is-odd@3.0.1` — but aube keys by `alias@version`
    /// for linker simplicity, so the real name has to round-trip
    /// out-of-band via this field). Omitted for non-aliased packages
    /// so non-alias lockfiles stay byte-identical to pnpm's output.
    #[serde(skip_serializing_if = "Option::is_none")]
    alias_of: Option<String>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct WritableSnapshot {
    // Order mirrors pnpm's `LockfilePackageSnapshot` emit order
    // (dependencies → optionalDependencies → transitivePeerDependencies
    // → optional) so a parse-then-write round-trip stays diff-clean
    // against pnpm's own output.
    #[serde(skip_serializing_if = "Option::is_none")]
    dependencies: Option<BTreeMap<String, String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    optional_dependencies: Option<BTreeMap<String, String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    transitive_peer_dependencies: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    optional: Option<bool>,
}
