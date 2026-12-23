use super::projects::{self, Projects};
use crate::{DepType, Error, GitSource, LocalSource, LockedPackage, LockfileGraph};
use aube_util::overrides::{OverrideMap, RangeMatching, Segment, bun_selector, target_name};
use aube_util::path::{normalize_dep_path, normalize_lexical};
use serde_json::{Value, json};
use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

/// Serialize a [`LockfileGraph`] as a bun v1 text lockfile.
///
/// Shares the hoist + nest algorithm with the npm writer via
/// [`crate::npm::build_hoist_tree`]. The segment list per entry is
/// rendered as bun's slash-delimited key form (`foo` or `parent/foo`),
/// and each entry body is a 4-tuple array
/// `[ident, resolved, metadata, integrity]` matching the parser.
///
/// Non-root workspace importers are emitted under their relative
/// project paths (e.g. `packages/app`) by reading each
/// `{importer}/package.json` from disk, and take part in the hoisting
/// as packages the root depends on ([`Projects`]).
///
/// Lossy areas (same family as the npm writer):
///   - `resolved` is written as an empty string — we don't persist
///     origin URLs in [`LockedPackage`]. bun reparse is unaffected
///     because its parser explicitly ignores field 1.
///   - Peer-contextualized variants collapse to a single
///     `name@version` entry.
pub fn write(
    path: &Path,
    graph: &LockfileGraph,
    manifest: &aube_manifest::PackageJson,
) -> Result<(), Error> {
    let text = render(path, graph, manifest)?;
    crate::atomic_write_lockfile(path, text.as_bytes(), crate::LockfileKind::Bun)
}

