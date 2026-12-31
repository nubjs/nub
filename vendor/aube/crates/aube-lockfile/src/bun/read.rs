use super::bundle;
use super::jsonc::strip_jsonc;
use super::projects;
use super::raw::{BunEntry, RawBunLockfile, RawBunOverride, RawBunWorkspace};
use super::source::{
    bin_value_to_map, bun_key_to_alias_name, classify_bun_ident, rebase_tarball,
    resolve_nested_bun, resolve_project_dep, split_ident,
};
use crate::source::with_declared_subpath;
use crate::{
    DepType, DirectDep, Error, LocalSource, LockedPackage, LockfileGraph, PeerDepMeta,
    overrides_with_catalogs, parse_git_spec, version_protocol,
};
use aube_manifest::catalogs::CatalogMap;
use aube_util::named_registry::aliased_version;
use aube_util::overrides::{Above, Blocks, Declared, OverrideMap, OverrideSelection};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

/// Whether the lockfile at `path` holds what only Bun 1.4 and later write: a version
/// above 1, or a group in `overrides`. An older Bun stops with an error on either.
pub fn written_since_1_4(path: &Path) -> bool {
    #[derive(serde::Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Header {
        lockfile_version: u32,
        #[serde(default)]
        overrides: BTreeMap<String, RawBunOverride>,
    }
    let header = crate::read_lockfile(path)
        .ok()
        .and_then(|content| serde_json::from_str::<Header>(&strip_jsonc(&content)).ok());
    header.is_some_and(|header| {
        let grouped = |row: &RawBunOverride| matches!(row, RawBunOverride::Group(_));
        header.lockfile_version > 1 || header.overrides.values().any(grouped)
    })
}

/// Whether the lockfile at `path` says what the project's `packageExtensions` did, which
/// Bun 1.4.4 began.
pub fn records_extensions(path: &Path) -> bool {
    #[derive(serde::Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Header {
        package_extensions: Option<serde::de::IgnoredAny>,
    }
    let header = crate::read_lockfile(path).ok();
    let header =
        header.and_then(|content| serde_json::from_str::<Header>(&strip_jsonc(&content)).ok());
    header.is_some_and(|header| header.package_extensions.is_some())
}

/// What the entries of the project at `path` are listed under.
fn scope_of<'a>(workspace_scopes: &'a BTreeMap<String, &str>, path: &str) -> Option<&'a str> {
    workspace_scopes
        .iter()
        .find_map(|(scope, scope_path)| (*scope_path == path).then_some(scope.as_str()))
}

/// The specifiers that name a directory inside a git repository, by the key of
/// the entry each resolves to. An override of a dependency stands in for its
/// specifier, and a `catalog:` specifier is followed to what it stands for.
fn git_directory_specs(
    workspaces: &BTreeMap<String, RawBunWorkspace>,
    entries: &BTreeMap<String, BunEntry>,
    workspace_scopes: &BTreeMap<String, &str>,
    overrides: &OverrideMap,
    catalogs: &BTreeMap<String, BTreeMap<String, crate::CatalogEntry>>,
) -> BTreeMap<String, String> {
    let overrides = aube_util::overrides::compile(overrides);
    let effective = |name: &str, spec: &str, parent: (&str, &str)| {
        let above = Above {
            parents: &[(parent.0.to_string(), parent.1.to_string())],
            blocks: &Blocks::default(),
        };
        let spec = OverrideSelection::BUN
            .pick(&overrides, Declared::new(name, spec, None), above)
            // `$name` is the root's own specifier for it.
            .filter(|replacement| !replacement.starts_with('$'))
            .unwrap_or(spec);
        let cataloged =
            aube_util::pkg::catalog_name(spec).and_then(|catalog| catalogs.get(catalog)?.get(name));
        let spec = cataloged.map_or(spec, |entry| entry.specifier.as_str());
        let names_directory =
            spec.contains('#') && matches!(parse_git_spec(spec), Some((_, _, Some(_))));
        names_directory.then(|| spec.to_string())
    };

    let is_entry = |key: &str| entries.contains_key(key);
    let mut specs = BTreeMap::new();
    for (ws_path, ws) in workspaces {
        let ws_name = (!ws_path.is_empty())
            .then(|| ws.extra.get("name").and_then(serde_json::Value::as_str))
            .flatten();
        let ws_version = ws.extra.get("version").and_then(serde_json::Value::as_str);
        let parent = (ws_name.unwrap_or_default(), ws_version.unwrap_or_default());
        let scope = scope_of(workspace_scopes, ws_path);
        for (name, spec, section) in ws.linked_dependencies() {
            if ws.installs_under(name, section)
                && let Some(spec) = effective(name, spec, parent)
                && let Some(key) = resolve_project_dep(scope, name, is_entry)
            {
                specs.entry(key).or_insert(spec);
            }
        }
    }
    for (key, entry) in entries {
        let parent = split_ident(&entry.ident).unwrap_or_default();
        for (name, spec) in entry
            .meta
            .dependencies
            .iter()
            .chain(&entry.meta.optional_dependencies)
        {
            if let Some(spec) = effective(name, spec, (parent.0.as_str(), parent.1.as_str()))
                && let Some(key) = resolve_nested_bun(key, name, is_entry)
            {
                specs.entry(key).or_insert(spec);
            }
        }
    }
    specs
}

