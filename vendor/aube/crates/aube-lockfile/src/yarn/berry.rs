use super::unlocked_resolution;
use crate::source::{percent_decode, percent_encode, scp_as_ssh_url};
use crate::{
    DepType, DirectDep, Error, GitSource, LocalSource, LockedPackage, LockfileGraph,
    RemoteTarballSource, UnlockedResolution,
};
use serde::Deserialize;
use std::borrow::Cow;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// One top-level block. Yarn's own YAML schema has no scalar type but the
/// string, so every field is read as its source text: yarn 3 writes the range
/// `1.10` unquoted, and a typed read of it looks for a range `1.1`.
#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct Block {
    version: Option<String>,
    resolution: Option<String>,
    checksum: Option<String>,
    conditions: Option<String>,
    dependencies: BTreeMap<String, String>,
    optional_dependencies: BTreeMap<String, String>,
    dependencies_meta: BTreeMap<String, DepMeta>,
    peer_dependencies: BTreeMap<String, String>,
    peer_dependencies_meta: BTreeMap<String, DepMeta>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct DepMeta {
    optional: bool,
}

/// The blocks by header. Two with one header are an unfinished merge, which
/// yarn refuses, so this does too.
struct Blocks(BTreeMap<String, Block>);

impl<'de> Deserialize<'de> for Blocks {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Visitor;
        impl<'de> serde::de::Visitor<'de> for Visitor {
            type Value = Blocks;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a mapping of lockfile blocks")
            }

            fn visit_map<M: serde::de::MapAccess<'de>>(
                self,
                mut map: M,
            ) -> Result<Blocks, M::Error> {
                let mut blocks = BTreeMap::new();
                while let Some((header, block)) = map.next_entry::<String, Block>()? {
                    if blocks.contains_key(&header) {
                        return Err(serde::de::Error::custom(format!(
                            "two blocks for \"{header}\""
                        )));
                    }
                    blocks.insert(header, block);
                }
                Ok(Blocks(blocks))
            }
        }
        deserializer.deserialize_map(Visitor)
    }
}