/// The text [`write`] puts in the file.
pub(crate) fn render(
    path: &Path,
    graph: &LockfileGraph,
    manifest: &aube_manifest::PackageJson,
) -> Result<String, Error> {
    // Canonicalize to one entry per (name, version). Skip links: a
    // project's place in the tree is a node of its own, below.
    let mut canonical: BTreeMap<String, &LockedPackage> = BTreeMap::new();
    for pkg in graph.packages.values() {
        if matches!(pkg.local_source, Some(LocalSource::Link(_))) {
            continue;
        }
        canonical.entry(pkg.spec_key()).or_insert(pkg);
        // Git- and url-sourced packages are referenced by their hashed
        // FS-safe dep_path (`ms@git+<hash>`) in importer DirectDeps and
        // parent dependency maps, which never matches the
        // `name@version` spec key. Alias them under the dep_path-
        // derived canonical key too, or the hoist tree drops them and
        // the entry vanishes from `packages` (bun then fails frozen
        // installs with "Failed to resolve root prod dependency").
        canonical
            .entry(crate::npm::canonical_key_from_dep_path(&pkg.dep_path))
            .or_insert(pkg);
    }

    let project_dir = path.parent().unwrap_or_else(|| Path::new("."));
    let workspace_manifests = projects::read_manifests(graph, project_dir);
    let (projects, all_roots) = Projects::new(graph, manifest, &workspace_manifests);
    for (key, project) in projects.nodes() {
        canonical.insert(key.clone(), project);
    }
    let tree = crate::npm::build_hoist_tree(&canonical, &all_roots, None);
    let cloned_over_ssh = cloned_over_ssh(graph);

    // Build the `workspaces[path]` object for each importer.
    //
    // bun's root entry lacks the `version` and `bin` that every other one
    // has. All of them carry `optionalPeers`, bun's compact list form of
    // `peerDependenciesMeta[name].optional`: a peer that isn't on it reads
    // back as required.
    //
    // Returns ordered `(key, value)` pairs rather than a `Map` so the
    // hand-written JSONC emitter can render them in bun's field order.
    fn build_workspace_pairs(
        pj: &aube_manifest::PackageJson,
        is_root: bool,
        ws_extras: Option<&BTreeMap<String, Value>>,
    ) -> Vec<(String, Value)> {
        let mut pairs: Vec<(String, Value)> = Vec::new();
        if let Some(name) = &pj.name {
            pairs.push(("name".to_string(), json!(name)));
        }
        if !is_root {
            if let Some(version) = &pj.version {
                pairs.push(("version".to_string(), json!(version)));
            }
            if let Some(bin) = pj.extra.get("bin") {
                pairs.push(("bin".to_string(), bin.clone()));
            }
        }
        for (section, field, declared) in [
            (DepType::Production, "dependencies", &pj.dependencies),
            (DepType::Dev, "devDependencies", &pj.dev_dependencies),
        ] {
            let kept: BTreeMap<_, _> = declared
                .iter()
                .filter(|(name, _)| !(is_root && crate::replaced_by_optional(pj, name, section)))
                .collect();
            if !kept.is_empty() {
                pairs.push((field.to_string(), json!(kept)));
            }
        }
        if !pj.optional_dependencies.is_empty() {
            pairs.push((
                "optionalDependencies".to_string(),
                json!(pj.optional_dependencies),
            ));
        }
        let peers = peer_fields(pj).into_iter();
        pairs.extend(peers.filter_map(|(field, value)| Some((field.to_string(), value?))));
        // Re-emit unknown workspace fields (anything bun writes that
        // we don't model above) so a bun-side roundtrip preserves
        // them verbatim. The ones modelled come from package.json, and
        // are gone when it no longer has them.
        let modelled = [
            "name",
            "version",
            "bin",
            "peerDependencies",
            "optionalPeers",
        ];
        let unknown = ws_extras.into_iter().flatten();
        pairs.extend(
            unknown
                .filter(|(k, _)| !modelled.contains(&k.as_str()))
                .filter(|(k, _)| !crate::pnpm::PROJECT_FIELDS.contains(&k.as_str()))
                .map(|(k, v)| (k.clone(), v.clone())),
        );
        pairs
    }

    let mut workspace_pairs: Vec<(String, Vec<(String, Value)>)> = Vec::new();
    workspace_pairs.push((
        "".to_string(),
        build_workspace_pairs(manifest, true, graph.workspace_extra_fields.get(".")),
    ));
    for (importer_path, pj) in &workspace_manifests {
        let extras = graph.workspace_extra_fields.get(importer_path);
        workspace_pairs.push((
            importer_path.clone(),
            build_workspace_pairs(pj, false, extras),
        ));
    }

    let mut package_entries: Vec<(Vec<String>, Value)> = Vec::new();
    for (segs, canonical_key) in &tree {
        let Some(pkg) = canonical.get(canonical_key).copied() else {
            continue;
        };
        if let Some(LocalSource::Link(_)) = pkg.local_source {
            // A project's dependencies are under `workspaces`, and it has no
            // entry of its own where another package has its name.
            if let Some(project) = projects.by_key(canonical_key)
                && let Some(name) = project.name
                && (segs.len() > 1 || !segs[0].starts_with("./"))
            {
                let ident = format!("{name}@workspace:{}", project.path);
                package_entries.push((segs.clone(), json!([ident])));
            }
            continue;
        }

        // Metadata object: transitive deps keyed by name → declared
        // range (e.g. `"^4.1.0"`). Fall back to the resolved pin when
        // the declared range is unknown — happens for lockfiles that
        // came through a format without declared ranges (pnpm's
        // `snapshots:` stores pins only). Filter out deps we don't
        // have a canonical entry for (e.g. dropped optional deps).
        //
        // Split the combined `dependencies` map back into
        // `dependencies` + `optionalDependencies` on emission so
        // packages that originally declared optionals round-trip
        // through bun's parser with the same classification.
        let mut deps_obj = serde_json::Map::new();
        let mut opt_deps_obj = serde_json::Map::new();
        for (dep_name, dep_value) in &pkg.dependencies {
            let key = crate::npm::child_canonical_key(dep_name, dep_value);
            if !canonical.contains_key(&key) || pkg.is_peer_edge(dep_name) {
                continue;
            }
            let rendered = pkg
                .declared_dependencies
                .get(dep_name)
                .cloned()
                .unwrap_or_else(|| {
                    crate::npm::dep_value_as_version(dep_name, dep_value).to_string()
                });
            if pkg.optional_dependencies.contains_key(dep_name) {
                opt_deps_obj.insert(dep_name.clone(), Value::String(rendered));
            } else {
                deps_obj.insert(dep_name.clone(), Value::String(rendered));
            }
        }
        let mut meta = serde_json::Map::new();
        if !deps_obj.is_empty() {
            meta.insert("dependencies".to_string(), Value::Object(deps_obj));
        }
        if !opt_deps_obj.is_empty() {
            meta.insert(
                "optionalDependencies".to_string(),
                Value::Object(opt_deps_obj),
            );
        }
        // Peer declarations survive on bun's per-entry meta.
        // Collapsing them into `dependencies` on re-emit is one of
        // the reported parity bugs, so round-trip through the typed
        // slot.
        if !pkg.peer_dependencies.is_empty() {
            let map: serde_json::Map<String, Value> = pkg
                .peer_dependencies
                .iter()
                .map(|(k, v)| (k.clone(), Value::String(v.clone())))
                .collect();
            meta.insert("peerDependencies".to_string(), Value::Object(map));
        }
        // `optionalPeers` is bun's compact list form — derive from
        // `peer_dependencies_meta` when present, fall back to any
        // original extra_meta["optionalPeers"] array.
        let optional_peer_names: Vec<String> = pkg
            .peer_dependencies_meta
            .iter()
            .filter(|(_, v)| v.optional)
            .map(|(k, _)| k.clone())
            .collect();
        if !optional_peer_names.is_empty() {
            let mut sorted = optional_peer_names.clone();
            sorted.sort();
            let arr: Vec<Value> = sorted.into_iter().map(Value::String).collect();
            meta.insert("optionalPeers".to_string(), Value::Array(arr));
        }
        // Preserve optional-platform packages' filter metadata so
        // bun's platform-aware resolution still has what it needs
        // on the next install. bun's meta field order is
        // `os → cpu → libc → bin` (see `writePackageInfoObject` in
        // bun's `bun.lock.zig`), so emit the platform filters before
        // `bin` — otherwise a package carrying both round-trips to a
        // different byte sequence than bun produces.
        if !pkg.os.is_empty() {
            let arr: Vec<Value> = pkg.os.iter().map(|s| Value::String(s.clone())).collect();
            meta.insert("os".to_string(), Value::Array(arr));
        }
        if !pkg.cpu.is_empty() {
            let arr: Vec<Value> = pkg.cpu.iter().map(|s| Value::String(s.clone())).collect();
            meta.insert("cpu".to_string(), Value::Array(arr));
        }
        if !pkg.libc.is_empty() {
            let arr: Vec<Value> = pkg.libc.iter().map(|s| Value::String(s.clone())).collect();
            meta.insert("libc".to_string(), Value::Array(arr));
        }
        // Preserve the full `bin:` map — bun's meta block records
        // executables by name so `bun install --frozen-lockfile` can
        // recreate the `.bin` shims without re-reading each tarball's
        // manifest. pnpm collapses this to `hasBin: true`; we keep
        // both representations on `LockedPackage.bin` so either
        // writer can render byte-identical output. bun emits `bin`
        // LAST in the meta object (after os/cpu/libc), so it's
        // inserted here, after the platform filters above.
        //
        // Prefer the original shape captured in `extra_meta["bin"]`
        // (string vs object) so a bun-authored lockfile that wrote
        // `"bin": "./foo"` doesn't round-trip to `"bin": {"foo": "./foo"}`.
        // Skip empty-key entries — those are the placeholder bins
        // pnpm's lockfile synthesizes when it knows `hasBin: true`
        // but has no paths.
        if let Some(raw_bin) = pkg.extra_meta.get("bin")
            && !matches!(raw_bin, Value::Null)
        {
            meta.insert("bin".to_string(), raw_bin.clone());
        } else {
            let real_bins: serde_json::Map<String, Value> = pkg
                .bin
                .iter()
                .filter(|(k, _)| !k.is_empty())
                .map(|(k, v)| (k.clone(), Value::String(v.clone())))
                .collect();
            if !real_bins.is_empty() {
                meta.insert("bin".to_string(), Value::Object(real_bins));
            }
        }
        // Extras: anything bun wrote on the meta block that we don't
        // model on `LockedPackage` (e.g. `deprecated`,
        // `hasInstallScript`). Skip keys we've already rendered to
        // avoid duplicate slots — the serde-flatten capture would
        // include them only if the typed slot was missing.
        const MODELED_META_KEYS: &[&str] = &[
            "dependencies",
            "optionalDependencies",
            "peerDependencies",
            "optionalPeers",
            "bin",
            "os",
            "cpu",
            "libc",
        ];
        for (k, v) in &pkg.extra_meta {
            if MODELED_META_KEYS.contains(&k.as_str()) || k == crate::EXTRA_PRESERVE_TARBALL_URL {
                continue;
            }
            meta.insert(k.clone(), v.clone());
        }

        // npm-alias identity: bun writes the *registry* name and
        // resolved version as the ident when the hoist key is an
        // alias (`foo-alias: [bar@1.2.3, ...]`), not the alias name.
        // Aube's earlier writer emitted `{name}@{version}` which
        // collapsed to the alias name and produced a gratuitous diff
        // against bun's own output.
        let ident_name = pkg.alias_of.as_deref().unwrap_or(&pkg.name);
        let entry = if let Some(git) = git_source(pkg) {
            // bun's git tuple: `[ident, {meta}, tag, integrity]`, with no
            // registry-URL slot.
            let commit = if git.resolved.is_empty() {
                git.committish.as_deref().unwrap_or_default()
            } else {
                &git.resolved
            };
            // bun fetches GitHub's archive for a plain address there. It clones any
            // other repository, by its URL and whole commit: one on another host, or
            // one reached over SSH or with a login.
            let hosted = crate::parse_hosted_git(&git.url);
            let over_ssh = cloned_over_ssh.contains(canonical_key);
            let github = hosted.as_ref().filter(|hosted| {
                hosted.host == crate::HostedGitHost::GitHub && hosted.login.is_empty() && !over_ssh
            });
            // bun can't install a directory inside a repository, so the ident
            // and tag then carry the directory: bun reports that it can't
            // find such a commit, instead of installing the repository root.
            let directory = git
                .subpath
                .as_deref()
                .map(|subpath| format!("&{}", crate::source::subpath_fragment(subpath)))
                .unwrap_or_default();
            // A bun-authored lockfile round-trips its raw ident tail via
            // `pkg.version`, while a fresh resolve carries the real semver there
            // and the ident is rebuilt from the git source.
            let recorded = ["github:", "git+", "git://", "git@"]
                .iter()
                .find(|prefix| pkg.version.starts_with(**prefix))
                .is_some_and(|prefix| *prefix != "github:" || github.is_some())
                && pkg.version.ends_with(&directory);
            let ident_tail = if recorded {
                pkg.version.clone()
            } else if let Some(github) = github {
                // bun pins GitHub idents to the SHORT (7-char) commit sha and
                // silently skips the package on install when the ident
                // carries the full 40-char form (bun 1.3.14 exits 0 but
                // materializes nothing). Non-sha committishes pass through.
                let is_sha = commit.len() == 40 && commit.chars().all(|c| c.is_ascii_hexdigit());
                let short = if is_sha { &commit[..7] } else { commit };
                format!("github:{}/{}#{short}{directory}", github.owner, github.repo)
            } else {
                let url = match &hosted {
                    Some(hosted) if over_ssh && hosted.login.is_empty() => hosted.ssh_url(),
                    Some(hosted) => hosted.https_url(),
                    None => git.url.strip_prefix("git+").unwrap_or(&git.url).to_string(),
                };
                format!("git+{url}#{commit}{directory}")
            };
            // bun requires the tag, which names what it fetches: the root
            // folder of a GitHub archive (`vercel-ms-1c6264b`), and otherwise
            // the commit it hands `git ls-tree` in its clone.
            let (repository, commit) = ident_tail
                .rsplit_once('#')
                .unwrap_or((ident_tail.as_str(), commit));
            let repo_tag = match (repository.strip_prefix("github:"), &pkg.bun_git_tag) {
                (Some(_), Some(tag)) if recorded => tag.clone(),
                (Some(repo), _) => format!("{}-{commit}", repo.replace('/', "-")),
                (None, _) => commit.to_string(),
            };
            let mut elems = vec![
                Value::String(format!("{ident_name}@{ident_tail}")),
                Value::Object(meta),
                Value::String(repo_tag),
            ];
            // The integrity element is bun's hash of the artifact *it*
            // fetches and is verified on cold installs (bun 1.3.14
            // fails IntegrityCheckFailed on a mismatch), so only a
            // value that round-tripped from a bun-authored lockfile may
            // be re-emitted. Fresh resolves carry aube's own tarball
            // SRI on `pkg.integrity`, which hashes a different artifact
            // — omit the element instead (bun accepts the 3-tuple).
            if recorded && let Some(integrity) = pkg.integrity.clone().filter(|s| !s.is_empty()) {
                elems.push(Value::String(integrity));
            }
            Value::Array(elems)
        } else if let Some(local @ (LocalSource::Directory(_) | LocalSource::Tarball(_))) =
            pkg.local_source.as_ref()
        {
            let declaring = projects.declaring(segs);
            let overriding = (graph.overrides.iter())
                .filter(|(key, _)| target_name(key).is_some_and(|name| name == pkg.name))
                .map(|(_, spec)| spec.as_str());
            // bun's local tuple has no registry slot, and a registry-shaped
            // entry sends bun to the registry for a package that is not there.
            let tail = bun_local_ident_tail(pkg, local, overriding, manifest, &declaring);
            let mut elems = vec![
                Value::String(format!("{ident_name}@{tail}")),
                Value::Object(meta),
            ];
            if matches!(local, LocalSource::Tarball(_))
                && let Some(integrity) = pkg.integrity.clone().filter(|s| !s.is_empty())
            {
                elems.push(Value::String(integrity));
            }
            Value::Array(elems)
        } else if let Some(LocalSource::RemoteTarball(tarball)) = pkg.local_source.as_ref() {
            // The same tuple with the URL: a registry-shaped entry sends bun
            // and Nub to the registry for this name and version.
            let mut elems = vec![
                Value::String(format!("{ident_name}@{}", tarball.url)),
                Value::Object(meta),
            ];
            if let Some(integrity) = pkg.integrity.clone().filter(|s| !s.is_empty()) {
                elems.push(Value::String(integrity));
            }
            Value::Array(elems)
        } else {
            let ident = format!("{}@{}", ident_name, pkg.version);
            let integrity = pkg.integrity.clone().unwrap_or_default();
            // Slot 1 is bun's registry/tarball URL. A non-default
            // registry preserves the full URL here; the default registry
            // is the empty string (bun's "use default" marker). Re-emit
            // whatever the parse carried on `tarball_url` so a
            // scoped/private-registry bun.lock round-trips without
            // re-routing to the default npm registry.
            let registry = pkg.tarball_url.clone().unwrap_or_default();
            Value::Array(vec![
                Value::String(ident),
                Value::String(registry),
                Value::Object(meta),
                Value::String(integrity),
            ])
        };
        package_entries.push((segs.clone(), entry));
    }

    // A link to a directory that is no project of the workspace, or to the
    // root, lives as a `[name@workspace:path]` entry alongside the rest.
    //
    // Tuple shape: `[ident]` when the workspace declares no deps,
    // `[ident, { meta }]` when it does. No empty-string slot, no
    // integrity — bun's parser keys off element type, not position.
    //
    // Workspace deps may reference *other* workspace packages
    // (`app` → `lib` via `workspace:*`). Those targets aren't in
    // `canonical` (which excludes `LocalSource::Link`), so build a
    // separate set of workspace dep_paths and accept either when
    // checking whether a dep target is reachable.
    let workspace_dep_paths: BTreeSet<String> = graph
        .packages
        .values()
        .filter(|p| matches!(p.local_source, Some(LocalSource::Link(_))))
        .map(|p| p.dep_path.clone())
        .collect();
    let mut emitted_workspace_keys: BTreeSet<String> = BTreeSet::new();
    for pkg in graph.packages.values() {
        let Some(link @ LocalSource::Link(rel_path)) = pkg.local_source.as_ref() else {
            continue;
        };
        if workspace_manifests.contains_key(&normalize_dep_path(&link.path_posix())) {
            continue;
        }
        let key = pkg.alias_of.as_deref().unwrap_or(&pkg.name).to_string();
        if !emitted_workspace_keys.insert(key.clone()) {
            continue;
        }
        // Build the ident as `name@workspace:<spec>`. Prefer the
        // original specifier captured on `version` (bun-roundtripped
        // graphs carry `version = "workspace:packages/app"`), and
        // fall back to the `LocalSource::Link` path for graphs
        // synthesized by aube's resolver where `version` is the
        // workspace's real semver. The ident must always reflect
        // the workspace specifier so bun's parser routes the entry
        // into its workspace logic.
        let ident_name = pkg.alias_of.as_deref().unwrap_or(&pkg.name);
        let workspace_spec = if pkg.version.starts_with("workspace:") {
            pkg.version
                .strip_prefix("workspace:")
                .unwrap_or("*")
                .to_string()
        } else {
            let path_str = rel_path.to_string_lossy();
            if path_str.is_empty() || path_str == "." {
                "*".to_string()
            } else {
                path_str.into_owned()
            }
        };
        let ident = format!("{ident_name}@workspace:{workspace_spec}");

        let mut deps_obj = serde_json::Map::new();
        let mut opt_deps_obj = serde_json::Map::new();
        for (dep_name, dep_value) in &pkg.dependencies {
            let canonical_key = crate::npm::child_canonical_key(dep_name, dep_value);
            if !canonical.contains_key(&canonical_key)
                && !workspace_dep_paths.contains(&canonical_key)
            {
                continue;
            }
            let rendered = pkg
                .declared_dependencies
                .get(dep_name)
                .cloned()
                .unwrap_or_else(|| {
                    crate::npm::dep_value_as_version(dep_name, dep_value).to_string()
                });
            if pkg.optional_dependencies.contains_key(dep_name) && !pkg.is_peer_edge(dep_name) {
                opt_deps_obj.insert(dep_name.clone(), Value::String(rendered));
            } else {
                deps_obj.insert(dep_name.clone(), Value::String(rendered));
            }
        }
        let entry = if deps_obj.is_empty() && opt_deps_obj.is_empty() {
            Value::Array(vec![Value::String(ident)])
        } else {
            let mut meta = serde_json::Map::new();
            if !deps_obj.is_empty() {
                meta.insert("dependencies".to_string(), Value::Object(deps_obj));
            }
            if !opt_deps_obj.is_empty() {
                meta.insert(
                    "optionalDependencies".to_string(),
                    Value::Object(opt_deps_obj),
                );
            }
            Value::Array(vec![Value::String(ident), Value::Object(meta)])
        };
        package_entries.push((vec![key], entry));
    }
    // bun writes a `node_modules` at a time: the root's, then those a level
    // down in the order of their paths, and so on.
    package_entries.sort_by_cached_key(|(segs, _)| {
        let (name, parent) = segs.split_last().expect("an entry has a name");
        (segs.len(), parent.join("/"), name.clone())
    });
    // Bun's key form: `foo` (hoisted) or `parent/foo` (nested). Scoped names
    // like `@scope/name` already carry their own internal `/` and are joined
    // wholesale — bun's parser recognizes `@`-prefixed segments as a single
    // unit.
    let package_entries: Vec<(String, Value)> = package_entries
        .into_iter()
        .map(|(segs, entry)| (segs.join("/"), entry))
        .collect();

    // Collect top-level blocks bun understands natively. Overrides /
    // catalog / catalogs / patchedDependencies / trustedDependencies
    // are all round-tripped from the parsed graph; anything else the
    // lockfile carried drops through `graph.extra_fields`.
    // bun's native top-level block order is
    // `trustedDependencies → patchedDependencies → overrides →
    // catalog → catalogs` (see `bun.lock.zig`'s writer, which emits
    // them in that sequence between `workspaces` and `packages`).
    // Push in the same order so a bun-authored lockfile round-trips
    // byte-identically rather than reshuffling the metadata blocks.
    let mut top_level_extras: Vec<(String, Value)> = Vec::new();
    if let Some(names) = &graph.trusted_dependencies {
        let arr = names.iter().map(|s| Value::String(s.clone())).collect();
        top_level_extras.push(("trustedDependencies".to_string(), Value::Array(arr)));
    }
    if !graph.patched_dependencies.is_empty() {
        let mut obj = serde_json::Map::new();
        for (k, v) in &graph.patched_dependencies {
            obj.insert(k.clone(), Value::String(v.clone()));
        }
        top_level_extras.push(("patchedDependencies".to_string(), Value::Object(obj)));
    }
    let overrides = recorded_overrides(graph, manifest);
    let selection = aube_util::engine_context().override_selections[0];
    let overrides = if selection.ranges == RangeMatching::BunNames {
        flat_overrides(&overrides)
    } else {
        grouped_overrides(&overrides)
    };
    // Echo back the parsed `configVersion` so a bun-bumped value round-trips
    // instead of silently downgrading on re-emit. A lockfile written for the
    // first time gets Bun's current one.
    let versions = [
        lockfile_version(graph, &overrides, &package_entries),
        graph.bun_config_version.unwrap_or(1),
    ];
    if !overrides.is_empty() {
        top_level_extras.push(("overrides".to_string(), Value::Object(overrides)));
    }
    let (default_catalog, named_catalogs) = recorded_catalogs(graph, manifest);
    if !default_catalog.is_empty() {
        top_level_extras.push(("catalog".to_string(), json!(default_catalog)));
    }
    if !named_catalogs.is_empty() {
        top_level_extras.push(("catalogs".to_string(), json!(named_catalogs)));
    }
    // Finally, anything else the parser stashed in `extra_fields`
    // (future bun bumps or hand-authored blocks we don't model).
    const MODELED_TOP_KEYS: &[&str] = &[
        "lockfileVersion",
        "configVersion",
        "workspaces",
        "packages",
        "overrides",
        "patchedDependencies",
        "trustedDependencies",
        "catalog",
        "catalogs",
    ];
    for (k, v) in &graph.extra_fields {
        if MODELED_TOP_KEYS.contains(&k.as_str()) {
            continue;
        }
        top_level_extras.push((k.clone(), v.clone()));
    }

    let body = format_bun_lockfile(
        &workspace_pairs,
        &package_entries,
        versions,
        &top_level_extras,
    );
    Ok(body)
}