/// Parse a bun.lock file into a LockfileGraph.
pub fn parse(path: &Path) -> Result<LockfileGraph, Error> {
    parse_str(path, crate::read_lockfile(path)?)
}

/// Parse `raw_content`, which `path` names in errors.
pub(crate) fn parse_str(path: &Path, raw_content: String) -> Result<LockfileGraph, Error> {
    build_graph(path, parse_raw(path, raw_content)?, None)
}

/// [`parse`], with what each of the workspace's `projects` declares read from its
/// manifest instead of from the lockfile's copy of it, so every declaration binds
/// to the package the lockfile places where the project looks. A project the
/// lockfile has no block for gets no importer, and one not listed loses its own.
pub fn parse_for_projects(
    path: &Path,
    projects: &[(String, aube_manifest::PackageJson)],
) -> Result<LockfileGraph, Error> {
    let mut raw = read_raw(path)?;
    for (importer, project) in projects {
        let key = if importer == "." { "" } else { importer };
        if let Some(block) = raw.workspaces.get_mut(key) {
            block.dependencies = project.dependencies.clone();
            block.dev_dependencies = project.dev_dependencies.clone();
            block.optional_dependencies = project.optional_dependencies.clone();
            if importer == "." {
                for (section, declared) in [
                    (DepType::Production, &mut block.dependencies),
                    (DepType::Dev, &mut block.dev_dependencies),
                ] {
                    declared.retain(|name, _| !crate::replaced_by_optional(project, name, section));
                }
            }
            for (field, value) in super::write::peer_fields(project) {
                match value {
                    Some(value) => block.extra.insert(field.to_string(), value),
                    None => block.extra.remove(field),
                };
            }
        }
    }
    let members = projects.iter().map(|(importer, _)| importer.as_str());
    build_graph(path, raw, Some(&members.collect()))
}

fn read_raw(path: &Path) -> Result<RawBunLockfile, Error> {
    parse_raw(path, crate::read_lockfile(path)?)
}

fn parse_raw(path: &Path, raw_content: String) -> Result<RawBunLockfile, Error> {
    let cleaned = strip_jsonc(&raw_content);
    // `strip_jsonc` preserves byte offsets, so a serde_json error on
    // `cleaned` points at the same byte in `raw_content`. Feed the
    // raw file into the `NamedSource` so miette renders the user's
    // actual bun.lock (including comments) under the pointer.
    debug_assert_eq!(raw_content.len(), cleaned.len());

    let raw: RawBunLockfile = match serde_json::from_str(&cleaned) {
        Ok(v) => v,
        Err(e) => return Err(Error::parse_json_err(path, raw_content, &e)),
    };

    // bun.lock's on-disk JSON shape is identical across v1 and v2: bun's
    // own writer documents v1→v2 as added parse-time STRICTNESS on the
    // same content (it rejects an off-registry npm tuple with missing
    // integrity and an unsafe git `.bun-tag` that v1 tolerated), not a
    // format change. v2 became the default for fresh installs in bun 1.4.
    // bun writes v3 while `overrides` has a rule with a range or a parent, and
    // reads such a rule at every version. So accept all three through the
    // identical parse path; we don't replicate bun's v2 strictness (this is a
    // lenient reader).
    if !matches!(raw.lockfile_version, 1..=3) {
        return Err(Error::parse(
            path,
            format!(
                "bun.lock lockfileVersion {} is not supported (expected 1, 2 or 3)",
                raw.lockfile_version
            ),
        ));
    }
    Ok(raw)
}