/// Parse a yarn berry (v2+) lockfile's pre-read contents.
///
/// Public entry point is [`parse`]; this function is split out so we
/// don't re-read the file just to peek for the `__metadata:` marker.
pub(super) fn parse_berry_str(
    path: &Path,
    content: &str,
    manifest: &aube_manifest::PackageJson,
) -> Result<LockfileGraph, Error> {
    let content = explicit_long_headers(content);
    let Blocks(mut blocks) = yaml_serde::from_str(&content)
        .map_err(|e| Error::parse_yaml_err(path, content.to_string(), &e))?;

    // Validate `__metadata.version` — berry has been at major
    // version 3 since yarn 2, 6 from yarn 3.x, and 8 from yarn 4.x.
    // We accept any value >= 3; the shape we care about (block
    // headers, `resolution:` / `checksum:`) hasn't changed across
    // those versions.
    let meta_version = blocks
        .remove("__metadata")
        .and_then(|meta| meta.version?.parse::<u64>().ok())
        .unwrap_or(0);
    if meta_version < 3 {
        return Err(Error::parse(
            path,
            format!(
                "yarn berry lockfile has unexpected __metadata.version: {meta_version} (expected >= 3)"
            ),
        ));
    }

    // First pass: walk every top-level block, turning each into a
    // `LockedPackage` keyed by canonical `name@version` and recording
    // every header-spec → dep_path mapping for the second pass.
    let mut spec_to_dep_path: BTreeMap<String, String> = BTreeMap::new();
    // A local block's header carries a `::locator=…` qualifier naming the
    // workspace or package that declared it (`is-odd@file:./local.tgz::locator=app%40workspace%3A.`
    // for `is-odd: file:./local.tgz` in the root), which the range in a
    // manifest, a `resolutions` entry or a dependency edge lacks. Keyed by
    // the unqualified descriptor and the declaring workspace's directory, since
    // two workspaces can each depend on their own `file:./x.tgz`; the
    // unqualified descriptor alone is registered too, after the first pass,
    // when it names a single package.
    let mut local_by_workspace: BTreeMap<(String, String), String> = BTreeMap::new();
    let mut unqualified_local: BTreeMap<String, Option<String>> = BTreeMap::new();
    // The same descriptors keyed by their full declaring locator, which for a
    // `file:` edge inside a local package is that package's `resolution:`.
    let mut local_by_locator: BTreeMap<(String, String), String> = BTreeMap::new();
    let mut resolution_of: BTreeMap<String, String> = BTreeMap::new();
    // Every workspace, by the dep_path its descriptors resolve to.
    let mut workspace_dirs: BTreeMap<String, PathBuf> = BTreeMap::new();
    let mut packages: BTreeMap<String, LockedPackage> = BTreeMap::new();
    // The files of each patched package, in the order in which Yarn applies them.
    let mut patches: BTreeMap<String, Vec<String>> = BTreeMap::new();
    // Under `strict_unsupported_source` (nub), a block whose protocol the
    // reader can't resolve is RECORDED here (keyed by every header spec that
    // resolves to it) instead of being silently dropped, so the edge sites
    // below can raise an eager fatal for a non-optional consumer / warn+skip
    // an optional one. Empty (and inert) for standalone aube, which keeps the
    // warn+drop default.
    let strict = aube_util::embedder().strict_unsupported_source;
    let mut unsupported: BTreeMap<String, crate::UnsupportedSpec> = BTreeMap::new();
    let mut skipped_optional: BTreeMap<String, BTreeMap<String, String>> = BTreeMap::new();
    // Transitive dep values written into each `LockedPackage` in this
    // pass are the raw header specs (e.g. `"foo@npm:^2.0.0"`); the
    // second pass collapses them down to dep_paths.

    // Discover the workspace members from disk, mirroring the classic reader
    // (#154). Berry DOES record a `@name@workspace:<path>` block per member, but
    // it merges each member's `dependencies` + `devDependencies` into one block
    // field — so the dev/prod split is unrecoverable from the lockfile. Reading
    // the member manifests instead keeps the split exact and reuses the same
    // resolution path as the root importer. `member_versions` (name → on-disk
    // version) keys every member's dep_path.
    let project_dir = path.parent().unwrap_or_else(|| Path::new("."));
    let extensions = aube_manifest::yarn_package_extensions(project_dir);
    let database = database_dependencies();
    // What the database adds to a package, by dep_path, as raw header specs.
    let mut database_deps: BTreeMap<String, BTreeMap<String, String>> = BTreeMap::new();
    let root = extended_project(manifest, &extensions);
    let manifest = root.as_ref().unwrap_or(manifest);
    let mut member_versions: BTreeMap<String, String> = BTreeMap::new();
    let mut member_manifests: Vec<(String, aube_manifest::PackageJson)> = Vec::new();
    let workspaces = manifest.workspaces.as_ref();
    let patterns = workspaces.map(|it| it.patterns().to_vec());
    let matching = aube_workspace::packages_matching_in_turn;
    for member_dir in super::discover_workspace_members(project_dir, patterns, matching) {
        let member_pj_path = project_dir.join(&member_dir).join("package.json");
        let Ok(member_pj) = aube_manifest::PackageJson::from_path(&member_pj_path) else {
            continue;
        };
        if let Some(name) = &member_pj.name {
            member_versions.insert(
                name.clone(),
                member_pj.version.clone().unwrap_or_else(|| "0.0.0".into()),
            );
        }
        let member_pj = extended_project(&member_pj, &extensions).unwrap_or(member_pj);
        member_manifests.push((member_dir, member_pj));
    }

    for (key, block) in blocks {
        let key_str = key.as_str();
        if key_str.starts_with("__") {
            continue;
        }

        let specs = split_berry_header(key_str);
        if specs.is_empty() {
            continue;
        }

        let version = block.version.ok_or_else(|| {
            Error::parse(path, format!("yarn berry block '{key_str}' has no version"))
        })?;
        let resolution = block.resolution.as_deref().ok_or_else(|| {
            Error::parse(
                path,
                format!("yarn berry block '{key_str}' has no resolution"),
            )
        })?;
        let malformed = || {
            Error::parse(
                path,
                format!("yarn berry block '{key_str}' has malformed resolution '{resolution}'"),
            )
        };
        let declared_in = specs
            .iter()
            .find_map(|spec| spec_locator(spec))
            .and_then(|locator| locator_dir(&locator));
        // A patched package comes from where the package that Yarn patched does.
        let Unpatched { source, files } =
            unpatched(resolution, declared_in.as_deref().unwrap_or(".")).ok_or_else(malformed)?;
        let (res_name, res_protocol, res_body) = parse_berry_spec(&source).ok_or_else(malformed)?;
        let is_patched_by_yarn_alone = files.is_empty() && source != resolution;

        // Yarn reads a local path relative to the workspace or package that declared
        // it; aube reads it from the project root, so rebase it.
        let base_dir = spec_locator(&source)
            .and_then(|locator| locator_dir(&locator))
            .or(declared_in);
        let local_path = || {
            let path = Path::new(path_of(res_body));
            rebase_on_workspace(base_dir.as_deref().unwrap_or("."), path)
        };

        let mut reject = |protocol: &str| {
            if !strict {
                tracing::warn!(
                    code = aube_codes::warnings::WARN_AUBE_YARN_BERRY_UNSUPPORTED,
                    "yarn berry unrecognized protocol '{}' in block '{}' — entry skipped",
                    protocol,
                    key_str,
                );
                return;
            }
            // Record the unresolvable block under each of its header specs so a
            // non-optional consumer raises a fatal (and an optional one a warn) at the
            // edge sites below, rather than silently vanishing from the graph.
            for spec in specs
                .iter()
                .flat_map(|spec| with_and_without_qualifiers(spec))
            {
                let block = crate::UnsupportedSpec {
                    name: res_name.to_string(),
                    key: resolution.to_string(),
                    protocol: protocol.to_string(),
                };
                unsupported.insert(spec.to_string(), block);
            }
        };

        // Map the resolution protocol onto aube's data model. `npm:` is
        // the default and the only thing with a conventional
        // `name@version` dep_path; everything else is a non-registry
        // source the linker needs to materialize differently.
        let local_source = match res_protocol {
            "npm" => None,
            // The patch would change the folder itself, which is the project's own. Yarn
            // leaves a link to nowhere.
            "workspace" | "portal" | "link" if !files.is_empty() => {
                reject(&format!("patch:{res_protocol}"));
                continue;
            }
            "workspace" => {
                // Workspace blocks are importers, not packages: the root
                // (`name@workspace:.`) and every member (`name@workspace:pkgs/x`).
                // We never emit them as `LockedPackage` entries — the root
                // and member importers are rebuilt from their on-disk
                // `package.json` manifests below (mirroring the classic reader,
                // #154), resolving each declared range against the specs
                // recorded here. Recording every workspace descriptor (both
                // `@x/a@workspace:*` and `@x/a@workspace:packages/a` from a
                // multi-spec header) is what lets an inter-member `workspace:*`
                // dep resolve to its sibling's dep_path.
                // Every workspace block's `version` is `0.0.0-use.local`;
                // the member's own manifest has the one its importers and
                // the sibling fallback below key on.
                //
                // One that is no longer a member stands for nothing, so what
                // depends on it is missing from the lockfile, as for Yarn. The same
                // goes for a range that its version has left.
                let (version, declared) = match member_versions.get(res_name) {
                    Some(version) => (version, Some(version)),
                    None if res_body == "." => (&version, manifest.version.as_ref()),
                    None => continue,
                };
                let declared = declared.map_or("0.0.0", String::as_str);
                let dep_path = format!("{res_name}@{version}");
                for spec in &specs {
                    let range = spec
                        .strip_prefix(res_name)
                        .and_then(|it| it.strip_prefix('@'));
                    if range.and_then(|range| workspace_accepts(declared, range)) != Some(false) {
                        spec_to_dep_path.insert(spec.clone(), dep_path.clone());
                    }
                }
                workspace_dirs.insert(dep_path, PathBuf::from(res_body));
                continue;
            }
            "portal" => Some(LocalSource::Portal(local_path())),
            "exec" => Some(LocalSource::Exec(local_path())),
            "file" => Some(file_protocol_source(res_body)),
            "link" => Some(LocalSource::Link(local_path())),
            // Plain HTTP(S) tarball or git-over-HTTPS: berry records
            // the full URL in the spec, which `parse_berry_spec` split
            // into `res_protocol = "https"` and `res_body =
            // "//host/path..."`. Glue them back together with
            // `<protocol>:<body>` to get the original URL, then let
            // `classify_remote` pick tarball vs git based on `.git`
            // in the URL.
            "http" | "https" => {
                let url = format!("{res_protocol}:{res_body}");
                classify_remote(&url)
            }
            // Git via a non-HTTP transport. Covers `git:`, `ssh:`, and
            // the compound `git+ssh:` / `git+https:` / `git+file:`
            // variants berry emits for git deps whose commit is pinned
            // after `#`. Rejoin `<protocol>:<body>` into the full URL
            // the linker will hand to `git clone`.
            p if p == "git" || p == "ssh" || p.starts_with("git+") || p.starts_with("ssh+") => {
                Some(git_source_from_url(&format!("{res_protocol}:{res_body}")))
            }
            // `git@example.com:acme/foo.git`, whose colon is no protocol's.
            _ => match scp_as_ssh_url(&format!("{res_protocol}:{res_body}")) {
                Some(url) => Some(git_source_from_url(&url)),
                None => {
                    reject(res_protocol);
                    continue;
                }
            },
        };

        // Canonical dep_path: `name@version` for registry packages,
        // whatever `LocalSource::dep_path` returns for non-registry ones.
        // Berry always pairs registry and local deps by `name@version`
        // at the graph layer, so duplicate names with the same version
        // but different protocols collapse — same as the classic writer.
        let local_source = match (local_source, base_dir.as_deref()) {
            (Some(LocalSource::Tarball(p)), Some(dir)) if res_protocol == "file" => {
                Some(LocalSource::Tarball(rebase_on_workspace(dir, &p)))
            }
            (Some(LocalSource::Directory(p)), Some(dir)) if res_protocol == "file" => {
                Some(LocalSource::Directory(rebase_on_workspace(dir, &p)))
            }
            (other, _) => other,
        };
        let dep_path = match &local_source {
            Some(src) => src.dep_path(res_name),
            None => format!("{res_name}@{version}"),
        };
        if is_patched_by_yarn_alone {
            tracing::warn!(
                code = aube_codes::warnings::WARN_AUBE_YARN_BERRY_UNSUPPORTED,
                "yarn berry patch protocol in block '{}' is not supported — entry skipped",
                key_str,
            );
            // Yarn locks the package it patches as well, so whatever asks for the
            // patched one gets that.
            for spec in specs
                .iter()
                .flat_map(|spec| with_and_without_qualifiers(spec))
            {
                spec_to_dep_path.insert(spec.to_string(), dep_path.clone());
            }
            continue;
        }
        if !files.is_empty() {
            let known = patches.entry(format!("{res_name}@{version}")).or_default();
            // yarn.lock has each layer of a patched patch as a package too.
            if files.starts_with(known) {
                *known = files;
            } else if !known.starts_with(&files) {
                let [known, files] = [known, &files].map(|files| files.join("`, `"));
                return Err(Error::parse(
                    path,
                    format!(
                        "`{res_name}@{version}` is patched in two ways, with `{known}` and with `{files}`, and only one copy of it can be installed"
                    ),
                ));
            }
        }
        resolution_of.insert(dep_path.clone(), resolution.to_string());

        for spec in &specs {
            spec_to_dep_path.insert(spec.clone(), dep_path.clone());
            // A `patch:` block header carries `::locator=…` (and sometimes
            // `::version=…&hash=…`) qualifiers that a resolution's patch value
            // and a transitive patch edge do NOT — yarn appends them when it
            // writes the lock. Register the qualifier-stripped descriptor too,
            // or a `resolutions: {pkg: "patch:pkg@<ver>#./.yarn/patches/…"}`
            // pin (or a transitive edge to the patched package) misses the
            // suffixed header and the patched package silently drops from the
            // importer (cal.com's `libphonenumber-js` absent at `apps/web`).
            // The base encoding (`npm%3A` vs bare) is preserved verbatim from
            // the resolution value into the header, so a plain prefix strip
            // matches without any URL-decoding.
            if let Some((stripped, _)) = spec.split_once("::") {
                if stripped.contains("@patch:") {
                    spec_to_dep_path.insert(stripped.to_string(), dep_path.clone());
                } else if local_source.is_some() {
                    if let Some(locator) = spec_locator(spec) {
                        if let Some(dir) = workspace_dir(&locator) {
                            local_by_workspace
                                .insert((stripped.to_string(), dir), dep_path.clone());
                        }
                        local_by_locator.insert((stripped.to_string(), locator), dep_path.clone());
                    }
                    unqualified_local
                        .entry(stripped.to_string())
                        .and_modify(|seen| {
                            if seen.as_ref() != Some(&dep_path) {
                                *seen = None;
                            }
                        })
                        .or_insert_with(|| Some(dep_path.clone()));
                }
            }
        }

        let yarn_archive_url = match res_protocol {
            "npm" => qualifier(&source, "__archiveUrl"),
            _ => None,
        };

        // Transitive deps: `name: "protocol:range"`. We store the raw
        // header-style spec (`name@protocol:range`) and rewrite to a
        // dep_path in pass two.
        // Yarn writes a package's optional dependencies under
        // `dependencies:`, flagged `optional: true` in `dependenciesMeta`;
        // split them back out so platform filtering can prune them.
        let mut raw_deps = block.dependencies;
        let mut optional_deps = block.optional_dependencies;
        for (name, _) in block.dependencies_meta.iter().filter(|(_, m)| m.optional) {
            if let Some((name, range)) = raw_deps.remove_entry(name) {
                optional_deps.insert(name, range);
            }
        }
        let mut peer_deps = block.peer_dependencies;
        let mut peer_deps_meta: BTreeMap<String, crate::PeerDepMeta> = block
            .peer_dependencies_meta
            .into_iter()
            .map(|(name, DepMeta { optional })| (name, crate::PeerDepMeta { optional }))
            .collect();
        for (range, added) in database.get(res_name).into_iter().flatten() {
            if !is_in_range(&version, range) {
                continue;
            }
            for (name, range) in *added {
                if !raw_deps.contains_key(name)
                    && !optional_deps.contains_key(name)
                    && let Some(range) = range.as_str()
                {
                    let deps = database_deps.entry(dep_path.clone()).or_default();
                    deps.entry(name.clone())
                        .or_insert_with(|| format!("{name}@{range}"));
                }
            }
        }
        // Yarn locks each package as it was published and applies the project's
        // `packageExtensions` when it reads the block back. A dependency one adds
        // is locked under its own descriptor, or the lockfile is out of date.
        for (_, extension) in extensions
            .iter()
            .filter(|(selector, _)| selects(selector, res_name, &version))
        {
            for (name, range) in &extension.dependencies {
                if !raw_deps.contains_key(name) && !optional_deps.contains_key(name) {
                    raw_deps.insert(name.clone(), range.clone());
                }
            }
            for (name, range) in &extension.peer_dependencies {
                peer_deps
                    .entry(name.clone())
                    .or_insert_with(|| range.clone());
            }
            for (name, aube_manifest::YarnPeerMeta { optional }) in
                &extension.peer_dependencies_meta
            {
                let optional = *optional;
                peer_deps_meta.insert(name.clone(), crate::PeerDepMeta { optional });
            }
        }
        let (os, cpu, libc) = block
            .conditions
            .as_deref()
            .map(parse_conditions)
            .unwrap_or_default();

        // The ranges as the package declares them. Yarn 4 puts its default
        // protocol before each (`npm:^1.0.0`), which only yarn tells from an
        // alias (`npm:other@^1.0.0`).
        let mut declared: BTreeMap<String, String> = BTreeMap::new();
        for (n, v) in raw_deps.iter().chain(optional_deps.iter()) {
            let range = v.strip_prefix("npm:");
            let range = range.filter(|it| aube_util::pkg::split_name_spec(it).1.is_none());
            declared.insert(n.clone(), range.unwrap_or(v).to_string());
        }

        let raw_deps_specs: BTreeMap<String, String> = raw_deps
            .into_iter()
            .map(|(n, v)| (n.clone(), format!("{n}@{v}")))
            .collect();
        let optional_deps_specs: BTreeMap<String, String> = optional_deps
            .into_iter()
            .map(|(n, v)| (n.clone(), format!("{n}@{v}")))
            .collect();

        if !packages.contains_key(&dep_path) {
            packages.insert(
                dep_path.clone(),
                LockedPackage {
                    name: res_name.to_string(),
                    version: version.clone(),
                    version_unrecorded: super::stands_in_for_a_version(
                        local_source.as_ref(),
                        &version,
                    ),
                    integrity: None,
                    yarn_checksum: block.checksum,
                    yarn_archive_url,
                    dependencies: raw_deps_specs,
                    optional_dependencies: optional_deps_specs,
                    os,
                    cpu,
                    libc,
                    peer_dependencies: peer_deps,
                    peer_dependencies_meta: peer_deps_meta,
                    dep_path: dep_path.clone(),
                    local_source,
                    declared_dependencies: declared,
                    declared_dependencies_known: true,
                    ..Default::default()
                },
            );
        }
    }

    // A root `resolutions` entry rewrites the descriptor yarn writes
    // to the lockfile, so the block is keyed by the *resolved* range,
    // not the manifest range. With `resolutions: {"@types/node":
    // "18.x"}` and a manifest range of `^18.14`, yarn.lock holds only
    // `@types/node@npm:18.x`; matching the raw range misses and the dep
    // is silently dropped. Applied to direct deps in `push_direct` below
    // AND to transitive edges in the second pass (a `resolutions` pin
    // rewrites a TRANSITIVE descriptor's block key too — cal.com pins
    // `picomatch@^2.3.1` to `2.3.2`, so micromatch's `picomatch@^2.3.1`
    // edge misses the `picomatch@npm:2.3.2` block and drops the whole
    // subtree). `overrides_map` collects yarn `resolutions` (alongside
    // npm/pnpm overrides, harmless here); `override_match` handles both
    // bare-name (`@types/node`) and descriptor-keyed (`lru-cache@^10.0.1`)
    // resolution keys.
    let resolution_rules = aube_util::overrides::compile(&manifest.overrides_map());
    // Yarn's own `resolutions`, in declaration order: the first rule that
    // matches wins, and a `parent/name` rule matches a dependency declared
    // by `parent`, which `override_match` has no notion of at this level.
    let yarn_resolutions: Vec<(String, String)> = match manifest.extra.get("resolutions") {
        Some(serde_json::Value::Object(map)) => map
            .iter()
            .filter_map(|(k, v)| Some((k.clone(), v.as_str()?.to_string())))
            .collect(),
        _ => Vec::new(),
    };
    // Yarn keys a package by the range its `catalog:` reference names and records
    // the reference only in the project's own block.
    let catalogs = aube_manifest::workspace::YarnCatalogs::load(project_dir);
    // The ranges to look an edge up under, likeliest first. Every edge, a
    // manifest's or a package's, goes through this. Where one of `resolutions` is for
    // the edge, that alone says what Yarn locked it under: an entry for the declared
    // range is some other package's, or from before the project had this resolution.
    let ranges = |from: Option<(&str, &str)>, name: &str, range: &str| {
        let resolution = yarn_resolution(&yarn_resolutions, from, name, range);
        let ranges = match &resolution {
            Some((_, target)) => vec![target.clone()],
            None => {
                let semver = range.strip_prefix("npm:").unwrap_or(range);
                let other_override =
                    crate::override_match::apply_by_lower_bound(&resolution_rules, name, semver);
                let other_override = other_override.map(str::to_string);
                [range.to_string()]
                    .into_iter()
                    .chain(other_override)
                    .collect()
            }
        };
        let ranges: Vec<String> = ranges
            .into_iter()
            .flat_map(|range| [catalogs.range(&range, name).cloned(), Some(range)])
            .flatten()
            .collect();
        (resolution, ranges)
    };
    let mut unlocked: Vec<UnlockedResolution> = Vec::new();
    for (spec, dep_path) in unqualified_local {
        if let Some(dep_path) = dep_path {
            spec_to_dep_path.entry(spec).or_insert(dep_path);
        }
    }

    // Second pass: resolve raw header specs on each package's
    // `dependencies` / `optional_dependencies` map to canonical dep_paths.
    // Edge values are dep_path tails (`6.0.0`, not `is-number@6.0.0`), the
    // convention the isolated linker builds sibling links from. An npm alias
    // edge (`string-width-cjs: npm:string-width@^4.2.0`) lands on the real
    // package's block, which yarn keys by its real name; like the npm and
    // classic readers, it gets an alias-keyed package (`string-width-cjs@4.2.3`,
    // `alias_of: string-width`) for the edge to name.
    let mut aliases: BTreeMap<String, (String, String)> = BTreeMap::new();
    let mut links: BTreeMap<String, LockedPackage> = BTreeMap::new();
    let mut tail = |name: &str, target: &str| -> String {
        // A published package can depend on one of the project's workspaces.
        // That has no package to name, so it is the link the pnpm reader
        // builds for the same edge.
        if let Some(dir) = workspace_dirs.get(target) {
            let link = super::workspace_link_package(name, dir);
            let tail = crate::npm::dep_path_tail(name, &link.dep_path).to_string();
            links.insert(link.dep_path.clone(), link);
            return tail;
        }
        if let Some(rest) = target.strip_prefix(name).and_then(|r| r.strip_prefix('@')) {
            return rest.to_string();
        }
        match packages.get(target) {
            Some(real) if real.local_source.is_none() => {
                aliases.insert(
                    format!("{name}@{}", real.version),
                    (target.to_string(), name.to_string()),
                );
                real.version.clone()
            }
            _ => target.to_string(),
        }
    };
    let mut resolved_deps: BTreeMap<String, BTreeMap<String, String>> = BTreeMap::new();
    let mut resolved_opts: BTreeMap<String, BTreeMap<String, String>> = BTreeMap::new();
    for (dep_path, pkg) in &packages {
        let from_database = database_deps.get(dep_path);
        let mut resolve = |raw: &BTreeMap<String, String>,
                           optional: bool|
         -> Result<BTreeMap<String, String>, Error> {
            let mut out = BTreeMap::new();
            for (name, raw_spec) in raw {
                let declared = raw_spec
                    .strip_prefix(&format!("{name}@"))
                    .unwrap_or(raw_spec);
                let declarer = pkg.registry_name();
                let reference = resolution_of
                    .get(dep_path)
                    .and_then(|res| res.strip_prefix(&format!("{declarer}@")))
                    .unwrap_or(&pkg.version);
                let (resolution, ranges) = ranges(Some((declarer, reference)), name, declared);
                if resolution.is_none()
                    && let Some(target) = resolution_of.get(dep_path).and_then(|res| {
                        local_by_locator.get(&(local_descriptor(name, declared), res.clone()))
                    })
                {
                    out.insert(name.clone(), tail(name, target));
                    continue;
                }
                let mut target = None;
                let mut is_unsupported = false;
                for candidate in ranges
                    .iter()
                    .flat_map(|range| berry_spec_candidates(name, range))
                {
                    is_unsupported |= unsupported.contains_key(&candidate);
                    target = crate::resolve_dep_spec(
                        &candidate,
                        optional,
                        &spec_to_dep_path,
                        &unsupported,
                        path,
                    )?;
                    if target.is_some() {
                        break;
                    }
                }
                if target.is_none()
                    && !is_unsupported
                    && let Some((entry, range)) = resolution
                    && !from_database.is_some_and(|added| added.contains_key(name))
                {
                    let unlocked = unlocked_resolution(&mut unlocked, Some(entry), name, &range);
                    unlocked.packages.insert(dep_path.clone());
                }
                match target {
                    Some(target) => {
                        out.insert(name.clone(), tail(name, &target));
                    }
                    // Keep the edge, pointing at nothing, as every reader
                    // does, so `check_required_entries` reports it.
                    None if !optional => {
                        out.insert(name.clone(), declared.to_string());
                    }
                    None => {}
                }
            }
            Ok(out)
        };
        let mut deps = resolve(&pkg.dependencies, false)?;
        // The database comes before the project's own extensions. It differs between
        // releases of Yarn, so an entry whose dependency isn't locked isn't in this one's.
        if let Some(added) = from_database {
            deps.extend(resolve(added, true)?);
        }
        resolved_deps.insert(dep_path.clone(), deps);
        resolved_opts.insert(dep_path.clone(), resolve(&pkg.optional_dependencies, true)?);
    }
    // Active optional edges are mirrored into `dependencies`, as the npm,
    // pnpm and classic readers do, so the linker walks them.
    for (dep_path, mut deps) in resolved_deps {
        if let Some(pkg) = packages.get_mut(&dep_path) {
            let opts = resolved_opts.remove(&dep_path).unwrap_or_default();
            deps.extend(opts.iter().map(|(n, v)| (n.clone(), v.clone())));
            pkg.dependencies = deps;
            pkg.optional_dependencies = opts;
        }
    }
    for (alias_key, (target, alias_name)) in aliases {
        if packages.contains_key(&alias_key) {
            continue;
        }
        let Some(mut alias) = packages.get(&target).cloned() else {
            continue;
        };
        alias.alias_of = Some(alias.registry_name().to_string());
        alias.name = alias_name;
        alias.dep_path = alias_key.clone();
        packages.insert(alias_key, alias);
    }
    packages.extend(links);

    // A dep on a workspace SIBLING binds to the local member. Berry usually
    // records the sibling's `workspace:*` descriptor in `spec_to_dep_path`
    // (tried first below), but a bare-semver ref to a member has no such spec,
    // so fall back to matching the member's on-disk version. The emitted `dep_path`
    // (`name@version`) has NO `packages` entry, the convention the linker keys
    // on to symlink the sibling dir.
    let workspace_link = |name: &str, range: &str| -> Option<String> {
        let version = member_versions.get(name)?;
        let by_path = range.starts_with("link:") || range.starts_with("portal:");
        let binds = by_path || workspace_accepts(version, range) == Some(true);
        binds.then(|| format!("{name}@{version}"))
    };

    // Build one importer's direct deps from a manifest, using the yarn berry
    // convention that a range `"^1.0.0"` maps to the spec `"name@npm:^1.0.0"`. A
    // range already carrying a protocol (`workspace:*`, `file:./pkgs/foo`) is a
    // valid spec suffix and tried verbatim first. `importer` keys the skipped-
    // optional map; a resolved miss falls back to a workspace-sibling link.
    let push_direct = |name: &str,
                       range: &str,
                       dep_type: DepType,
                       (importer, from): (&str, Option<(&str, &str)>),
                       into: &mut Vec<DirectDep>,
                       skipped: &mut BTreeMap<String, BTreeMap<String, String>>,
                       unlocked: &mut Vec<UnlockedResolution>|
     -> Result<(), Error> {
        let (resolution, ranges) = ranges(from, name, range);
        let workspace = importer.replace('\\', "/");
        if let Some(dep_path) = ranges
            .iter()
            .find_map(|r| local_by_workspace.get(&(local_descriptor(name, r), workspace.clone())))
        {
            into.push(DirectDep {
                name: name.to_string(),
                dep_path: dep_path.clone(),
                dep_type,
                specifier: None,
            });
            return Ok(());
        }
        let candidates = ranges.iter().flat_map(|r| berry_spec_candidates(name, r));
        let optional = matches!(dep_type, DepType::Optional);
        for candidate in candidates {
            // `resolve_dep_spec`: `Some(dep_path)` when the candidate resolves;
            // `Err` for a NON-optional unsupported source (the eager fatal);
            // `None` for a genuine miss OR an optional unsupported source
            // (already warned inside the helper).
            if let Some(dep_path) = crate::resolve_dep_spec(
                &candidate,
                optional,
                &spec_to_dep_path,
                &unsupported,
                path,
            )? {
                into.push(DirectDep {
                    name: name.to_string(),
                    dep_path,
                    dep_type,
                    specifier: None,
                });
                return Ok(());
            }
            // An optional unsupported candidate was warned + skipped by the
            // helper; record it as a consciously-skipped optional so a frozen
            // install's drift check tolerates the absent dep, exactly like a
            // platform-filtered optional (drift.rs `skipped_optional_dependencies`).
            if optional && unsupported.contains_key(&candidate) {
                skipped
                    .entry(importer.to_string())
                    .or_default()
                    .insert(name.to_string(), range.to_string());
                return Ok(());
            }
        }
        let asked = resolution.as_ref().map_or(range, |(_, target)| target);
        if let Some(dep_path) = workspace_link(name, asked) {
            into.push(DirectDep {
                name: name.to_string(),
                dep_path,
                dep_type,
                specifier: None,
            });
        } else if let Some((entry, range)) = resolution {
            let unlocked = unlocked_resolution(unlocked, Some(entry), name, &range);
            unlocked.projects.insert(importer.to_string());
        }
        Ok(())
    };

    // The direct deps of one manifest (root or member), each declared name
    // once, from the section and under the range Yarn installs it from.
    let no_ignored = std::collections::BTreeSet::new();
    let mut build_importer = |importer: &str,
                              pj: &aube_manifest::PackageJson,
                              skipped: &mut BTreeMap<String, BTreeMap<String, String>>|
     -> Result<Vec<DirectDep>, Error> {
        let mut out: Vec<DirectDep> = Vec::new();
        let reference = format!("workspace:{}", importer.replace('\\', "/"));
        let owner = (
            importer,
            pj.name.as_deref().map(|n| (n, reference.as_str())),
        );
        let declared = crate::declared_dependencies(
            pj,
            &no_ignored,
            crate::SectionPrecedence::YarnBerry,
            |_| false,
        );
        for dep in declared {
            let dep_type = dep.dep_type;
            let unlocked = &mut unlocked;
            push_direct(
                dep.name, dep.range, dep_type, owner, &mut out, skipped, unlocked,
            )?;
        }
        Ok(out)
    };

    let mut importers = BTreeMap::new();
    let root = build_importer(".", manifest, &mut skipped_optional)?;
    importers.insert(".".to_string(), root);

    // Reconstruct each workspace-member importer from its on-disk manifest.
    // Without this, a frozen install off a berry yarn.lock links only the root
    // and silently skips every member (the cal.com 114-workspace bug: exit 0,
    // members absent).
    for (member_dir, member_pj) in &member_manifests {
        let member_direct = build_importer(member_dir, member_pj, &mut skipped_optional)?;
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
                false,
            );
            (dir, peers)
        })
        .collect();
    for (dir, peers) in peers {
        if let Some(direct) = importers.get_mut(&dir) {
            direct.extend(peers);
        }
    }

    // A direct npm alias (`choice: npm:is-odd@1.0.0`) resolves to the real
    // package's block as well; point it at an alias-keyed package, as the
    // transitive edges above are, so the linker installs it under its alias. One of
    // a workspace is a link to its folder: the linker finds a sibling by its own name.
    for deps in importers.values_mut() {
        for dep in deps.iter_mut() {
            let own_name = dep.dep_path.strip_prefix(dep.name.as_str());
            if let Some(dir) = workspace_dirs.get(&dep.dep_path)
                && !own_name.is_some_and(|version| version.starts_with('@'))
            {
                let link = super::workspace_link_package(&dep.name, dir);
                dep.dep_path.clone_from(&link.dep_path);
                packages.insert(link.dep_path.clone(), link);
                continue;
            }
            let Some(real) = packages.get(&dep.dep_path) else {
                continue;
            };
            if real.local_source.is_some() || real.name == dep.name {
                continue;
            }
            let key = format!("{}@{}", dep.name, real.version);
            match packages.get(&key) {
                Some(existing) if existing.registry_name() != real.registry_name() => continue,
                Some(_) => {}
                None => {
                    let mut alias = real.clone();
                    alias.alias_of = Some(alias.registry_name().to_string());
                    alias.name = dep.name.clone();
                    alias.dep_path = key.clone();
                    packages.insert(key.clone(), alias);
                }
            }
            dep.dep_path = key;
        }
    }

    // Other formats record the entries the projects use. Yarn's doesn't, so a
    // conversion takes them from here.
    let mut used_catalogs: BTreeMap<String, BTreeMap<String, crate::CatalogEntry>> =
        BTreeMap::new();
    let manifests = std::iter::once((".", manifest))
        .chain(member_manifests.iter().map(|(dir, pj)| (dir.as_str(), pj)));
    for (dir, pj) in manifests {
        let declared = crate::declared_dependencies(
            pj,
            &no_ignored,
            crate::SectionPrecedence::YarnBerry,
            |_| false,
        );
        for crate::Declaration { name, range, .. } in declared {
            let Some(catalog) = aube_util::pkg::catalog_name(range) else {
                continue;
            };
            let Some(specifier) = catalogs.range(range, name) else {
                continue;
            };
            // The graph has one default catalog, which can't hold both ranges.
            if catalogs.split_defaults().any(|(split, ..)| split == name) {
                continue;
            }
            let mut direct = importers[dir].iter().filter(|dep| dep.name == *name);
            let Some(locked) = direct.next().and_then(|dep| packages.get(&dep.dep_path)) else {
                continue;
            };
            let entry = crate::CatalogEntry {
                specifier: specifier.clone(),
                version: locked.version.clone(),
            };
            let entries = used_catalogs.entry(catalog.to_string()).or_default();
            entries.entry(name.clone()).or_insert(entry);
        }
    }

    let mut patched_dependencies = BTreeMap::new();
    let mut stacked_patches = BTreeMap::new();
    for (package, mut files) in patches {
        patched_dependencies.insert(package.clone(), files.remove(0));
        if !files.is_empty() {
            stacked_patches.insert(package, files);
        }
    }

    Ok(LockfileGraph {
        importers,
        packages,
        catalogs: used_catalogs,
        patched_dependencies,
        stacked_patches,
        unlocked_resolutions: unlocked,
        skipped_optional_dependencies: skipped_optional,
        ..Default::default()
    })
}