/// The repository and commit `pkg` comes from.
///
/// A hosted-git dependency the resolver fetched through a codeload archive (or
/// that pnpm recorded the same way) arrives as a `RemoteTarball { git_hosted:
/// true }`. bun writes such a dep in its *git* form, and a cold-cache `bun install
/// --frozen-lockfile` rejects the registry-shaped collapse with
/// `IntegrityCheckFailed` (it fetches from GitHub and the registry tarball's
/// integrity doesn't match).
fn git_source(pkg: &LockedPackage) -> Option<Cow<'_, GitSource>> {
    match pkg.local_source.as_ref()? {
        LocalSource::Git(git) => Some(Cow::Borrowed(git)),
        LocalSource::RemoteTarball(tarball) => tarball.as_hosted_git_source().map(Cow::Owned),
        _ => None,
    }
}

/// Gives each GitHub package of `graph` the entry `prior` has for it, as long as its
/// repository and commit are the same. A resolve can't tell what bun recorded: the hash
/// of the archive as bun fetches it, and the archive's root folder. Without the right
/// folder bun 1.3 installs nothing, with exit 0.
pub(crate) fn keep_github_entries(graph: &mut LockfileGraph, prior: &LockfileGraph) {
    let prior = prior.packages.values();
    let recorded: Vec<_> = prior
        .filter(|pkg| pkg.version.starts_with("github:"))
        .filter_map(|pkg| Some((pkg, git_source(pkg)?)))
        .collect();
    if recorded.is_empty() {
        return;
    }
    for pkg in graph.packages.values_mut() {
        let Some(git) = git_source(pkg) else {
            continue;
        };
        // GitHub finds a repository whatever the capitals.
        let entry = recorded.iter().find(|(entry, source)| {
            entry.name == pkg.name
                && source.url.eq_ignore_ascii_case(&git.url)
                && crate::git_commits_match(&source.resolved, &git.resolved)
                && source.subpath == git.subpath
        });
        if let Some((entry, _)) = entry {
            pkg.alias_of.clone_from(&entry.alias_of);
            pkg.version.clone_from(&entry.version);
            pkg.integrity.clone_from(&entry.integrity);
            pkg.bun_git_tag.clone_from(&entry.bun_git_tag);
        }
    }
}