/// `members` are the workspace's importer paths, when the caller knows them.
fn build_graph(
    path: &Path,
    raw: RawBunLockfile,
    members: Option<&BTreeSet<&str>>,
) -> Result<LockfileGraph, Error> {
    // Decode each raw array into a typed BunEntry so later passes don't
    // have to think about bun's per-source-type tuple layouts.
    let mut entries: BTreeMap<String, BunEntry> = BTreeMap::new();
    for (key, value) in &raw.packages {
        let entry = BunEntry::from_array(key, value).map_err(|e| Error::parse(path, e))?;
        entries.insert(key.clone(), entry);
    }
    let mut bundles = bundle::take(&raw.packages, &mut entries);
    // The path of each project but the root, by what its entries are listed under.
    let workspace_scopes: BTreeMap<String, &str> = raw
        .workspaces
        .iter()
        .filter(|(ws_path, _)| !ws_path.is_empty())
        .map(|(ws_path, ws)| {
            let name = ws.extra.get("name").and_then(serde_json::Value::as_str);
            // A lockfile an older Nub wrote may have no entry for the project.
            let holds_its_name = name.and_then(|name| entries.get(name)).is_none_or(|entry| {
                split_ident(&entry.ident)
                    .is_some_and(|(_, tail)| tail.strip_prefix("workspace:") == Some(ws_path))
            });
            (
                projects::scope(name, ws_path, holds_its_name),
                ws_path.as_str(),
            )
        })
        .collect();
    // Member directories, verbatim. `classify_bun_ident` needs this to
    // tell `workspace:<dir>` from `workspace:<selector>` — the tail of
    // a top-level member carries no separator, so its shape alone is
    // indistinguishable from a selector.
    let workspace_dirs: BTreeSet<&str> = raw
        .workspaces
        .keys()
        .filter(|ws_path| !ws_path.is_empty())
        .map(String::as_str)
        .collect();

    // Translate bun's unnamed `catalog:` / named `catalogs:` blocks
    // into the shared `LockfileGraph.catalogs` shape — outer key is
    // the catalog name (`default` for the unnamed one), inner key is
    // the package name. bun.lock holds no version, so an entry's is its
    // range until the projects are read, which are locked to one.
    let mut ranges = CatalogMap::new();
    if !raw.catalog.is_empty() {
        ranges.insert("default".to_string(), raw.catalog);
    }
    // `catalogs.default` is the default catalog too, and a project can use both.
    for (name, entries) in raw.catalogs {
        ranges.entry(name).or_default().extend(entries);
    }
    // An override keeps its reference here when the entry changes. The graph has the range that
    // it stood for, as pnpm's lockfile does.
    let overrides = overrides_with_catalogs(&RawBunOverride::rules(raw.overrides), &ranges);
    let entry = |(package, range): (String, String)| {
        let entry = crate::CatalogEntry {
            specifier: range.clone(),
            version: range,
        };
        (package, entry)
    };
    let mut catalogs: BTreeMap<String, BTreeMap<String, crate::CatalogEntry>> = ranges
        .into_iter()
        .map(|(name, entries)| (name, entries.into_iter().map(entry).collect()))
        .collect();
    let directory_specs = git_directory_specs(
        &raw.workspaces,
        &entries,
        &workspace_scopes,
        &overrides,
        &catalogs,
    );

    // First pass: parse (name, graph key) for each entry. bun.lock keys look
    // like the package name ("foo") for the hoisted version, or a nested
    // path ("parent/foo") when multiple versions exist.
    let mut key_info: BTreeMap<String, (String, String)> = BTreeMap::new();
    let mut packages: BTreeMap<String, LockedPackage> = BTreeMap::new();
    // Under `strict_unsupported_source` (nub), an entry whose ident tail
    // carries a protocol the classifier can't resolve is RECORDED here
    // (keyed by its bun.lock key) and withheld from `key_info`/`packages`,
    // instead of being reclassified to a registry `name@version` that 404s
    // at fetch — the edge sites below (where optionality is known) raise
    // an eager fatal / warn+skip. Empty (and inert) for standalone aube,
    // which keeps the reclassify default.
    let strict = aube_util::embedder().strict_unsupported_source;
    let mut unsupported: BTreeMap<String, crate::UnsupportedSpec> = BTreeMap::new();
    let mut skipped_optional: BTreeMap<String, BTreeMap<String, String>> = BTreeMap::new();

    for (key, entry) in &entries {
        let Some((raw_name, raw_version)) = split_ident(&entry.ident) else {
            return Err(Error::parse(
                path,
                format!(
                    "could not parse ident '{}' for package '{}'",
                    entry.ident, key
                ),
            ));
        };

        // Detect non-registry specifiers embedded in bun's ident form
        // (`foo@github:user/repo#sha`, `foo@file:./vendor`,
        // `foo@https://…/pkg.tgz`, `foo@workspace:*`, …). The bun key
        // is always the alias-side name; the ident carries the
        // registry identity when bun wrote an npm-alias entry
        // (`foo@npm:real@1.2.3`). Reconstructing a `LocalSource`
        // here keeps the installer from re-routing every such entry
        // through the default registry and either 404-ing or
        // downloading the wrong tarball.
        let alias_name = bun_key_to_alias_name(key);
        let (name, version, local_source, alias_of) = classify_bun_ident(
            &alias_name,
            &raw_name,
            &raw_version,
            entry.integrity.as_deref(),
            &workspace_dirs,
        )?;
        // A protocol-shaped tail that fell through the classifier means a
        // source this reader can't resolve — an unknown or future bun
        // protocol, or a malformed spec like a `git+…` tail
        // `parse_git_spec` rejected. Withhold the entry so the edge sites
        // below fatal / warn+skip instead of resolving to a bogus registry
        // pin. Consulted only under `strict_unsupported_source`; the
        // lenient default keeps the historical reclassify behavior.
        if strict
            && local_source.is_none()
            && let Some(protocol) = version_protocol(&raw_version)
        {
            unsupported.insert(
                key.clone(),
                crate::UnsupportedSpec {
                    name: name.clone(),
                    key: entry.ident.clone(),
                    protocol: protocol.to_string(),
                },
            );
            continue;
        }
        let (version, local_source) = match local_source {
            Some(local) => {
                let rebased = rebase_tarball(
                    key,
                    local.clone(),
                    &raw.workspaces,
                    &workspace_scopes,
                    path.parent().unwrap_or(path),
                );
                // Two projects can spell two archives alike.
                let version = if rebased == local {
                    version
                } else {
                    rebased.path_posix()
                };
                (version, Some(rebased))
            }
            None => (version, None),
        };
        // An older Nub wrote only the repository for a package in one of its
        // directories, and the specifier has the rest.
        let local_source = match directory_specs.get(key) {
            Some(spec) => local_source.map(|local| with_declared_subpath(local, spec)),
            None => local_source,
        };
        // A package with files of its own is keyed by its source, as the
        // resolver keys it. A workspace member keeps bun's spelling: it is
        // linked where it is, under no key.
        let dep_path = match (&local_source, &alias_of) {
            (None, Some(package)) => format!("{name}@{}", aliased_version(package, &version)),
            (None | Some(LocalSource::Link(_)), _) => format!("{name}@{version}"),
            (Some(local), _) => local.dep_path(&name),
        };
        key_info.insert(key.clone(), (name.clone(), dep_path.clone()));

        // Skip duplicate entries pointing at the same resolved package.
        if packages.contains_key(&dep_path) {
            continue;
        }

        // Collect transitive dep names; resolve to dep_paths in a second pass.
        let mut deps: BTreeMap<String, String> = BTreeMap::new();
        for n in entry
            .meta
            .dependencies
            .keys()
            .chain(entry.meta.optional_dependencies.keys())
        {
            deps.insert(n.clone(), String::new());
        }
        // Track which of those are optionals so the writer can split
        // them back into `optionalDependencies:` instead of dumping
        // everything under `dependencies:` on re-emit.
        let mut optional_deps: BTreeMap<String, String> = BTreeMap::new();
        for n in entry.meta.optional_dependencies.keys() {
            optional_deps.insert(n.clone(), String::new());
        }
        // Preserve bun's per-entry meta ranges (`"^4.1.0"`) so re-emit
        // doesn't collapse them to the resolved pin.
        let mut declared: BTreeMap<String, String> = BTreeMap::new();
        for (k, v) in entry
            .meta
            .dependencies
            .iter()
            .chain(entry.meta.optional_dependencies.iter())
        {
            declared.insert(k.clone(), v.clone());
        }

        // Normalize bun's `bin` meta into the typed BTreeMap while
        // preserving the raw shape (string vs object) on `extra_meta`
        // so the writer can echo the original representation back.
        let bin_map = bin_value_to_map(&name, &entry.meta.bin);
        let mut extra_meta = entry.meta.extra.clone();
        let has_install_script = extra_meta
            .remove("hasInstallScript")
            .is_some_and(|v| v == serde_json::Value::Bool(true));
        if !matches!(&entry.meta.bin, serde_json::Value::Null) {
            extra_meta.insert("bin".to_string(), entry.meta.bin.clone());
        }
        if !entry.meta.optional_peers.is_empty() {
            extra_meta.insert(
                "optionalPeers".to_string(),
                serde_json::Value::Array(
                    entry
                        .meta
                        .optional_peers
                        .iter()
                        .map(|s| serde_json::Value::String(s.clone()))
                        .collect(),
                ),
            );
        }

        // Peer declarations survive on their typed slot so drift
        // detection sees them; the meta map round-trip survives
        // through `extra_meta` for anything we don't model.
        let peer_dependencies = entry.meta.peer_dependencies.clone();
        let peer_dependencies_meta: BTreeMap<String, PeerDepMeta> = entry
            .meta
            .optional_peers
            .iter()
            .map(|n| (n.clone(), PeerDepMeta { optional: true }))
            .collect();

        // Bun extends no package but a registry's.
        let label = format!("{}@{version}", alias_of.as_deref().unwrap_or(&name));
        let applied_extension = raw.package_extensions.get(label);
        let applied_extension = applied_extension
            .filter(|_| local_source.is_none())
            .and_then(crate::AppliedExtension::from_bun);
        let version_unrecorded = local_source.is_some();
        packages.insert(
            dep_path.clone(),
            LockedPackage {
                name,
                version,
                integrity: entry.integrity.clone().filter(|s| !s.is_empty()),
                dependencies: deps,
                optional_dependencies: optional_deps,
                peer_dependencies,
                peer_dependencies_meta,
                dep_path,
                local_source,
                alias_of,
                os: entry.meta.os.iter().cloned().collect(),
                cpu: entry.meta.cpu.iter().cloned().collect(),
                libc: entry.meta.libc.iter().cloned().collect(),
                // Carry bun's registry tuple slot 1 (a non-default
                // registry/tarball URL) so re-emit doesn't drop it and
                // re-route a scoped/private dep to the default npm
                // registry on the next resolve. Empty/default → None.
                tarball_url: entry.registry_url.clone(),
                bun_git_tag: entry.git_tag.clone(),
                bun_bundled: bundles.remove(key).unwrap_or_default(),
                // `version` is the ident's tail then (`github:owner/repo#<commit>`).
                version_unrecorded,
                declared_dependencies: declared,
                declared_dependencies_known: true,
                declared_optional: entry.meta.optional_dependencies.keys().cloned().collect(),
                bin: bin_map,
                extra_meta,
                has_install_script,
                applied_extension: applied_extension.map(Box::new),
                ..Default::default()
            },
        );
    }

    // Second pass: resolve transitive deps by walking the bun nesting
    // hierarchy — for an entry at key "parent/foo", dep "bar" resolves to
    // "parent/foo/bar" → "parent/bar" → "bar".
    let mut resolved_by_dep_path: BTreeMap<String, BTreeMap<String, String>> = BTreeMap::new();
    for (key, entry) in &entries {
        let Some((_, dep_path)) = key_info.get(key) else {
            continue;
        };
        if resolved_by_dep_path.contains_key(dep_path) {
            continue;
        }

        let mut resolved: BTreeMap<String, String> = BTreeMap::new();
        for dep_name in entry
            .meta
            .dependencies
            .keys()
            .chain(entry.meta.optional_dependencies.keys())
        {
            // ONE walk over the union of both key sets, so the withheld
            // entry keeps its position in bun's nesting resolution: a
            // withheld `parent/foo` must not be shadowed by a supported
            // hoisted `foo` (that would silently resolve the WRONG
            // package — the exact divergence this policy exists to
            // refuse). Union == key_info alone unless strict — the
            // unsupported map is empty otherwise.
            if let Some(target_key) = resolve_nested_bun(key, dep_name, |k| {
                key_info.contains_key(k) || unsupported.contains_key(k)
            }) {
                if let Some((dname, target_dep_path)) = key_info.get(&target_key) {
                    resolved.insert(
                        dep_name.clone(),
                        crate::npm::dep_path_tail(dname, target_dep_path).to_string(),
                    );
                } else if let Some(u) = unsupported.get(&target_key) {
                    // Fatal for a required edge, warn+skip for an optional
                    // one (a name in both meta maps is required).
                    let optional = !entry.meta.dependencies.contains_key(dep_name);
                    crate::unsupported_edge(u, optional, path)?;
                }
            } else if let Some(range) = entry.meta.dependencies.get(dep_name) {
                // A required child with no entry: the lockfile is broken. Keep the
                // edge, pointing at nothing, as the pnpm and npm readers do, so the
                // drift check can see it and a re-resolve fetches the child.
                resolved.insert(dep_name.clone(), range.clone());
            }
        }
        // bun writes no edge for a peer: the package finds it by node
        // resolution from where it sits, which is this same walk. Without
        // the edge, a required provider nothing else depends on (goober's
        // peer `csstype` under react-hot-toast) is pruned before peer
        // resolution runs. Optional peers are left to peer resolution, which
        // binds them as a fresh resolve does; binding every placed one here
        // would bind more than pnpm or a fresh install. One that names a project is
        // the exception, since the workspace has it whatever else is installed.
        for peer in entry.meta.peer_dependencies.keys() {
            if resolved.contains_key(peer) {
                continue;
            }
            if let Some(target_key) = resolve_nested_bun(key, peer, |k| key_info.contains_key(k))
                && target_key != *key
                && let Some((pname, target_dep_path)) = key_info.get(&target_key)
                && (!entry.meta.optional_peers.contains(peer)
                    || packages.get(target_dep_path).is_some_and(is_project))
            {
                resolved.insert(
                    peer.clone(),
                    crate::npm::dep_path_tail(pname, target_dep_path).to_string(),
                );
            }
        }
        resolved_by_dep_path.insert(dep_path.clone(), resolved);
    }
    for (dep_path, deps) in resolved_by_dep_path {
        if let Some(pkg) = packages.get_mut(&dep_path) {
            // Transfer resolved dep_path tails onto `dependencies` (the
            // combined map) and onto `optional_dependencies` for the
            // subset the parser flagged on first pass. Matches the
            // pnpm parser's split so every downstream consumer
            // (linker, writer, drift detection) sees the same shape
            // regardless of source format.
            let mut opts = BTreeMap::new();
            for name in pkg
                .optional_dependencies
                .keys()
                .cloned()
                .collect::<Vec<_>>()
            {
                if let Some(resolved) = deps.get(&name) {
                    opts.insert(name.clone(), resolved.clone());
                }
            }
            pkg.dependencies = deps;
            pkg.optional_dependencies = opts;
        }
    }

    // Workspace importers. bun.lock keys workspace paths as `""` for
    // the root and relative paths (`packages/app`, etc.) for each
    // workspace package. Each importer's direct deps resolve to the
    // entry under its own scope (`app/foo`) when one exists, falling
    // back to the hoisted entry (`foo`). Its path is no scope: an entry
    // `packages/foo` is nested in the npm package named `packages`.
    let mut importers: BTreeMap<String, Vec<DirectDep>> = BTreeMap::new();
    let mut workspace_extra_fields: BTreeMap<String, BTreeMap<String, serde_json::Value>> =
        BTreeMap::new();
    for (ws_path, ws_raw) in &raw.workspaces {
        let importer_path = if ws_path.is_empty() {
            ".".to_string()
        } else {
            ws_path.clone()
        };
        if members.is_some_and(|members| !members.contains(importer_path.as_str())) {
            continue;
        }
        let scope = scope_of(&workspace_scopes, ws_path);
        let mut direct: Vec<DirectDep> = Vec::new();
        let push_dep = |name: &str,
                        specifier: &str,
                        dep_type: DepType,
                        direct: &mut Vec<DirectDep>,
                        skipped: &mut BTreeMap<String, BTreeMap<String, String>>|
         -> Result<(), Error> {
            // Same union walk as the transitive pass above: a withheld
            // scoped override (`<ws>/<dep>`) must not be shadowed by a
            // supported hoisted entry. When the walk lands on a withheld
            // entry: fatal for a required edge, warn for an optional one —
            // recorded as a consciously-skipped optional so a frozen
            // install's drift check tolerates the absent dep (same as a
            // platform-filtered optional). Inert unless strict — the
            // unsupported map is empty otherwise.
            let target_key = resolve_project_dep(scope, name, |key| {
                key_info.contains_key(key) || unsupported.contains_key(key)
            });
            if let Some(target_key) = target_key {
                if let Some((dname, dep_path)) = key_info.get(&target_key) {
                    direct.push(DirectDep {
                        name: dname.clone(),
                        dep_path: dep_path.clone(),
                        dep_type,
                        specifier: Some(specifier.to_string()),
                    });
                } else if let Some(u) = unsupported.get(&target_key) {
                    let optional = matches!(dep_type, DepType::Optional);
                    crate::unsupported_edge(u, optional, path)?;
                    if optional {
                        skipped
                            .entry(importer_path.clone())
                            .or_default()
                            .insert(name.to_string(), specifier.to_string());
                    }
                }
            } else if matches!(dep_type, DepType::Optional) {
                // Bun locks an optional dependency it could not resolve as a
                // declaration with no package, and never looks for it again
                // while the two read the same.
                skipped
                    .entry(importer_path.clone())
                    .or_default()
                    .insert(name.to_string(), specifier.to_string());
            }
            Ok(())
        };
        for (name, spec, dep_type) in ws_raw.linked_dependencies() {
            push_dep(name, spec, dep_type, &mut direct, &mut skipped_optional)?;
        }
        // An optional peer that names a project is linked: the workspace has it.
        for (name, spec, is_optional) in ws_raw.peers().filter(|_| importer_path != ".") {
            let key = resolve_project_dep(scope, name, |key| key_info.contains_key(key));
            let target = key.and_then(|key| packages.get(&key_info.get(&key)?.1));
            if is_optional
                && target.is_some_and(is_project)
                && !direct.iter().any(|dep| dep.name == name)
            {
                push_dep(
                    name,
                    spec,
                    DepType::Production,
                    &mut direct,
                    &mut skipped_optional,
                )?;
            }
        }
        importers.insert(importer_path.clone(), direct);
        if !ws_raw.extra.is_empty() {
            workspace_extra_fields.insert(importer_path, ws_raw.extra.clone());
        }
    }
    // The `importers` map always needs a `.` entry even when the
    // lockfile omits the `""` workspace entirely (hand-authored
    // fixtures sometimes do).
    importers.entry(".".to_string()).or_default();

    for dep in importers.values().flatten() {
        let catalog = dep.specifier.as_deref();
        let catalog = catalog.and_then(aube_util::pkg::catalog_name);
        let entry = catalog.and_then(|name| catalogs.get_mut(name)?.get_mut(&dep.name));
        if let (Some(entry), Some(package)) = (entry, packages.get(&dep.dep_path))
            && entry.version == entry.specifier
        {
            entry.version = package.version.clone();
        }
    }

    let patches: Vec<String> = raw.patched_dependencies.keys().cloned().collect();
    let patched_dependencies = raw.patched_dependencies.into_iter();
    let patched_dependencies = patched_dependencies
        .filter_map(|(selector, patch)| Some((selector, patch.as_str()?.to_string())))
        .collect();
    let mut graph = LockfileGraph {
        importers,
        packages,
        bun_config_version: Some(raw.config_version),
        bun_lockfile_version: Some(raw.lockfile_version),
        overrides,
        patched_dependencies,
        // Preserve bun's insertion order verbatim — dedupe to guard
        // against a hand-authored lockfile with repeats but never
        // reorder, so a re-emit is byte-identical to bun's own output.
        trusted_dependencies: raw.trusted_dependencies.map(|mut names| {
            let mut seen = BTreeSet::new();
            names.retain(|name| seen.insert(name.clone()));
            names
        }),
        catalogs,
        extra_fields: raw.extra,
        workspace_extra_fields,
        skipped_optional_dependencies: skipped_optional,
        ..Default::default()
    };
    link_lost_optional_peers(
        &mut graph,
        &raw.workspaces,
        &workspace_scopes,
        &entries,
        &key_info,
    );
    let places = raw.packages.into_iter().filter_map(|(key, entry)| {
        let (_, dep_path) = key_info.remove(&key)?;
        Some((key, crate::BunPlace { dep_path, entry }))
    });
    graph.bun_file = crate::BunFile {
        places: places.collect(),
        patches,
    };
    graph.tell_aliases_apart();
    Ok(graph)
}

