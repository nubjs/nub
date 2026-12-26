use super::place;
use super::platform;
use super::projects::{self, Projects, ROOT};
use crate::npm::canonical_key_from_dep_path;
use crate::recorded_projects::ChangedField;
use crate::{BunPlace, DepType, Error, GitSource, LocalSource, LockedPackage, LockfileGraph};
use aube_util::overrides::{OverrideMap, RangeMatching, Segment, bun_selector, target_name};
use aube_util::path::normalize_dep_path;
use aube_util::url::without_credentials;
use serde_json::{Value, json};
use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

/// Serialize a [`LockfileGraph`] as a bun text lockfile.
///
/// Each entry's place ([`place`]) is rendered as bun's slash-delimited
/// key form (`foo` or `parent/foo`), and its body is a 4-tuple array
/// `[ident, resolved, metadata, integrity]` matching the parser.
///
/// Non-root workspace importers are emitted under their relative
/// project paths (e.g. `packages/app`) by reading each
/// `{importer}/package.json` from disk, and take part in the hoisting
/// as packages the root depends on ([`Projects`]).
///
/// Lossy areas (same family as the npm writer):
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

/// The peers that only a repair names ([`LockedPackage::repaired_peers`]) and that are in
/// `tree` for nothing else, by the canonical key of the package that needs them. Bun 1.3's
/// frozen install refuses an entry that no package asks for, so the package has to list
/// these. Bun reads one entry of a package that has several, so all of them do.
fn repairs_alone<'g>(
    tree: &BTreeMap<Vec<String>, String>,
    canonical: &BTreeMap<String, &'g LockedPackage>,
    roots: &[place::Root],
) -> BTreeSet<(String, &'g str)> {
    let mut alone = BTreeSet::new();
    let is_repair = |pkg: &LockedPackage, name: &str| pkg.repaired_peers().any(|it| it.0 == name);
    let mut packages = canonical.values();
    if packages.all(|pkg| pkg.repaired_peers().next().is_none()) {
        return alone;
    }
    let found_from = |folder: &[String], name: &str| {
        (0..=folder.len()).rev().find_map(|depth| {
            let at = [&folder[..depth], &[name.to_string()]].concat();
            tree.get_key_value(&at).map(|(at, _)| at)
        })
    };
    let asked_for = |with_repairs: bool| {
        let mut asked_for: BTreeSet<&Vec<String>> = BTreeSet::new();
        let top = roots.iter().map(|root| found_from(&[], &root.name));
        let mut stack: Vec<_> = top.flatten().collect();
        while let Some(at) = stack.pop() {
            if !asked_for.insert(at) {
                continue;
            }
            let Some(pkg) = canonical.get(&tree[at]) else {
                continue;
            };
            let names = pkg.dependencies.keys();
            let names = names.filter(|name| pkg.has_place_in_bun_lock(name));
            let names = names.filter(|name| with_repairs || !is_repair(pkg, name));
            stack.extend(names.filter_map(|name| found_from(at, name)));
        }
        asked_for
    };
    let without_repairs = asked_for(false);
    for at in asked_for(true) {
        let key = &tree[at];
        let Some(pkg) = canonical.get(key).copied() else {
            continue;
        };
        let peers = pkg.repaired_peers().filter(|(peer, _)| {
            let provider = found_from(at, peer);
            pkg.dependencies.contains_key(*peer)
                && provider.is_some_and(|provider| !without_repairs.contains(provider))
        });
        alone.extend(peers.map(|(peer, _)| (key.clone(), peer.as_str())));
    }
    alone
}