/// Canonical keys of the packages bun records by an SSH address: some dependent
/// asks for them by one, or by GitLab's or Bitbucket's shorthand. bun tries HTTPS
/// first for such an address, but never SSH for an HTTPS one, so a private
/// repository would be out of reach.
fn cloned_over_ssh(graph: &LockfileGraph) -> BTreeSet<String> {
    let direct = graph.importers.values().flatten().filter_map(|dep| {
        let key = crate::npm::canonical_key_from_dep_path(&dep.dep_path);
        Some((key, dep.specifier.as_ref()?))
    });
    let transitive = graph.packages.values().flat_map(|pkg| {
        pkg.dependencies.iter().filter_map(|(name, value)| {
            let key = crate::npm::child_canonical_key(name, value);
            Some((key, pkg.declared_dependencies.get(name)?))
        })
    });
    direct
        .chain(transitive)
        .filter(|(_, range)| {
            range.starts_with("gitlab:")
                || range.starts_with("bitbucket:")
                || crate::parse_git_spec(range).is_some_and(|(url, ..)| url.starts_with("ssh://"))
        })
        .map(|(key, _)| key)
        .collect()
}

/// The override rules. Bun records the catalog reference that a manifest gives one,
/// itself or through a `$name`, where the graph has its range.
fn recorded_overrides(graph: &LockfileGraph, manifest: &aube_manifest::PackageJson) -> OverrideMap {
    let mut overrides = graph.overrides.clone();
    let mut declared = manifest.overrides_map();
    manifest.resolve_override_refs(&mut declared);
    for (key, spec) in declared {
        if aube_util::pkg::is_catalog_spec(&spec)
            && let Some(recorded) = overrides.get_mut(&key)
        {
            *recorded = spec;
        }
    }
    overrides
}