/// YAML caps an implicit key at 1024 characters and yarn's own reader does not:
/// storybook 6.5's lockfile heads one block with a 1112-character list of
/// `resolve@patch:` descriptors. Such a header is spelled as an explicit `? key`,
/// which has no limit.
fn explicit_long_headers(content: &str) -> std::borrow::Cow<'_, str> {
    const LIMIT: usize = 1024;
    let long = |line: &str| line.len() > LIMIT && !line.starts_with([' ', '#']);
    if !content.lines().any(long) {
        return std::borrow::Cow::Borrowed(content);
    }
    let mut out = String::with_capacity(content.len() + 64);
    for line in content.split_inclusive('\n') {
        let text = line.trim_end_matches(['\n', '\r']);
        match text.strip_suffix(':') {
            Some(key) if long(text) => {
                out.push_str("? ");
                out.push_str(key);
                out.push_str("\n:\n");
            }
            _ => out.push_str(line),
        }
    }
    std::borrow::Cow::Owned(out)
}

/// Split a berry block header like `"foo@npm:^1.0.0, foo@npm:^2.0.0"`
/// into its descriptors as yarn does, on `/ *, */`: a space beside a comma
/// separates, and any other is part of the range. A published manifest's
/// `"p-limit": "^3.1.0 "` is locked as `p-limit@npm:^3.1.0 ` and named that
/// way in the dependent's block, so trimming it would orphan the edge.
pub(super) fn split_berry_header(header: &str) -> Vec<String> {
    let parts: Vec<&str> = header.split(',').collect();
    let last = parts.len() - 1;
    parts
        .iter()
        .enumerate()
        .map(|(i, part)| {
            let part = if i > 0 {
                part.trim_start_matches(' ')
            } else {
                part
            };
            if i < last {
                part.trim_end_matches(' ')
            } else {
                part
            }
        })
        .filter(|s| !s.trim().is_empty())
        .map(str::to_string)
        .collect()
}