/// Links an optional peer that nothing else leads to below the projects and packages
/// that want it. bun installs it for them and keeps its entry, whoever once brought
/// it, and without an edge an install would leave it out and the next write drop it.
/// Any other placed optional peer is left to peer resolution, as the pass above says.
fn link_lost_optional_peers(
    graph: &mut LockfileGraph,
    workspaces: &BTreeMap<String, RawBunWorkspace>,
    workspace_scopes: &BTreeMap<String, &str>,
    entries: &BTreeMap<String, BunEntry>,
    key_info: &BTreeMap<String, (String, String)>,
) {
    let mut lost = lost_packages(graph);
    if lost.is_empty() {
        return;
    }
    let mut own = Vec::new();
    for (path, workspace) in workspaces {
        let importer = if path.is_empty() { "." } else { path };
        let scope = scope_of(workspace_scopes, path);
        for (name, range, is_optional) in workspace.peers() {
            let found = resolve_project_dep(scope, name, |key| key_info.contains_key(key));
            if let Some((name, dep_path)) = found.and_then(|key| key_info.get(&key))
                && is_optional
                && lost.contains(dep_path)
            {
                let peer = DirectDep {
                    name: name.clone(),
                    dep_path: dep_path.clone(),
                    dep_type: DepType::Optional,
                    specifier: Some(range.to_string()),
                };
                own.push((importer.to_string(), peer));
            }
        }
    }
    if !own.is_empty() {
        for (importer, peer) in own {
            graph.importers.entry(importer).or_default().push(peer);
        }
        lost = lost_packages(graph);
    }
    for (key, entry) in entries {
        let Some(pkg) = (key_info.get(key)).and_then(|(_, own)| graph.packages.get_mut(own)) else {
            continue;
        };
        for peer in &entry.meta.optional_peers {
            let found = resolve_nested_bun(key, peer, |k| key_info.contains_key(k));
            if let Some(found) = found.filter(|found| found != key)
                && let Some((name, dep_path)) = key_info.get(&found)
                && lost.contains(dep_path)
            {
                let tail = crate::npm::dep_path_tail(name, dep_path).to_string();
                if !pkg.dependencies.contains_key(peer) {
                    pkg.dependencies.insert(peer.clone(), tail.clone());
                    pkg.optional_dependencies.insert(peer.clone(), tail);
                }
            }
        }
    }
}

fn is_project(package: &LockedPackage) -> bool {
    matches!(package.local_source, Some(LocalSource::Link(_)))
}

/// The packages no project leads to.
fn lost_packages(graph: &LockfileGraph) -> BTreeSet<String> {
    let direct = graph.importers.values().flatten();
    let reached = graph.transitive_closure(direct.map(|dep| dep.dep_path.as_str()));
    // A project of the workspace is linked whether or not anything asks for it.
    let lost = graph.packages.iter();
    let lost = lost.filter(|(dep_path, pkg)| !reached.contains(*dep_path) && !is_project(pkg));
    lost.map(|(dep_path, _)| dep_path.clone()).collect()
}