/// The `overrides` rows of Bun 1.4 and later, sorted as Bun sorts them. A rule with
/// a parent goes into the group of that parent, and one with a range into a group of
/// its own, both of which [`super::raw::RawBunOverride`] reads. Bun has no form for a
/// rule that `bun_selector` does not read.
fn grouped_overrides(rules: &OverrideMap) -> serde_json::Map<String, serde_json::Value> {
    let mut groups: BTreeMap<Segment, BTreeMap<Option<Segment>, &str>> = BTreeMap::new();
    for (key, version) in rules {
        let (group, child) = match bun_selector(key) {
            Some((Some(parent), target)) => (parent, Some(target)),
            Some((None, target)) => (target, None),
            None => continue,
        };
        groups.entry(group).or_default().insert(child, version);
    }
    let rows = groups.into_iter().map(|(key, group)| {
        let row = match group.get(&None) {
            Some(version) if group.len() == 1 && key.version_req.is_none() => {
                serde_json::Value::from(*version)
            }
            _ => {
                let name = |child: Option<Segment>| child.map_or(".".into(), |c| c.to_string());
                let rules = group.into_iter().map(|(child, v)| (name(child), v.into()));
                serde_json::Value::Object(rules.collect())
            }
        };
        (key.to_string(), row)
    });
    rows.collect()
}