/// Parse a berry spec `<name>@<protocol>:<rest>` into its three parts.
/// Scoped names (`@scope/pkg`) are handled by skipping the leading `@`.
/// Returns `None` if the spec is malformed.
pub(super) fn parse_berry_spec(spec: &str) -> Option<(&str, &str, &str)> {
    let (name, after_at) = if let Some(rest) = spec.strip_prefix('@') {
        // Scoped: `@scope/pkg@<protocol>:<rest>` — find the second `@`.
        let slash = rest.find('/')?;
        let after_slash = &rest[slash + 1..];
        let at = after_slash.find('@')?;
        let full_name_len = 1 + slash + 1 + at;
        (&spec[..full_name_len], &spec[full_name_len + 1..])
    } else {
        let at = spec.find('@')?;
        (&spec[..at], &spec[at + 1..])
    };
    let colon = after_at.find(':')?;
    let protocol = &after_at[..colon];
    let body = &after_at[colon + 1..];
    Some((name, protocol, body))
}

/// Whether a workspace at `version` is in `range`, which Yarn asks again in every
/// install. `None` for text that is no range, such as the workspace's folder.
fn workspace_accepts(version: &str, range: &str) -> Option<bool> {
    let range = match range.strip_prefix("workspace:") {
        Some("" | "*" | "^" | "~") => return Some(true),
        Some(range) => range,
        None => range.strip_prefix("npm:").unwrap_or(range),
    };
    let is_range = range.is_empty() || aube_semver::parse_range(range).is_ok();
    is_range.then(|| super::version_satisfies(version, range))
}

/// The descriptors `name` with a declared `range` can be locked under: as
/// written, which covers a range with a protocol of its own (`workspace:*`,
/// `patch:…`), or with the `npm:` yarn adds to one without. A manifest omits it,
/// and so does a dependency inside a yarn 2 or 3 lockfile.
fn berry_spec_candidates(name: &str, range: &str) -> impl Iterator<Item = String> {
    let npm = (!range_has_protocol(range)).then(|| format!("{name}@npm:{range}"));
    [format!("{name}@{range}")].into_iter().chain(npm)
}

/// True when a manifest range carries a berry protocol prefix like
/// `npm:...`, `workspace:...`, `file:...`, `link:...`, `portal:...`,
/// `patch:...`, `exec:...`, `git:...`, `git+ssh:...`, `http:`,
/// `https:`. Used to decide whether to prepend `npm:` when building
/// the spec candidate.
pub(super) fn range_has_protocol(range: &str) -> bool {
    let Some(colon) = range.find(':') else {
        return false;
    };
    let head = &range[..colon];
    // Yarn berry's protocol heads are alphabetic with optional `+`
    // separators for compound transports (`git+ssh`, `git+https`,
    // `git+file`). Digits and other punctuation are not valid
    // protocol chars, which also rules out Windows drive letters
    // (single-letter heads are technically still valid protocols,
    // but yarn itself doesn't emit any and the `file:` spelling
    // handles those deps).
    !head.is_empty() && head.chars().all(|c| c.is_ascii_alphabetic() || c == '+')
}