/// The text [`write`] puts in the file.
pub(crate) fn render(
    path: &Path,
    graph: &LockfileGraph,
    manifest: &aube_manifest::PackageJson,
) -> Result<String, Error> {
    let project_dir = path.parent().unwrap_or_else(|| Path::new("."));
    let workspace_manifests = projects::read_manifests(graph, project_dir);
    // Canonicalize to one entry per (name, version). Skip links to projects: a
    // project's place in the tree is a node of its own, below.
    let mut canonical: BTreeMap<String, &LockedPackage> = BTreeMap::new();
    for pkg in graph.packages.values() {
        if let Some(link @ LocalSource::Link(_)) = &pkg.local_source {
            if !workspace_manifests.contains_key(&normalize_dep_path(&link.path_posix())) {
                canonical.insert(crate::npm::canonical_key_from_dep_path(&pkg.dep_path), pkg);
            }
            continue;
        }
        canonical.entry(pkg.source_key()).or_insert(pkg);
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
    // What an edge can lead to, a project included.
    let mut entries = canonical.clone();
    for pkg in graph.packages.values() {
        if matches!(pkg.local_source, Some(LocalSource::Link(_))) {
            entries.entry(pkg.dep_path.clone()).or_insert(pkg);
        }
    }
    crate::npm::check_edges(path, graph, &entries)?;

    let name = manifest.name.clone().unwrap_or_default();
    let root = LockedPackage {
        dep_path: format!("{name}@{ROOT}"),
        local_source: Some(LocalSource::Link(".".into())),
        name,
        ..Default::default()
    };
    canonical.entry(root.dep_path.clone()).or_insert(&root);
    let (projects, all_roots) = Projects::new(graph, manifest, &workspace_manifests);
    for (key, project) in projects.nodes() {
        canonical.insert(key.clone(), project);
        entries.insert(key.clone(), project);
    }
    let recorded = place::recorded(&graph.bun_file.places, &projects.path_scopes());
    // Only a project's own key has sections, and few packages are projects.
    let section = |key: &str, name: &str| {
        let is_link = matches!(canonical[key].local_source, Some(LocalSource::Link(_)));
        is_link.then(|| projects.section(key, name)).flatten()
    };
    let locked: place::Places = recorded
        .iter()
        .map(|(at, it)| (at.clone(), canonical_key_from_dep_path(&it.dep_path)))
        .collect();
    let tree = place::place(path, &canonical, &all_roots, &locked, section)?;
    let entries_by_key: BTreeMap<&String, &BunPlace> =
        locked.values().zip(recorded.values().copied()).collect();
    let repairs_alone = repairs_alone(&tree, &canonical, &all_roots);
    let cloned_over_ssh = cloned_over_ssh(graph, &canonical);

    // Build the `workspaces[path]` object for each importer.
    //
    // Returns ordered `(key, value)` pairs rather than a `Map` so the
    // hand-written JSONC emitter can render them in bun's field order.
    fn build_workspace_pairs(
        pj: &aube_manifest::PackageJson,
        is_root: bool,
        ws_extras: Option<&BTreeMap<String, Value>>,
    ) -> Vec<(String, Value)> {
        let mut pairs: Vec<(String, Value)> = Vec::new();
        let given = |(field, value): (&str, Option<Value>)| Some((field.to_string(), value?));
        let (own, peers) = (own_fields(pj, is_root), peer_fields(pj));
        let modelled: Vec<&str> = own.iter().chain(&peers).map(|(field, _)| *field).collect();
        pairs.extend(own.into_iter().filter_map(given));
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
        pairs.extend(peers.into_iter().filter_map(given));
        // Re-emit unknown workspace fields (anything bun writes that
        // we don't model above) so a bun-side roundtrip preserves
        // them verbatim. The ones modelled come from package.json, and
        // are gone when it no longer has them.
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

    let mut bundled: BTreeMap<Vec<String>, &Value> = BTreeMap::new();
    for (segs, canonical_key) in &tree {
        if let Some(pkg) = canonical.get(canonical_key)
            && !bundled.contains_key(segs)
        {
            let entries = pkg.bun_bundled.iter();
            bundled.extend(entries.map(|it| ([segs.as_slice(), &it.path].concat(), &it.entry)));
        }
    }

    let mut package_entries: Vec<(Vec<String>, Value)> = Vec::new();
    for (segs, canonical_key) in &tree {
        if let Some(entry) = bundled.get(segs) {
            package_entries.push((segs.clone(), (*entry).clone()));
            continue;
        }
        let Some(pkg) = canonical.get(canonical_key).copied() else {
            continue;
        };
        if let Some(link @ LocalSource::Link(path)) = &pkg.local_source {
            // A project's dependencies are under `workspaces`, and it has no
            // entry of its own where another package has its name.
            if let Some(project) = projects.by_key(canonical_key) {
                if let Some(name) = project.name
                    && (segs.len() > 1 || !segs[0].starts_with("./"))
                {
                    let ident = format!("{name}@workspace:{}", project.path);
                    package_entries.push((segs.clone(), json!([ident])));
                }
            } else {
                // bun installs nothing for a folder it links, so the entry names none
                // of its dependencies, but it does name its commands.
                let tail = link_tail(graph, pkg, link);
                let commands = |fields: &BTreeMap<String, Value>| {
                    let bin = fields.get("bin").map(|bin| json!({ "bin": bin }));
                    let dir = || fields.get("directories")?.get("bin");
                    bin.or_else(|| dir().map(|dir| json!({ "binDir": dir })))
                };
                let own = project_dir.join(path).join("package.json");
                let commands = match aube_manifest::PackageJson::from_path(&own) {
                    _ if tail == ROOT => commands(&manifest.extra),
                    Ok(own) => commands(&own.extra),
                    // What the lockfile has of a folder that isn't here.
                    Err(_) => ["bin", "binDir"].iter().find_map(|key| {
                        let recorded = pkg.extra_meta.get(*key)?;
                        Some(json!({ (*key): recorded }))
                    }),
                };
                let ident = format!("{}@{tail}", pkg.registry_name());
                let entry = json!([ident, commands.unwrap_or_else(|| json!({}))]);
                package_entries.push((segs.clone(), entry));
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
        //
        // bun copies the manifest, as npm does: a peer edge isn't listed here, nor is a
        // repair's (`LockedPackage::manifest_peers`).
        let mut listed: BTreeMap<&String, (String, bool)> = BTreeMap::new();
        for (dep_name, dep_value) in &pkg.dependencies {
            if !pkg.declares_dependency(dep_name) || pkg.ships(dep_name) {
                continue;
            }
            let Some(key) = crate::npm::canonical_child(&entries, dep_name, dep_value) else {
                continue;
            };
            let declared = pkg.declared_dependencies.get(dep_name).cloned();
            let rendered = declared.unwrap_or_else(|| entries[&key].exact_range());
            let optional = pkg.optional_dependencies.contains_key(dep_name);
            listed.insert(dep_name, (rendered, optional));
        }
        // bun lists what the tarball ships too, and has an entry for each. Without those
        // it is left out: bun stops at a dependency that has no entry.
        for (dep_name, range) in &pkg.declared_dependencies {
            if pkg.bun_bundles(dep_name) {
                let optional = pkg.declared_optional.contains(dep_name);
                let edge = listed.entry(dep_name);
                edge.or_insert_with(|| (range.clone(), optional));
            }
        }
        let mut deps_obj = serde_json::Map::new();
        let mut opt_deps_obj = serde_json::Map::new();
        for (dep_name, (range, optional)) in listed {
            let section = match optional {
                true => &mut opt_deps_obj,
                false => &mut deps_obj,
            };
            section.insert(dep_name.clone(), Value::String(range));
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
        // slot. bun lists a peer named only in `peerDependenciesMeta`
        // with `*`.
        let mut peers = pkg.manifest_peer_dependencies_with_meta_defaults();
        let alone = pkg
            .repaired_peers()
            .filter(|(peer, _)| repairs_alone.contains(&(canonical_key.clone(), peer.as_str())));
        peers.extend(alone.map(|(peer, range)| (peer.clone(), range.clone())));
        if !peers.is_empty() {
            let map: serde_json::Map<String, Value> = peers
                .into_iter()
                .map(|(k, v)| (k, Value::String(v)))
                .collect();
            meta.insert("peerDependencies".to_string(), Value::Object(map));
        }
        // `optionalPeers` is bun's compact list form.
        let optional_peer_names: Vec<String> = pkg
            .manifest_peer_dependencies_meta()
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
        //
        // Bun itself has them for registry packages alone. It would go by them on a
        // folder, an archive or a git dependency too, and leave out a required one.
        if pkg.local_source.is_none() || pkg.optional {
            for (key, value) in [
                ("os", platform::recorded(platform::OS, &pkg.os)),
                ("cpu", platform::recorded(platform::CPU, &pkg.cpu)),
                ("libc", platform::recorded_libc(&pkg.libc)),
            ] {
                if let Some(value) = value {
                    meta.insert(key.to_string(), value);
                }
            }
        }
        // bun's own rule: the registry's flag for a registry package, any
        // install or prepare script for one from elsewhere. It goes before
        // `bin`.
        if pkg.has_install_script || pkg.has_prepare_script {
            meta.insert("hasInstallScript".to_string(), Value::Bool(true));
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
        // model on `LockedPackage`. Skip keys we've
        // already rendered to avoid duplicate slots — the serde-flatten
        // capture would include them only if the typed slot was missing.
        const MODELED_META_KEYS: &[&str] = &[
            "dependencies",
            "optionalDependencies",
            "peerDependencies",
            "optionalPeers",
            "bin",
            "os",
            "cpu",
            "libc",
            "hasInstallScript",
        ];
        for (k, v) in &pkg.extra_meta {
            // What the registry says of a package isn't in a `bun.lock`.
            let is_known = k == crate::EXTRA_PRESERVE_TARBALL_URL || k == "deprecated";
            if MODELED_META_KEYS.contains(&k.as_str()) || is_known {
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
            let ident_tail = if recorded && without_credentials(&git.url) == git.url {
                pkg.version.clone()
            } else if recorded {
                // Only the source has a login that was read.
                format!("git+{}#{commit}{directory}", git.url)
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
        } else if let Some(
            local @ (LocalSource::Directory(_)
            | LocalSource::Tarball(_)
            | LocalSource::RemoteTarball(_)),
        ) = pkg.local_source.as_ref()
        {
            let declaring = projects.declaring(segs);
            let overriding = (graph.overrides.iter())
                .filter(|(key, _)| target_name(key).is_some_and(|name| name == pkg.name))
                .map(|(_, spec)| spec.as_str());
            // bun's local tuple has no registry slot, and a registry-shaped
            // entry sends bun to the registry for a package that is not there.
            // A URL dependency keeps its URL, under npm's registry too.
            let tail = match local {
                LocalSource::RemoteTarball(remote) => remote.url.clone(),
                _ => {
                    bun_local_ident_tail(pkg, local, overriding, manifest, &declaring, project_dir)
                }
            };
            let mut elems = vec![
                Value::String(format!("{ident_name}@{tail}")),
                Value::Object(meta),
            ];
            if !matches!(local, LocalSource::Directory(_))
                && let Some(integrity) = pkg.integrity.clone().filter(|s| !s.is_empty())
            {
                elems.push(Value::String(integrity));
            }
            Value::Array(elems)
        } else {
            let ident = format!("{}@{}", ident_name, pkg.version);
            let integrity = pkg.integrity.clone().unwrap_or_default();
            // Slot 1 is the tarball URL, or `""` for one under npm's
            // registry, which a reader fetches from the registry it is
            // configured with. bun decides by the URL alone, whatever
            // registry wrote the lockfile, so a package from a custom
            // registry keeps its URL even where that registry is the
            // default.
            let registry = pkg
                .tarball_url
                .as_deref()
                .filter(|url| !under_npm_registry(url))
                .unwrap_or_default();
            let entry = [
                Value::String(ident),
                Value::String(registry.to_string()),
                Value::Object(meta),
                Value::String(integrity),
            ];
            let same_place = recorded
                .get(segs)
                .filter(|_| locked[segs] == *canonical_key);
            let recorded = same_place.or_else(|| entries_by_key.get(canonical_key));
            match recorded {
                Some(recorded) if still_holds(&recorded.entry, &entry) => {
                    Value::Array(recorded.entry.clone())
                }
                _ => Value::Array(entry.into()),
            }
        };
        package_entries.push((segs.clone(), entry));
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
        // Bun leaves them in the order of its lockfile, and adds others as the project
        // lists them.
        let listed = manifest.extra.get("patchedDependencies");
        let listed = listed.and_then(Value::as_object).into_iter();
        let listed = listed.flat_map(|listed| listed.keys());
        let mut patches = graph.patched_dependencies.clone();
        let mut obj = serde_json::Map::new();
        for selector in graph.bun_file.patches.iter().chain(listed) {
            if let Some((selector, patch)) = patches.remove_entry(selector) {
                obj.insert(selector, Value::String(patch));
            }
        }
        obj.extend(patches.into_iter().map(|(k, v)| (k, Value::String(v))));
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
    let extended = tree.values().filter_map(|key| canonical.get(key));
    let extended: BTreeMap<String, Value> = extended
        .filter(|pkg| pkg.local_source.is_none())
        .filter_map(|pkg| {
            let record = pkg.applied_extension.as_deref()?.to_bun()?;
            Some((format!("{}@{}", pkg.registry_name(), pkg.version), record))
        })
        .collect();
    if !extended.is_empty() {
        top_level_extras.push(("packageExtensions".to_string(), json!(extended)));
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
        "packageExtensions",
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

/// Whether `recorded`, a lockfile's entry for a registry package, has everything that
/// `entry` says of its dependencies. The rest is what the registry says today, such as a
/// `libc` or an install script, and Bun goes by that for a new entry alone. It also
/// keeps the names of optional dependencies that nobody can install.
fn still_holds(recorded: &[Value], entry: &[Value; 4]) -> bool {
    let [
        recorded_ident,
        recorded_registry,
        recorded_meta,
        recorded_integrity,
    ] = recorded
    else {
        return false;
    };
    let [ident, registry, meta, integrity] = entry;
    let section = |meta: &Value, name: &str| -> BTreeMap<String, Value> {
        let section = meta.get(name).and_then(Value::as_object);
        let rows = section.into_iter().flatten();
        rows.map(|(name, range)| (name.clone(), range.clone()))
            .collect()
    };
    let optional_peers = |meta: &Value| -> BTreeSet<String> {
        let names = meta.get("optionalPeers").and_then(Value::as_array);
        let names = names.into_iter().flatten().filter_map(Value::as_str);
        names.map(str::to_string).collect()
    };
    let optional = section(recorded_meta, "optionalDependencies");
    let mut still_optional = section(meta, "optionalDependencies").into_iter();
    ident == recorded_ident
        && registry == recorded_registry
        && integrity == recorded_integrity
        && section(meta, "dependencies") == section(recorded_meta, "dependencies")
        && meta.get("bundled") == recorded_meta.get("bundled")
        && still_optional.all(|(name, range)| optional.get(&name) == Some(&range))
        && (section(meta, "peerDependencies").keys())
            .eq(section(recorded_meta, "peerDependencies").keys())
        && optional_peers(meta) == optional_peers(recorded_meta)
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
fn cloned_over_ssh(
    graph: &LockfileGraph,
    canonical: &BTreeMap<String, &LockedPackage>,
) -> BTreeSet<String> {
    let direct = graph.importers.values().flatten().filter_map(|dep| {
        let key = crate::npm::canonical_key_from_dep_path(&dep.dep_path);
        Some((key, dep.specifier.as_ref()?))
    });
    let transitive = graph.packages.values().flat_map(|pkg| {
        pkg.dependencies.iter().filter_map(|(name, value)| {
            let key = crate::npm::canonical_child(canonical, name, value)?;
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
        for (key, value) in pairs {
            out.push_str(&workspace_field(key, value));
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

/// A field of a project's block. Bun puts each name of a map or a list on a line of its
/// own there, and in one line under `packages`, and has a comma after every field, the last
/// one too.
fn workspace_field(key: &str, value: &Value) -> String {
    let (open, close, lines): (_, _, Vec<String>) = match value {
        Value::Object(map) if !map.is_empty() => {
            let line = |(name, value)| format!("{}: {}", json!(name), inline_json(value, 0));
            ('{', '}', map.iter().map(line).collect())
        }
        Value::Array(names) if !names.is_empty() => {
            let line = |name| inline_json(name, 0);
            ('[', ']', names.iter().map(line).collect())
        }
        value => return format!("      {}: {},\n", json!(key), inline_json(value, 0)),
    };
    let lines: String = lines
        .iter()
        .map(|line| format!("        {line},\n"))
        .collect();
    format!("      {}: {open}\n{lines}      {close},\n", json!(key))
}

/// Serialize a JSON value inline in bun's spaced style — objects as
/// `{ "k": v, "k2": v2 }` (with a trailing space before `}` and a
/// trailing comma before the close), arrays as `["a", "b"]` (no
/// trailing comma), except the platforms of an entry (see
/// [`platform::recorded`]). Recurses into nested objects/arrays.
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
                    let value = match v {
                        Value::Array(names) if k == "os" || k == "cpu" => {
                            let names = names.iter().map(|name| format!("{name}, "));
                            format!("[ {}]", names.collect::<String>())
                        }
                        _ => inline_json(v, 0),
                    };
                    format!("{}: {value}", serde_json::to_string(k).unwrap())
                })
                .collect();
            // bun writes `{ k: v, k2: v2 }` — spaces inside, no trailing comma.
            format!("{{ {} }}", parts.join(", "))
        }
    }
}

/// The text after `name@` in the ident of a folder that is linked and no project of the
/// workspace but, at most, its root. bun writes the path from the root, with a `./` that
/// tells it from the name of a package that `bun link` registered.
fn link_tail(graph: &LockfileGraph, pkg: &LockedPackage, link: &LocalSource) -> String {
    let path = normalize_dep_path(&link.path_posix());
    if path == "." {
        return ROOT.to_string();
    }
    let registered = format!("link:{path}");
    let mut linking = graph.importers.values().flatten();
    let is_name = (!path.contains('/') || path.starts_with('@'))
        && linking
            .any(|dep| dep.dep_path == pkg.dep_path && dep.specifier.as_ref() == Some(&registered));
    if is_name || path.starts_with("../") || path == ".." || Path::new(&path).is_absolute() {
        return registered;
    }
    format!("link:./{path}")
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
    project_dir: &Path,
) -> String {
    if pkg.version.starts_with("file:") {
        return pkg.version.clone();
    }
    if matches!(local, LocalSource::Directory(_)) {
        return format!("file:{}", local.pnpm_path());
    }
    let target = local.pnpm_path();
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
            let declared = LocalSource::Tarball(rest.into());
            let declared = declared.rebase(&project_dir.join(importer), project_dir);
            (declared.pnpm_path() == target).then(|| rest.to_string())
        })
        .unwrap_or_else(|| {
            if LocalSource::path_looks_like_tarball(Path::new(&pkg.version)) {
                pkg.version.clone()
            } else {
                local.path_posix()
            }
        })
}

/// The two fields `bun.lock` has for the peers of the project `manifest` belongs to.
/// bun takes any version for a peer that only `peerDependenciesMeta` names.
pub(super) fn peer_fields(
    manifest: &aube_manifest::PackageJson,
) -> [(&'static str, Option<Value>); 2] {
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

const OWN_FIELDS: [&str; 4] = ["name", "version", "bin", "binDir"];

/// What a project's block starts with. The root's has its name alone. Bun has a version
/// only where it is a whole one, and can't read a block with another.
fn own_fields(
    manifest: &aube_manifest::PackageJson,
    is_root: bool,
) -> [(&'static str, Option<Value>); 4] {
    let member = (!is_root).then_some(manifest);
    let version = member.and_then(|it| it.version.as_deref());
    let version = version.map(|version| version.trim_start_matches('='));
    let version = version.and_then(|version| node_semver::Version::parse(version).ok());
    let bin = member.and_then(|it| match it.extra.get("bin")? {
        Value::Object(commands) => {
            let paths = commands.iter().filter(|(_, path)| path.is_string());
            let paths: serde_json::Map<_, _> = paths.map(|(k, v)| (k.clone(), v.clone())).collect();
            (!paths.is_empty()).then_some(Value::Object(paths))
        }
        path => path
            .as_str()
            .filter(|path| !path.is_empty())
            .map(Value::from),
    });
    let name = manifest.name.as_ref().filter(|name| !name.is_empty());
    let folder = member.and_then(|it| it.extra.get("directories")?.get("bin")?.as_str());
    let folder = folder.filter(|folder| bin.is_none() && !folder.is_empty());
    let [name_key, version_key, bin_key, folder_key] = OWN_FIELDS;
    [
        (name_key, name.map(|name| json!(name))),
        (
            version_key,
            version.map(|version| json!(version.to_string())),
        ),
        (bin_key, bin),
        (folder_key, folder.map(Value::from)),
    ]
}

/// The fields of `manifests` that no longer say what the `bun.lock` that `graph` was read
/// from has. Bun leaves the root's name as it is.
pub(crate) fn changed_fields<'a>(
    graph: &'a LockfileGraph,
    manifests: &'a [(String, aube_manifest::PackageJson)],
) -> Vec<ChangedField<'a>> {
    let listed = manifests.iter();
    let listed = listed.filter(|(importer, _)| graph.importers.contains_key(importer));
    listed
        .flat_map(|(importer, manifest)| {
            let recorded = graph.workspace_extra_fields.get(importer);
            let is_root = importer == ".";
            let own = own_fields(manifest, is_root).into_iter();
            let fields = own.filter(move |_| !is_root).chain(peer_fields(manifest));
            fields.filter_map(move |(field, now)| {
                let recorded = recorded.and_then(|it| it.get(field));
                (recorded != now.as_ref()).then_some(ChangedField {
                    importer,
                    field,
                    recorded,
                    now,
                })
            })
        })
        .collect()
}

/// `text`, a `bun.lock`, with the `changed` fields as they are now, each one of
/// [`own_fields`]. `None` where a block isn't as Bun writes it.
pub(crate) fn with_fields(mut text: String, changed: &[ChangedField<'_>]) -> Option<String> {
    for change in changed {
        let open = format!("\n    {}: {{\n", json!(change.importer));
        let start = text.find(&open)? + open.len();
        let end = start + text[start..].find("\n    },")? + 1;
        // A field starts at six spaces, and what it holds is indented further.
        let mut fields: Vec<(&str, String)> = Vec::new();
        for line in text[start..end].split_inclusive('\n') {
            match line.strip_prefix("      \"") {
                Some(rest) => fields.push((rest.split('"').next()?, line.to_string())),
                None => fields.last_mut()?.1.push_str(line),
            }
        }
        fields.retain(|(field, _)| *field != change.field);
        if let Some(now) = &change.now {
            let place = |field: &str| OWN_FIELDS.iter().position(|own| *own == field);
            let own = place(change.field)?;
            let before = fields
                .iter()
                .take_while(|it| place(it.0).is_some_and(|at| at < own));
            let at = before.count();
            fields.insert(at, (change.field, workspace_field(change.field, now)));
        }
        let block: String = fields.into_iter().map(|(_, text)| text).collect();
        text.replace_range(start..end, &block);
    }
    Some(text)
}

/// bun's `url_is_under_registry(url, Npm::Registry::DEFAULT_URL)`: the URL
/// starts with npm's registry and goes on at a path boundary.
fn under_npm_registry(url: &str) -> bool {
    url.strip_prefix("https://registry.npmjs.org")
        .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
}