/// The `lockfileVersion` Bun writes: the one it read, or 3 as long as `overrides` has
/// a group. From 2 on Bun refuses a lockfile with an archive from outside npm's
/// registry that has no hash, so a group beside one leaves it at 1.
fn lockfile_version(
    graph: &LockfileGraph,
    overrides: &serde_json::Map<String, serde_json::Value>,
    packages: &[(String, serde_json::Value)],
) -> u32 {
    use serde_json::Value;
    let recorded = graph.bun_lockfile_version.unwrap_or(1);
    let grouped = overrides.values().any(Value::is_object);
    if !grouped && recorded < 3 {
        return recorded;
    }
    let unchecked = |entry: &Value| match entry.as_array().map(Vec::as_slice) {
        Some([_, Value::String(url), _, Value::String(hash)]) => {
            hash.is_empty() && !url.is_empty() && !url.starts_with("https://registry.npmjs.org/")
        }
        _ => false,
    };
    match grouped {
        _ if packages.iter().any(|(_, entry)| unchecked(entry)) => 1,
        true => 3,
        false => 2,
    }
}

/// The `overrides` rows of a Bun before 1.4, which fails on a group and takes every
/// key for the name of a package.
fn flat_overrides(rules: &OverrideMap) -> serde_json::Map<String, serde_json::Value> {
    let sorted: BTreeMap<_, _> = rules.iter().collect();
    let row = |(key, version): (&String, &String)| (key.clone(), version.as_str().into());
    sorted.into_iter().map(row).collect()
}

type Catalog = BTreeMap<String, String>;

/// The default catalog and the named ones: every entry the manifest declares, as Bun
/// records them, and those the graph uses, which a project of another package manager
/// declares elsewhere. Bun refuses a frozen install without the entry of a dependency
/// that an override replaces, and the graph has no use of that one.
fn recorded_catalogs(
    graph: &LockfileGraph,
    manifest: &aube_manifest::PackageJson,
) -> (Catalog, BTreeMap<String, Catalog>) {
    let top_level = manifest.top_level_catalogs();
    let (mut default, mut named) = match top_level.as_ref().or(manifest.workspaces.as_ref()) {
        Some(declared) => (declared.catalog().clone(), declared.catalogs().clone()),
        None => Default::default(),
    };
    for (name, entries) in &graph.catalogs {
        for (package, entry) in entries {
            // A manifest can declare the default catalog as `catalogs.default`, and
            // Bun keeps it there.
            let of_name = named.get(name);
            let catalog = if name != "default" || of_name.is_some_and(|c| c.contains_key(package)) {
                named.entry(name.clone()).or_default()
            } else {
                &mut default
            };
            catalog
                .entry(package.clone())
                .or_insert_with(|| entry.specifier.clone());
        }
    }
    (default, named)
}