/// A block's `conditions:` as npm-style `os`/`cpu`/`libc` lists. Yarn writes
/// one term per field, joined by `&` (`Manifest#getConditions`): `os=linux`,
/// `!os=linux` for a negation, and `(os=darwin | os=linux)` for several
/// values. Yarn evaluates a group as an OR, so a group holding one
/// negation excludes just that value (`(!os=linux | os=darwin)` reads as
/// `!linux`), and one that can never be false (`(!os=linux | !os=win32)`)
/// is left unconstrained rather than pruning a package yarn would install.
pub(super) fn parse_conditions(
    conditions: &str,
) -> (
    crate::PlatformList,
    crate::PlatformList,
    crate::PlatformList,
) {
    let (mut os, mut cpu, mut libc) = Default::default();
    for term in conditions.split('&') {
        let tokens: Vec<(bool, &str, &str)> = term
            .trim()
            .trim_start_matches('(')
            .trim_end_matches(')')
            .split('|')
            .filter_map(|token| {
                let token = token.trim();
                let (negated, token) = match token.strip_prefix('!') {
                    Some(rest) => (true, rest),
                    None => (false, token),
                };
                let (key, value) = token.split_once('=')?;
                Some((negated, key.trim(), value.trim()))
            })
            .collect();
        let negations: std::collections::BTreeSet<&str> = tokens
            .iter()
            .filter(|(negated, ..)| *negated)
            .map(|(_, _, value)| *value)
            .collect();
        let tokens = match negations.iter().next() {
            None => tokens,
            Some(_) if tokens.len() == 1 => tokens,
            Some(excluded)
                if negations.len() == 1
                    && tokens.iter().all(|(_, key, _)| *key == tokens[0].1)
                    && !tokens
                        .iter()
                        .any(|(negated, _, v)| !negated && v == excluded) =>
            {
                tokens
                    .into_iter()
                    .filter(|(negated, ..)| *negated)
                    .take(1)
                    .collect()
            }
            Some(_) => continue,
        };
        for (negated, key, value) in tokens {
            let list: &mut crate::PlatformList = match key {
                "os" => &mut os,
                "cpu" => &mut cpu,
                "libc" => &mut libc,
                _ => continue,
            };
            list.push(if negated {
                format!("!{value}")
            } else {
                value.to_string()
            });
        }
    }
    (os, cpu, libc)
}

/// The decoded `locator=` qualifier of a header spec or resolution
/// (`…::locator=app%40workspace%3Apackages%2Fapp` gives
/// `app@workspace:packages/app`).
fn spec_locator(spec: &str) -> Option<String> {
    qualifier(spec, "locator")
}

/// What `spec` has for `key` among the `::a=1&b=2` that Yarn puts behind one.
fn qualifier(spec: &str, key: &str) -> Option<String> {
    let (_, qualifiers) = spec.split_once("::")?;
    let mut pairs = qualifiers.split('&').filter_map(|it| it.split_once('='));
    percent_decode(pairs.find(|(name, _)| *name == key)?.1)
}

/// The `parent` and the `name@range` in `parent/name@range`, a key of Yarn's `resolutions`.
pub fn split_resolution(key: &str) -> (Option<&str>, &str) {
    // A scoped ident carries its own `/`: `@s/parent/name`, `@s/name`.
    let split = match key.strip_prefix('@') {
        Some(rest) => rest
            .find('/')
            .and_then(|i| rest[i + 1..].find('/').map(|j| i + j + 3)),
        None => key.find('/').map(|i| i + 1),
    };
    match split {
        Some(i) => (Some(&key[..i - 1]), &key[i..]),
        None => (None, key),
    }
}

/// Whether Yarn can read this key of `resolutions`: a name for the dependency, and one at most
/// for what declares it.
pub(super) fn is_resolution_key(key: &str) -> bool {
    let is_specifier = |specifier: &str| {
        let ident = match specifier.strip_prefix('@') {
            Some(scoped) => scoped.split_once('/').map(|(_, ident)| ident),
            None => Some(specifier),
        };
        ident.is_some_and(|ident| !ident.is_empty() && !ident.contains('/'))
    };
    let (parent, descriptor) = split_resolution(key);
    let is_glob = key.starts_with("*/") || key.starts_with("**/");
    !is_glob && parent.is_none_or(is_specifier) && is_specifier(descriptor)
}

/// The first of yarn's ordered `resolutions` that rewrites `name@range`, by its key, as
/// declared by `from`, the declaring package's name and locator reference
/// (`CorePlugin#reduceDependency`): `name` matches any declarer,
/// `parent/name` only `parent`'s, `parent@1.0.0/name` only that version of
/// it (a workspace's reference is `workspace:<dir>`, never its version), and
/// `name@range` only that exact range. Yarn ignores a yarn-1 glob rule
/// (`**/name`) with a warning, and so does this.
pub(super) fn yarn_resolution<'a>(
    rules: &'a [(String, String)],
    from: Option<(&str, &str)>,
    name: &str,
    range: &str,
) -> Option<(&'a str, String)> {
    let split_ident = |s: &str| -> (String, Option<String>) {
        let at = if let Some(rest) = s.strip_prefix('@') {
            rest.find('@').map(|i| i + 1)
        } else {
            s.find('@')
        };
        match at {
            Some(i) => (s[..i].to_string(), Some(s[i + 1..].to_string())),
            None => (s.to_string(), None),
        }
    };
    // `Configuration#normalizeLocator`: a bare semver range or tag takes the
    // default `npm:` protocol; anything else keeps its own (`validRange`
    // rejects any `:` before parsing).
    let bare = |r: &str| {
        let tag = !r.starts_with('v')
            && !r.is_empty()
            && r.chars()
                .all(|c| c.is_ascii_alphanumeric() || "._-".contains(c));
        if tag || (!r.contains(':') && aube_semver::parse_range(r).is_ok()) {
            format!("npm:{r}")
        } else {
            r.to_string()
        }
    };
    rules.iter().find_map(|(pattern, reference)| {
        let pattern = pattern.as_str();
        if pattern.starts_with("*/") || pattern.starts_with("**/") {
            return None;
        }
        let (parent, descriptor) = split_resolution(pattern);
        if let Some(parent) = parent {
            let (parent_name, parent_ref) = split_ident(parent);
            let (from_name, from_ref) = from?;
            if parent_name != from_name || parent_ref.is_some_and(|r| bare(&r) != bare(from_ref)) {
                return None;
            }
        }
        let (rule_name, rule_range) = split_ident(descriptor);
        if rule_name != name || rule_range.is_some_and(|r| bare(&r) != bare(range)) {
            return None;
        }
        Some((pattern, local_range(reference).into_owned()))
    })
}

type JsonMap = serde_json::Map<String, serde_json::Value>;

/// The dependencies that the compatibility database adds, with the versions it adds them
/// to, by package. Yarn applies its own copy when it reads a lockfile, as it applies the
/// project's `packageExtensions`.
fn database_dependencies() -> BTreeMap<&'static str, Vec<(&'static str, &'static JsonMap)>> {
    let mut by_name: BTreeMap<&str, Vec<_>> = BTreeMap::new();
    let database = aube_util::engine_context().bundled_package_extensions;
    for (selector, extension) in database.iter().flat_map(|it| (it.entries)()) {
        if let Some(added) = extension.get("dependencies").and_then(|it| it.as_object())
            && let Some((name, range)) = selector.rsplit_once('@')
        {
            by_name.entry(name).or_default().push((range, added));
        }
    }
    by_name
}

/// A project's manifest with what the `packageExtensions` that select the project add to
/// it, or `None` when none does. Yarn records none of that in the project's block, and
/// it takes a missing version to be 0.0.0.
pub fn extended_project(
    manifest: &aube_manifest::PackageJson,
    extensions: &aube_manifest::YarnPackageExtensions,
) -> Option<aube_manifest::PackageJson> {
    let name = manifest.name.as_deref()?;
    let version = manifest.version.as_deref().unwrap_or("0.0.0");
    let mut extensions = extensions
        .iter()
        .filter(|(selector, _)| selects(selector, name, version))
        .peekable();
    extensions.peek()?;
    let mut manifest = manifest.clone();
    for (_, extension) in extensions {
        for (section, added) in [
            (&mut manifest.dependencies, &extension.dependencies),
            (
                &mut manifest.peer_dependencies,
                &extension.peer_dependencies,
            ),
        ] {
            for (name, range) in added {
                section.entry(name.clone()).or_insert_with(|| range.clone());
            }
        }
        let meta = manifest
            .extra
            .entry("peerDependenciesMeta".to_string())
            .or_insert_with(|| serde_json::json!({}));
        for (name, aube_manifest::YarnPeerMeta { optional }) in &extension.peer_dependencies_meta {
            if let Some(meta) = meta.as_object_mut() {
                let added = serde_json::json!({ "optional": optional });
                meta.entry(name.clone()).or_insert(added);
            }
        }
    }
    Some(manifest)
}

/// Whether a `packageExtensions` key, `name@range`, selects a package.
fn selects(selector: &str, name: &str, version: &str) -> bool {
    selector
        .rsplit_once('@')
        .is_some_and(|(selected, range)| selected == name && is_in_range(version, range))
}

/// Whether `version` is in the `range` of such a key, where `*` has every version.
fn is_in_range(version: &str, range: &str) -> bool {
    range == "*" || super::version_satisfies(version, range)
}

/// The descriptor yarn binds a range to.
fn local_descriptor(name: &str, range: &str) -> String {
    format!("{name}@{}", local_range(range))
}

/// `range`, or the `file:` one that a bare path (`./child`) is for yarn's file resolver.
fn local_range(range: &str) -> Cow<'_, str> {
    let on_drive =
        matches!(range.as_bytes(), [drive, b':', b'/' | b'\\', ..] if drive.is_ascii_alphabetic());
    let starts = ["./", "../", "/"];
    match on_drive || starts.iter().any(|it| range.starts_with(it)) {
        true => format!("file:{range}").into(),
        false => range.into(),
    }
}

/// The directory of a `name@workspace:<dir>` locator.
fn workspace_dir(locator: &str) -> Option<String> {
    let at = locator.get(1..)?.find('@')? + 1;
    locator[at + 1..]
        .strip_prefix("workspace:")
        .map(str::to_string)
}

/// The directory a locator names, relative to the project root: a
/// workspace's own, or a local `file:` or `portal:` directory package's,
/// resolved through the locator that declared it in turn. `None` for anything else,
/// a tarball included.
fn locator_dir(locator: &str) -> Option<String> {
    if let Some(dir) = workspace_dir(locator) {
        return Some(dir);
    }
    let at = locator.get(1..)?.find('@')? + 1;
    let reference = &locator[at + 1..];
    let body = reference
        .strip_prefix("file:")
        .or_else(|| reference.strip_prefix("portal:"))?;
    let path = body.split(['#', ':']).next()?;
    if !matches!(file_protocol_source(path), LocalSource::Directory(_)) {
        return None;
    }
    let parent = spec_locator(body)
        .and_then(|p| locator_dir(&p))
        .unwrap_or_else(|| ".".into());
    Some(
        rebase_on_workspace(&parent, std::path::Path::new(path))
            .to_string_lossy()
            .into_owned(),
    )
}

/// `path` as written in directory `dir`, relative to the project root, in
/// the `./…` form a root-level `file:` path takes.
pub(super) fn rebase_on_workspace(dir: &str, path: &std::path::Path) -> PathBuf {
    use std::path::Component;
    if dir == "." || path.is_absolute() {
        return path.to_path_buf();
    }
    let mut parts: Vec<Component> = Vec::new();
    for component in std::path::Path::new(dir)
        .components()
        .chain(path.components())
    {
        match component {
            Component::CurDir => {}
            Component::ParentDir => match parts.last() {
                Some(Component::Normal(_)) => {
                    parts.pop();
                }
                // `..` at a filesystem root stays at the root.
                Some(Component::RootDir | Component::Prefix(_)) => {}
                _ => parts.push(component),
            },
            other => parts.push(other),
        }
    }
    if matches!(
        parts.first(),
        Some(Component::RootDir | Component::Prefix(_))
    ) {
        return parts.iter().collect();
    }
    let mut out = PathBuf::from(".");
    out.extend(parts);
    out
}

/// The path in the body of a `file:`, `link:`, `portal:` or `exec:` resolution. Yarn
/// puts a `#…` behind it, and for some a `::locator=…` alone: Yarn 3 for an archive.
fn path_of(body: &str) -> &str {
    let path = strip_hash_fragment(body);
    path.split_once("::").map_or(path, |(path, _)| path)
}

/// Resolve a `file:`-protocol body like `./vendor/foo` or
/// `./vendor/foo-1.0.0.tgz#hash` to a [`LocalSource`]. The fragment
/// (`#...`) that berry appends to pin the imported checksum is
/// stripped — aube's `LocalSource` records the path only, and the
/// checksum round-trips via `yarn_checksum`.
pub(super) fn file_protocol_source(body: &str) -> LocalSource {
    let path = PathBuf::from(path_of(body));
    let is_tarball = path
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("tgz") || e.eq_ignore_ascii_case("gz"));
    if is_tarball {
        LocalSource::Tarball(path)
    } else {
        LocalSource::Directory(path)
    }
}

/// A package without the patches that Yarn puts on it.
pub struct Unpatched {
    /// The package itself with its name: `foo@npm:1.0.0`, or `foo@file:./foo.tgz`.
    pub source: String,
    /// The project's patch files from its root, in the order in which Yarn applies them.
    /// Yarn has patches of its own as well (`builtin<compat/resolve>`), which are no files.
    pub files: Vec<String>,
}

/// Take every `patch:` off `spec`, a resolution, or a name with the range that a
/// `package.json` in the directory `dir` has for it. Each stands around the whole spec that
/// it patches, percent-encoded: `foo@patch:foo@file%3A./foo.tgz#./fix.patch`. `None` if one
/// can't be decoded.
pub fn unpatched(spec: &str, dir: &str) -> Option<Unpatched> {
    let (mut source, mut files) = (spec.to_string(), Vec::new());
    let mut dir = dir.to_string();
    while let Some((_, "patch", body)) = parse_berry_spec(&source) {
        let (inside, selector) = body.split_once('#').unwrap_or((body, ""));
        let locator = spec_locator(selector).and_then(|locator| locator_dir(&locator));
        let mut patches = patch_files(selector, locator.as_deref().unwrap_or(&dir));
        patches.append(&mut files);
        files = patches;
        // Yarn takes what is within a patch from the root.
        dir = ".".to_string();
        source = percent_decode(inside)?;
    }
    Some(Unpatched { source, files })
}

/// The project's files in what stands behind the `#` of a `patch:` in the directory `dir`,
/// from the project's root.
fn patch_files(selector: &str, dir: &str) -> Vec<String> {
    let files = selector.split("::").next().unwrap_or_default().split('&');
    files
        .filter_map(|file| {
            // Flags stand in front (`optional!`). Yarn 3 had a `~` for that one, which isn't
            // the `~/` of the project's root.
            let file = file.rsplit_once('!').map_or(file, |(_, file)| file);
            let (dir, file) = match file.strip_prefix("~/") {
                Some(file) => (".", file),
                None => (dir, file.strip_prefix('~').unwrap_or(file)),
            };
            if file.starts_with("builtin<") && file.ends_with('>') {
                return None;
            }
            let file = rebase_on_workspace(dir, Path::new(file));
            let file = file.to_string_lossy().replace('\\', "/");
            let file = file.trim_start_matches("./");
            (!file.is_empty()).then(|| file.to_string())
        })
        .collect()
}

/// `spec` as it stands in a block's key, and without the `::a=1&b=2` that Yarn adds there,
/// as what depends on it has it.
fn with_and_without_qualifiers(spec: &str) -> impl Iterator<Item = &str> {
    let without = spec.split_once("::").map(|(spec, _)| spec);
    [spec].into_iter().chain(without)
}

fn patch_spec_matches(
    spec: &str,
    pkg: &LockedPackage,
    patched_dependencies: &BTreeMap<String, String>,
) -> bool {
    let files = unpatched(spec, ".").map(|it| it.files).unwrap_or_default();
    let expected = patched_dependencies.get(&pkg.spec_key());
    matches!(&files[..], [file] if Some(file) == expected)
}

pub(super) fn strip_hash_fragment(s: &str) -> &str {
    s.split_once('#').map(|(a, _)| a).unwrap_or(s)
}

/// A git resolution URL as a [`LocalSource::Git`]. The pinned commit and
/// any subpath come from its `#` fragment through the shared git spec
/// parser: Yarn writes `#commit=<sha>`, and a lockfile Nub wrote also
/// carries the subpath its specifier records.
fn git_source_from_url(url: &str) -> LocalSource {
    let (resolved, subpath) = url.split_once('#').map_or((None, None), |(_, fragment)| {
        let fragment = crate::source::parse_git_fragment(fragment);
        (fragment.committish, fragment.subpath)
    });
    LocalSource::Git(GitSource {
        url: strip_commit_hash(url),
        committish: None,
        resolved: resolved.unwrap_or_default(),
        integrity: None,
        subpath,
    })
}

fn strip_commit_hash(url: &str) -> String {
    strip_hash_fragment(url).to_string()
}

/// Classify a remote URL in berry's resolution field as either a git
/// repo (if it has a commit hash suffix or a `.git` path) or a plain
/// tarball download. Checksum / integrity lives on the `checksum:`
/// field and round-trips through `yarn_checksum`.
fn classify_remote(url: &str) -> Option<LocalSource> {
    if url.ends_with(".git") || url.contains(".git#") {
        Some(git_source_from_url(url))
    } else {
        Some(LocalSource::RemoteTarball(RemoteTarballSource {
            url: strip_commit_hash(url),
            integrity: String::new(),
            git_hosted: false,
        }))
    }
}

// ---------------------------------------------------------------------------
// Writer: flat LockfileGraph → yarn berry lockfile
// ---------------------------------------------------------------------------

/// Serialize a [`LockfileGraph`] as a yarn berry (v2+) lockfile.
///
/// Output targets yarn 4's `__metadata.version: 8` / `cacheKey: 10c0`
/// (accepted by yarn 3.x too; yarn 2.x is functionally extinct). The
/// block shape — one entry per canonical `(name, version)` with a
/// comma-separated header of all specifiers that resolve to it — is
/// identical to the classic writer's, just reformatted as YAML with
/// `resolution:` / `checksum:` / `languageName` / `linkType` fields.
///
/// ## What round-trips
///
/// `yarn_checksum` (parsed from `checksum:`), patch specs, peer-dep
/// metadata, and all resolved transitive edges make it through parse →
/// write → parse unchanged.
///
/// ## What doesn't
///
/// - Peer-contextualized variants collapse onto a single `name@version`
///   block; berry's native encoding uses `virtual:` keys to keep them
///   distinct but aube's graph model doesn't, matching our pnpm/npm
///   writers.
/// - Packages the resolver produced fresh (no berry parse to source
///   `yarn_checksum` from) are written without a `checksum:` field.
///   Yarn's default `checksumBehavior: throw` populates missing
///   checksums on the next install against its own cache.
pub fn write_berry(
    path: &Path,
    graph: &LockfileGraph,
    manifest: &aube_manifest::PackageJson,
) -> Result<(), Error> {
    let text = render_berry(path, graph, manifest)?;
    crate::atomic_write_lockfile(path, text.as_bytes(), crate::LockfileKind::YarnBerry)
}