/// Hand-written JSONC emitter matching bun 1.2's `bun.lock` style.
///
/// bun's output has an idiosyncratic shape — nested object fields use
/// trailing commas (standard JSONC) except `packages:` itself (the
/// last top-level field, where bun omits the trailing comma and leaves
/// the closing brace bare) — and every `packages:` entry is serialized
/// as a single-line array with a blank separator above. serde_json's
/// `to_string_pretty` can't express any of that, so we build the
/// output by hand.
///
/// `workspaces` is the ordered list of `(path, pairs)` where `path` is
/// the workspace key in `workspaces[]` (`""` for the root,
/// `"packages/app"` for non-root) and `pairs` are the ordered
/// key/value entries inside. `package_entries` are the `packages:`
/// map in BTreeMap order — each is rendered as a single-line
/// `[ident, "", {meta}, integrity]` array.
///
/// The two versions are `lockfileVersion` and `configVersion`.
fn format_bun_lockfile(
    workspaces: &[(String, Vec<(String, serde_json::Value)>)],
    package_entries: &[(String, serde_json::Value)],
    [lockfile_version, config_version]: [u32; 2],
    top_level_extras: &[(String, serde_json::Value)],
) -> String {
    let mut out = String::with_capacity(8192);
    out.push_str("{\n");
    out.push_str(&format!("  \"lockfileVersion\": {lockfile_version},\n"));
    out.push_str(&format!("  \"configVersion\": {config_version},\n"));

    // Workspaces block. Emits root (`""`) first, then each non-root
    // workspace in the order the caller supplied.
    out.push_str("  \"workspaces\": {\n");
    for (path, pairs) in workspaces.iter() {
        out.push_str(&format!(
            "    {}: {{\n",
            serde_json::to_string(path).unwrap()
        ));
        // Keys bun renders as multi-line blocks inside a workspace
        // entry. Other object-valued keys (`bin`) stay inline to
        // match bun's `"bin": { "name": "./path" }` form.
        const MULTILINE_KEYS: &[&str] = &[
            "dependencies",
            "devDependencies",
            "optionalDependencies",
            "peerDependencies",
        ];
        for (k, v) in pairs.iter() {
            let key_str = serde_json::to_string(k).unwrap();
            // bun emits a trailing comma after every workspace-level
            // field, including the last one — `},` closes the block.
            match v {
                serde_json::Value::Object(map)
                    if !map.is_empty() && MULTILINE_KEYS.contains(&k.as_str()) =>
                {
                    out.push_str(&format!("      {key_str}: {{\n"));
                    for (dk, dv) in map {
                        out.push_str(&format!(
                            "        {}: {},\n",
                            serde_json::to_string(dk).unwrap(),
                            inline_json(dv, 0)
                        ));
                    }
                    out.push_str("      },\n");
                }
                _ => {
                    out.push_str(&format!("      {key_str}: {},\n", inline_json(v, 0)));
                }
            }
        }
        // bun emits a trailing comma on every workspace entry,
        // including the last one — the outer `"workspaces"` map's
        // own trailing comma still closes the block below.
        out.push_str("    },\n");
    }
    out.push_str("  },\n");

    // Top-level extras (`overrides`, `catalog`, `catalogs`,
    // `patchedDependencies`, `trustedDependencies`, plus anything
    // the parser captured in `extra_fields`). Emit in the order the
    // caller supplied so a bun-first write preserves bun's own
    // field order on re-read.
    for (k, v) in top_level_extras {
        let key_str = serde_json::to_string(k).unwrap();
        match v {
            // `catalogs` is an object-of-objects, and `overrides` can hold
            // objects: each inner map is rendered MULTI-LINE (one dep per
            // line), matching bun's writer (`bun.lock.zig` emits the catalog
            // name, then each dep on its own indented line, then a
            // dedented `},`). The generic object arm below renders inner
            // objects via `inline_json` (single line), which is correct
            // for `catalog` but drifts from bun for these two.
            // Special-case the extra level here.
            serde_json::Value::Object(map)
                if matches!(k.as_str(), "catalogs" | "overrides") && !map.is_empty() =>
            {
                out.push_str(&format!("  {key_str}: {{\n"));
                for (name, inner) in map {
                    let name_str = serde_json::to_string(name).unwrap();
                    match inner {
                        serde_json::Value::Object(inner) => {
                            out.push_str(&format!("    {name_str}: {{\n"));
                            for (dk, dv) in inner {
                                out.push_str(&format!(
                                    "      {}: {},\n",
                                    serde_json::to_string(dk).unwrap(),
                                    inline_json(dv, 0)
                                ));
                            }
                            out.push_str("    },\n");
                        }
                        _ => {
                            out.push_str(&format!("    {name_str}: {},\n", inline_json(inner, 0)));
                        }
                    }
                }
                out.push_str("  },\n");
            }
            // Bun writes this list a name per line.
            serde_json::Value::Array(names) if k == "trustedDependencies" && !names.is_empty() => {
                out.push_str(&format!("  {key_str}: [\n"));
                for name in names {
                    out.push_str(&format!("    {},\n", inline_json(name, 0)));
                }
                out.push_str("  ],\n");
            }
            serde_json::Value::Object(map) if !map.is_empty() => {
                out.push_str(&format!("  {key_str}: {{\n"));
                for (dk, dv) in map {
                    out.push_str(&format!(
                        "    {}: {},\n",
                        serde_json::to_string(dk).unwrap(),
                        inline_json(dv, 0)
                    ));
                }
                out.push_str("  },\n");
            }
            _ => {
                out.push_str(&format!("  {key_str}: {},\n", inline_json(v, 0)));
            }
        }
    }

    // Packages block. Each entry is its own line; bun separates
    // entries with a blank line (an empty line between every
    // consecutive pair). `packages:` is bun's last top-level field and
    // gets no trailing comma on its closing brace.
    //
    // An EMPTY packages block collapses to `"packages": {}` on a single
    // line — bun's writer emits `"packages": {` then closes with a bare
    // `}` when no entries were written (`bun.lock.zig`'s `first` guard),
    // never the multi-line `{\n  }` form. A dependency-free root would
    // otherwise round-trip to a byte sequence bun never produces.
    if package_entries.is_empty() {
        out.push_str("  \"packages\": {}\n");
    } else {
        out.push_str("  \"packages\": {\n");
        for (i, (key, entry)) in package_entries.iter().enumerate() {
            if i > 0 {
                out.push('\n');
            }
            out.push_str(&format!(
                "    {}: {},\n",
                serde_json::to_string(key).unwrap(),
                inline_json(entry, 0)
            ));
        }
        out.push_str("  }\n");
    }
    out.push_str("}\n");
    out
}