/// The text [`write_berry`] puts in the file.
pub(crate) fn render_berry(
    path: &Path,
    graph: &LockfileGraph,
    manifest: &aube_manifest::PackageJson,
) -> Result<String, Error> {
    let canonical = super::canonical_packages(path, graph)?;

    // Berry's `patch:` protocol keys resolutions by the concrete
    // `name@version`, but the declared patch keys may be ranges / `*` /
    // bare names. Resolve them against the graph up front (pnpm's
    // `getPatchInfo`) so the exact `spec_key()` lookups below find the
    // patch instead of silently dropping it from the emitted lockfile.
    // For all-exact keys this equals `graph.patched_dependencies`.
    let resolved_patched = crate::patch_groups::resolve_patched_by_version(
        &graph.patched_dependencies,
        &graph.packages,
        crate::patch_groups::PatchNames::Registry,
    )
    .map_err(|e| match e {
        crate::patch_groups::PatchResolveError::InvalidRange(r) => {
            Error::PatchNonSemverRange(r.message())
        }
        crate::patch_groups::PatchResolveError::Conflict(c) => Error::PatchKeyConflict {
            message: c.message(),
            hint: c.hint(),
        },
    })?;

    // `extra_specs[canonical_key]` is the set of range-form
    // specifiers (e.g. `"foo@npm:^1.0.0"`) that should appear in the
    // block header alongside the exact `foo@npm:1.2.3` one. Collecting
    // them keeps the header compatible with what yarn itself would
    // produce: every spec that resolves to the same (name, version)
    // gets folded into one block, so transitive lookups of a declared
    // range find a matching header.
    let mut extra_specs: BTreeMap<String, std::collections::BTreeSet<String>> = BTreeMap::new();
    let mut patch_specs: BTreeMap<String, String> = BTreeMap::new();
    let format_berry_spec = |dep_name: &str, range: &str| {
        if range_has_protocol(range) {
            format!("{dep_name}@{range}")
        } else {
            format!("{dep_name}@npm:{range}")
        }
    };
    // An npm-alias edge names its alias-keyed package; yarn lists the alias
    // descriptor on the real package's block instead.
    let block_key = |key: String| -> String {
        match canonical
            .get(&key)
            .and_then(|p| alias_block_key(p, &canonical))
        {
            Some(real) => real,
            None => key,
        }
    };
    for (dep, range) in super::declared_by_importers(graph, manifest) {
        let canonical_key = block_key(crate::npm::canonical_key_from_dep_path(&dep.dep_path));
        if !canonical.contains_key(&canonical_key) {
            continue;
        }
        let entry = aube_util::pkg::catalog_name(range)
            .and_then(|catalog| graph.catalogs.get(catalog)?.get(&dep.name));
        let range = entry.map_or(range, |entry| entry.specifier.as_str());
        let manifest_spec = format_berry_spec(&dep.name, range);
        let pkg = canonical.get(&canonical_key).copied().unwrap();
        if patch_spec_matches(&manifest_spec, pkg, &resolved_patched) {
            patch_specs.insert(canonical_key.clone(), manifest_spec.clone());
        }
        extra_specs
            .entry(canonical_key)
            .or_default()
            .insert(manifest_spec);
    }
    // Harvest transitive declared ranges, same shape as the classic
    // writer. Berry specs always carry a protocol (`npm:`, `workspace:`,
    // `patch:` …); bare ranges get the default `npm:` prefix.
    for pkg in canonical.values() {
        for (dep_name, range) in &pkg.declared_dependencies {
            let Some(resolved_value) = pkg.dependencies.get(dep_name) else {
                continue;
            };
            let target = crate::npm::canonical_child(&canonical, dep_name, resolved_value);
            let Some(target) = target.map(block_key) else {
                continue;
            };
            let target_pkg = canonical[&target];
            let manifest_spec = format_berry_spec(dep_name, range);
            if patch_spec_matches(&manifest_spec, target_pkg, &resolved_patched) {
                patch_specs.insert(target.clone(), manifest_spec.clone());
            }
            extra_specs.entry(target).or_default().insert(manifest_spec);
        }
    }

    let mut out = String::with_capacity(canonical.len().saturating_mul(256).max(4096));
    out.push_str("# This file is generated by running \"yarn install\" inside your project.\n");
    out.push_str("# Manual changes might be lost - proceed with caution!\n\n");
    // `__metadata.version: 10` is what yarn 4.x writes (yarn 3.x emitted 8).
    // The block shape is identical across both; matching the current major's
    // value is what lets `yarn install --immutable` accept the file without
    // rewriting the header. `cacheKey: 10c0` matches the registry-tarball
    // cache generation yarn 3.6+/4.x use.
    out.push_str("__metadata:\n  version: 10\n  cacheKey: 10c0\n\n");

    // Yarn sorts every block — including the root workspace entry — by its
    // header descriptor string (`ms@npm:^2.1.3` < `na-fixture@workspace:.` <
    // `supports-color@npm:^7.1.0`). Our `canonical` map is keyed by
    // `name@version`, a different order, so buffer each block with its header
    // as the sort key and emit them sorted. Matching yarn's ordering is what
    // keeps `--immutable` zero-churn.
    let mut blocks: Vec<(String, String)> = Vec::with_capacity(canonical.len() + 1);

    // Root workspace importer block (`<name>@workspace:.`). Yarn always
    // records the root project as a `workspace:` entry carrying its declared
    // dependency ranges; omitting it makes `--immutable` reject the file.
    {
        let mut block = String::new();
        let key = write_berry_root_workspace(&mut block, manifest);
        blocks.push((key, block));
    }

    for (canonical_key, pkg) in &canonical {
        // An alias-keyed package is written as the real package's block.
        if alias_block_key(pkg, &canonical).is_some() {
            continue;
        }
        let mut out = String::new();
        // Yarn's block header lists every *specifier* that resolves to this
        // package — the declared ranges (`chalk@npm:^4.1.2`), not the exact
        // `name@npm:version` resolution (that lives in `resolution:`). Build
        // the header from the collected range specs; only when none exists
        // (a package nothing in this graph references by range — rare, e.g.
        // an orphaned transitive) do we fall back to the exact spec so the
        // block still has a parseable header.
        let exact_spec = berry_exact_spec(pkg, &resolved_patched, &patch_specs);
        let mut header_specs: Vec<String> = Vec::new();
        if let Some(extras) = extra_specs.get(canonical_key) {
            for s in extras {
                if !header_specs.contains(s) {
                    header_specs.push(s.clone());
                }
            }
        }
        if header_specs.is_empty() {
            header_specs.push(exact_spec.clone());
        }
        // Header and `resolution:` both carry spec strings that may
        // contain `:`, `/`, `@`, `#`, or — for `patch:` / file-path
        // sources — backslashes and quotes. Route both through
        // `quote_yaml_scalar` so escaping matches the rest of the
        // writer. For the multi-spec header we quote the joined
        // `", "`-separated list as one string, same as berry.
        let header_inner = header_specs.join(", ");
        // Yarn sorts blocks by the first (lowest) descriptor in the header.
        let sort_key = header_specs.first().cloned().unwrap_or_default();
        out.push_str(&quote_yaml_scalar(&header_inner));
        out.push_str(":\n");

        // Scalar fields. Yarn writes `version` and `checksum` *unquoted*
        // (`version: 4.1.2`, `checksum: 10c0/…`) but quotes `resolution`
        // (it carries a `:` protocol separator). Matching that quoting is
        // what makes `--immutable` zero-churn.
        out.push_str("  version: ");
        out.push_str(&pkg.version);
        out.push('\n');
        out.push_str("  resolution: ");
        let resolution = match unusual_archive_url(pkg) {
            Some(url) if !resolved_patched.contains_key(&pkg.spec_key()) => {
                format!("{exact_spec}::__archiveUrl={}", percent_encode(url))
            }
            _ => exact_spec,
        };
        out.push_str(&quote_yaml_scalar(&resolution));
        out.push('\n');

        // Dependencies / peerDependencies / dependenciesMeta /
        // peerDependenciesMeta: nested YAML mappings with
        // `name: "npm:<range-or-version>"` values. Resolved
        // transitive deps collapse to the exact version of the target
        // block (the resolver produced the graph, so the key always
        // exists in `canonical`). Yarn lists optional dependencies under
        // `dependencies:` and flags them in `dependenciesMeta`.
        let mut all_deps = pkg.dependencies.clone();
        for (name, value) in &pkg.optional_dependencies {
            all_deps
                .entry(name.clone())
                .or_insert_with(|| value.clone());
        }
        write_berry_dep_map(
            &mut out,
            "dependencies",
            &all_deps,
            &pkg.declared_dependencies,
            &canonical,
            &resolved_patched,
            &patch_specs,
        );
        write_berry_peer_deps(&mut out, &pkg.peer_dependencies);
        write_berry_optional_meta(&mut out, &pkg.optional_dependencies, &canonical);
        write_berry_peer_meta(&mut out, &pkg.peer_dependencies_meta);
        // `bin:` map — binary name → relative executable path. Yarn 4 emits
        // this (from the package manifest's `bin`) ahead of `checksum`. It's
        // modeled on `LockedPackage.bin`; the berry reader doesn't populate it
        // (so a pure berry→berry round-trip is unaffected), but a graph
        // resolved from the registry carries real bins and must round-trip
        // them through the berry writer like yarn does.
        write_berry_bin(&mut out, &pkg.bin);

        if let Some(checksum) = &pkg.yarn_checksum {
            // Yarn writes the checksum unquoted (`checksum: 10c0/…`).
            out.push_str("  checksum: ");
            out.push_str(checksum);
            out.push('\n');
        }
        if let Some(conditions) = format_conditions(pkg) {
            out.push_str("  conditions: ");
            out.push_str(&quote_yaml_value(&conditions));
            out.push('\n');
        }
        out.push_str("  languageName: node\n");
        // `linkType: soft` means "just symlink, don't materialize into
        // the virtual store" — what berry uses for local directory refs
        // (`link:`, `portal:`, and `workspace:`). `hard` is the default
        // for registry packages and generated/cache-backed sources.
        let link_type = match &pkg.local_source {
            Some(LocalSource::Link(_) | LocalSource::Portal(_)) => "soft",
            _ => "hard",
        };
        out.push_str("  linkType: ");
        out.push_str(link_type);
        out.push('\n');
        blocks.push((sort_key, out));
    }

    // Emit blocks sorted by header descriptor, separated by a blank line —
    // yarn's exact layout. The trailing `\n` after the metadata header plus
    // one blank line before each block gives the `\n\n`-delimited shape
    // without a trailing blank line at EOF.
    blocks.sort_by(|a, b| a.0.cmp(&b.0));
    for (i, (_, block)) in blocks.iter().enumerate() {
        if i > 0 {
            out.push('\n');
        }
        out.push_str(block);
    }

    Ok(out)
}

/// Where the archive of a registry package is, unless it is where Yarn looks for one
/// that its lockfile says nothing about.
fn unusual_archive_url(pkg: &LockedPackage) -> Option<&str> {
    let unusual = |url: &&String| {
        pkg.local_source.is_none()
            && crate::registry_tarball_url_is_not_derivable(pkg.registry_name(), &pkg.version, url)
    };
    let known = pkg.yarn_archive_url.as_ref();
    known
        .or_else(|| pkg.tarball_url.as_ref().filter(unusual))
        .map(String::as_str)
}

/// The canonical header-spec used for a berry block's first
/// specifier and its `resolution:` field. Registry packages take the
/// form `name@npm:version`; non-registry sources use the protocol
/// recorded in `local_source`.
fn berry_exact_spec(
    pkg: &LockedPackage,
    patched_dependencies: &BTreeMap<String, String>,
    patch_specs: &BTreeMap<String, String>,
) -> String {
    let spec_key = pkg.spec_key();
    match (&pkg.local_source, patched_dependencies.get(&spec_key)) {
        (None, Some(_)) if patch_specs.contains_key(&spec_key) => patch_specs[&spec_key].clone(),
        (None, Some(path)) => {
            format!(
                "{}@patch:{}@npm%3A{}#{}",
                pkg.name, pkg.name, pkg.version, path
            )
        }
        // An npm alias resolves to the real package (`choice@npm:is-odd@1.0.0`
        // has `resolution: "is-odd@npm:1.0.0"`).
        (None, None) => format!("{}@npm:{}", pkg.registry_name(), pkg.version),
        (Some(src), _) => format!("{}@{}", pkg.name, src.specifier()),
    }
}