/// Serialize a JSON value inline in bun's spaced style — objects as
/// `{ "k": v, "k2": v2 }` (with a trailing space before `}` and a
/// trailing comma before the close), arrays as `["a", "b"]` (no
/// trailing comma). Recurses into nested objects/arrays.
///
/// `base_indent` is reserved for a future multi-line fallback when an
/// object gets too wide; bun in 1.2 keeps even the larger metadata
/// objects on one line, so we currently ignore it.
fn inline_json(value: &serde_json::Value, _base_indent: usize) -> String {
    match value {
        Value::Null => "null".to_string(),
        Value::Bool(b) => b.to_string(),
        Value::Number(n) => n.to_string(),
        Value::String(_) => serde_json::to_string(value).unwrap(),
        Value::Array(arr) => {
            let parts: Vec<String> = arr.iter().map(|v| inline_json(v, 0)).collect();
            format!("[{}]", parts.join(", "))
        }
        Value::Object(map) => {
            if map.is_empty() {
                return "{}".to_string();
            }
            let parts: Vec<String> = map
                .iter()
                .map(|(k, v)| {
                    format!(
                        "{}: {}",
                        serde_json::to_string(k).unwrap(),
                        inline_json(v, 0)
                    )
                })
                .collect();
            // bun writes `{ k: v, k2: v2 }` — spaces inside, no trailing comma.
            format!("{{ {} }}", parts.join(", "))
        }
    }
}

/// The text after `name@` in a local package's ident: bun writes a directory from
/// the workspace root and an archive as the override or the manifest that asks for it
/// spells it. Only an archive none of them names keeps the text that was read.
fn bun_local_ident_tail<'a>(
    pkg: &LockedPackage,
    local: &LocalSource,
    overriding: impl Iterator<Item = &'a str>,
    manifest: &'a aube_manifest::PackageJson,
    workspace_manifests: &[(&'a str, &'a aube_manifest::PackageJson)],
) -> String {
    if pkg.version.starts_with("file:") {
        return pkg.version.clone();
    }
    if matches!(local, LocalSource::Directory(_)) {
        return format!("file:{}", local.pnpm_path());
    }
    let target = local.path().map(normalize_lexical);
    let declared = std::iter::once((".", manifest))
        .chain(workspace_manifests.iter().copied())
        .filter_map(|(importer, m)| {
            let deps = [
                &m.dependencies,
                &m.dev_dependencies,
                &m.optional_dependencies,
                &m.peer_dependencies,
            ];
            let spec = deps.iter().find_map(|deps| deps.get(&pkg.name))?;
            Some((importer, spec.as_str()))
        });
    overriding
        .map(|spec| (".", spec))
        .chain(declared)
        .find_map(|(importer, spec)| {
            let rest = spec.strip_prefix("file:").unwrap_or(spec);
            (Some(normalize_lexical(&Path::new(importer).join(rest))) == target)
                .then(|| rest.to_string())
        })
        .unwrap_or_else(|| {
            if LocalSource::path_looks_like_tarball(Path::new(&pkg.version)) {
                pkg.version.clone()
            } else {
                local.pnpm_path()
            }
        })
}

/// The two fields `bun.lock` has for the peers of the project `manifest` belongs to.
/// bun takes any version for a peer that only `peerDependenciesMeta` names.
fn peer_fields(manifest: &aube_manifest::PackageJson) -> [(&'static str, Option<Value>); 2] {
    let meta = manifest.extra.get("peerDependenciesMeta");
    let names = meta.and_then(Value::as_object).into_iter().flatten();
    let optional: BTreeSet<&String> = names
        .map(|(name, _)| name)
        .filter(|name| manifest.peer_dependency_is_optional(name))
        .collect();
    let mut ranges = manifest.peer_dependencies.clone();
    for name in &optional {
        ranges
            .entry(name.to_string())
            .or_insert_with(|| "*".to_string());
    }
    [
        (
            "peerDependencies",
            (!ranges.is_empty()).then(|| json!(ranges)),
        ),
        (
            "optionalPeers",
            (!optional.is_empty()).then(|| json!(optional)),
        ),
    ]
}

/// Whether the `bun.lock` that `graph` was read from has the peers that each project of
/// its workspace declares in `manifests`.
pub fn records_peers(
    graph: &LockfileGraph,
    manifests: &[(String, aube_manifest::PackageJson)],
) -> bool {
    let mut projects = manifests
        .iter()
        .filter(|(importer, _)| graph.importers.contains_key(importer));
    projects.all(|(importer, manifest)| {
        let recorded = graph.workspace_extra_fields.get(importer);
        let fields = peer_fields(manifest);
        fields
            .iter()
            .all(|(field, value)| recorded.and_then(|r| r.get(*field)) == value.as_ref())
    })
}