fn write_berry_dep_map(
    out: &mut String,
    section: &str,
    deps: &BTreeMap<String, String>,
    declared: &BTreeMap<String, String>,
    canonical: &BTreeMap<String, &LockedPackage>,
    patched_dependencies: &BTreeMap<String, String>,
    patch_specs: &BTreeMap<String, String>,
) {
    // Only emit edges whose target survives in `canonical`; the
    // graph-level filter layer (e.g. `--prod` prune) may have dropped
    // packages that dev-only edges still reference.
    //
    // Prefer the declared range from the package's own manifest (what
    // berry itself writes — `chalk: "npm:^4.1.0"`) over the resolved
    // pin. Falls back to `npm:<version>` when the declared range is
    // unknown (e.g. a pnpm-sourced graph being re-emitted as yarn).
    let resolved: Vec<(&str, String)> = deps
        .iter()
        .filter_map(|(n, v)| {
            let target = canonical[&crate::npm::canonical_child(canonical, n, v)?];
            let spec_body = match &target.local_source {
                None => {
                    let body = declared.get(n).cloned().unwrap_or_else(|| {
                        if patched_dependencies.contains_key(&target.spec_key()) {
                            let exact = berry_exact_spec(target, patched_dependencies, patch_specs);
                            exact
                                .strip_prefix(&format!("{n}@"))
                                .unwrap_or(&exact)
                                .to_string()
                        } else {
                            crate::npm::dep_value_as_version(n, v).to_string()
                        }
                    });
                    // Declared ranges may already carry a protocol
                    // (`npm:^4`, `workspace:*`, `patch:…`) — don't
                    // double-prefix those. Bare ranges like `^4.1.0`
                    // get the default `npm:` protocol.
                    if body.contains(':') {
                        body
                    } else {
                        format!("npm:{body}")
                    }
                }
                Some(src) => src.specifier(),
            };
            Some((n.as_str(), spec_body))
        })
        .collect();
    if resolved.is_empty() {
        return;
    }
    out.push_str("  ");
    out.push_str(section);
    out.push_str(":\n");
    for (name, body) in resolved {
        out.push_str("    ");
        out.push_str(&quote_yaml_key(name));
        out.push_str(": ");
        out.push_str(&quote_yaml_scalar(&body));
        out.push('\n');
    }
}

/// The block an npm-alias package is written into: the real registry
/// package's (`string-width-cjs@4.2.3` aliasing `string-width` gives
/// `string-width@4.2.3`). `None` when the graph holds no such registry row,
/// so a same-version local or aliased row never absorbs the alias, and the
/// alias keeps a block of its own.
fn alias_block_key(
    pkg: &LockedPackage,
    canonical: &BTreeMap<String, &LockedPackage>,
) -> Option<String> {
    let real = pkg.alias_of.as_deref()?;
    if pkg.local_source.is_some() || real == pkg.name {
        return None;
    }
    let key = format!("{real}@{}", pkg.version);
    canonical
        .get(&key)
        .is_some_and(|target| {
            target.name == real && target.alias_of.is_none() && target.local_source.is_none()
        })
        .then_some(key)
}

/// `dependenciesMeta:` flagging each surviving optional edge, as yarn does.
fn write_berry_optional_meta(
    out: &mut String,
    optional: &BTreeMap<String, String>,
    canonical: &BTreeMap<String, &LockedPackage>,
) {
    let names: Vec<&str> = optional
        .iter()
        .filter(|(n, v)| crate::npm::canonical_child(canonical, n, v).is_some())
        .map(|(n, _)| n.as_str())
        .collect();
    if names.is_empty() {
        return;
    }
    out.push_str("  dependenciesMeta:\n");
    for name in names {
        out.push_str("    ");
        out.push_str(&quote_yaml_key(name));
        out.push_str(":\n      optional: true\n");
    }
}

/// The inverse of [`parse_conditions`], in yarn's own form
/// (`Manifest#getConditions`): `os=darwin & cpu=arm64`, `!os=linux`, and
/// `(os=darwin | os=linux)` for a field with several values.
fn format_conditions(pkg: &LockedPackage) -> Option<String> {
    let mut terms = Vec::new();
    for (key, values) in [("os", &pkg.os), ("cpu", &pkg.cpu), ("libc", &pkg.libc)] {
        let tokens: Vec<String> = values
            .iter()
            .map(|v| match v.strip_prefix('!') {
                Some(neg) => format!("!{key}={neg}"),
                None => format!("{key}={v}"),
            })
            .collect();
        match tokens.len() {
            0 => {}
            1 => terms.extend(tokens),
            _ => terms.push(format!("({})", tokens.join(" | "))),
        }
    }
    (!terms.is_empty()).then(|| terms.join(" & "))
}

fn write_berry_peer_deps(out: &mut String, peer: &BTreeMap<String, String>) {
    if peer.is_empty() {
        return;
    }
    out.push_str("  peerDependencies:\n");
    for (name, range) in peer {
        out.push_str("    ");
        out.push_str(&quote_yaml_key(name));
        out.push_str(": ");
        // Peer ranges are bare semver (`^18.3.1`) with no protocol `:`, which
        // yarn writes unquoted; only quote when the value would misparse.
        out.push_str(&quote_yaml_value(range));
        out.push('\n');
    }
}

/// Emit yarn 4's `bin:` mapping (binary name → relative executable path).
/// Empty-key placeholder entries (synthesized by pnpm's `hasBin: true`
/// collapse) are skipped so they don't render as `"": …`. Same nested-map
/// indentation and key/value quoting as the dep maps.
fn write_berry_bin(out: &mut String, bin: &BTreeMap<String, String>) {
    let real: Vec<(&String, &String)> = bin.iter().filter(|(k, _)| !k.is_empty()).collect();
    if real.is_empty() {
        return;
    }
    out.push_str("  bin:\n");
    for (name, path) in real {
        out.push_str("    ");
        out.push_str(&quote_yaml_key(name));
        out.push_str(": ");
        out.push_str(&quote_yaml_value(path));
        out.push('\n');
    }
}

fn write_berry_peer_meta(out: &mut String, meta: &BTreeMap<String, crate::PeerDepMeta>) {
    if meta.is_empty() {
        return;
    }
    out.push_str("  peerDependenciesMeta:\n");
    for (name, m) in meta {
        out.push_str("    ");
        out.push_str(&quote_yaml_key(name));
        out.push_str(":\n");
        out.push_str("      optional: ");
        out.push_str(if m.optional { "true" } else { "false" });
        out.push('\n');
    }
}

/// Quote a YAML scalar so it round-trips through a standard YAML
/// parser regardless of punctuation in the content (`:`, `^`, `*`,
/// `@`, protocol prefixes, leading digits). Berry itself quotes
/// liberally; we do too. Double quotes are backslash-escaped.
fn quote_yaml_scalar(s: &str) -> String {
    let escaped = s.replace('\\', "\\\\").replace('"', "\\\"");
    format!("\"{escaped}\"")
}

/// Render a YAML scalar *value* the way yarn does: quote only when the value
/// would otherwise misparse (a `:` protocol separator, a leading reserved
/// indicator, surrounding whitespace, a comment-starting ` #`). Bare semver
/// ranges (`^18.3.1`, `~1.1.4`, `>=2`) clear all of these and stay unquoted,
/// matching yarn's `peerDependencies` rendering. The same `key_needs_quoting`
/// rules apply to value heads.
fn quote_yaml_value(s: &str) -> String {
    if key_needs_quoting(s) {
        quote_yaml_scalar(s)
    } else {
        s.to_string()
    }
}

/// Render a dependency-map key the way yarn does: scoped names (`@scope/x`,
/// leading `@` is a YAML reserved indicator) are quoted; bare unscoped names
/// are emitted unquoted (`color-convert:`). Matching yarn's exact key quoting
/// is what keeps `--immutable` zero-churn — yarn re-emits unquoted keys and a
/// blanket-quoted file would read as "modified".
fn quote_yaml_key(s: &str) -> String {
    if key_needs_quoting(s) {
        quote_yaml_scalar(s)
    } else {
        s.to_string()
    }
}

/// A YAML mapping key needs quoting when it would otherwise misparse: a
/// leading reserved indicator (`@`, `*`, `&`, `?`, `|`, `>`, `%`, `` ` ``,
/// `!`, `#`, `-`, quotes, brackets/braces), an embedded `: ` or flow
/// punctuation, or surrounding whitespace. Plain package names
/// (`color-convert`, `is-odd`) clear all of these and stay bare, matching
/// yarn's own output.
fn key_needs_quoting(s: &str) -> bool {
    if s.is_empty() {
        return true;
    }
    let first = s.as_bytes()[0];
    if matches!(
        first,
        b'@' | b'*'
            | b'&'
            | b'?'
            | b'|'
            | b'>'
            | b'%'
            | b'`'
            | b'!'
            | b'#'
            | b'-'
            | b'['
            | b']'
            | b'{'
            | b'}'
            | b','
            | b'"'
            | b'\''
            | b' '
    ) {
        return true;
    }
    if s.ends_with(' ') {
        return true;
    }
    // A `:` anywhere makes the scalar ambiguous against a nested mapping; a
    // `#` can start a comment. Package names never contain either, so this
    // only fires on pathological inputs — quote them to be safe.
    s.contains(':') || s.contains(" #")
}

/// Emit the root project's `<name>@workspace:.` block. Yarn always records
/// the root importer as a workspace entry carrying its declared dependency
/// ranges, `version: 0.0.0-use.local`, `languageName: unknown`, `linkType:
/// soft`. The manifest is the source of truth for the dependency ranges.
fn write_berry_root_workspace(out: &mut String, manifest: &aube_manifest::PackageJson) -> String {
    let name = manifest.name.as_deref().unwrap_or("root");
    let header = format!("{name}@workspace:.");
    out.push_str(&quote_yaml_scalar(&header));
    out.push_str(":\n  version: 0.0.0-use.local\n  resolution: ");
    out.push_str(&quote_yaml_scalar(&header));
    out.push('\n');

    let emit_section = |out: &mut String, section: &str, deps: &BTreeMap<String, String>| {
        if deps.is_empty() {
            return;
        }
        out.push_str("  ");
        out.push_str(section);
        out.push_str(":\n");
        for (n, range) in deps {
            out.push_str("    ");
            out.push_str(&quote_yaml_key(n));
            out.push_str(": ");
            let spec = if range_has_protocol(range) {
                range.clone()
            } else {
                format!("npm:{range}")
            };
            out.push_str(&quote_yaml_scalar(&spec));
            out.push('\n');
        }
    };
    // Yarn nests dependencies / devDependencies into one `dependencies:`
    // map on the workspace block (the prod/dev split lives in package.json,
    // not the lockfile importer). optionalDependencies and peer metadata
    // get their own sections.
    let mut runtime: BTreeMap<String, String> = BTreeMap::new();
    for (n, r) in manifest
        .dependencies
        .iter()
        .chain(manifest.dev_dependencies.iter())
    {
        runtime.insert(n.clone(), r.clone());
    }
    emit_section(out, "dependencies", &runtime);
    let optional: BTreeMap<String, String> = manifest
        .optional_dependencies
        .iter()
        .map(|(n, r)| (n.clone(), r.clone()))
        .collect();
    emit_section(out, "optionalDependencies", &optional);

    out.push_str("  languageName: unknown\n  linkType: soft\n");
    header
}
