use super::dep_path::{
    PATCH_HASH_MARKER, alias_tail, dep_path_tail, outer_paren_segments, parse_dep_path,
    peerless_alias_target, rewrite_peer_suffix, rewrite_snapshot_alias_deps, split_peer_suffix,
    strip_patch_hash_suffix, version_to_dep_path,
};
use super::project_fields::{DEPENDENCIES_META, LINK_DIRECTORY, PUBLISH_DIRECTORY};
use super::raw::{
    RawBinSpec, RawDepSpec, RawPackageInfo, RawPnpmLockfile, RawRuntimeVariant,
    local_source_from_resolution, parse_raw_lockfile,
};
use crate::place::{Frame, on_disk};
use crate::source::{parse_git_fragment, parse_hosted_git_archive, subpath_fragment};
use crate::{
    CatalogEntry, DepType, DirectDep, Error, LocalSource, LockedPackage, LockfileGraph,
    ParseOptions, RuntimePin, RuntimeTarget, RuntimeVariant, git_commits_match, parse_git_spec,
};
use aube_util::named_registry::{split_registry_version, unaliased_version};
use aube_util::path::normalize_lexical;
use aube_util::url::without_credentials;
use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

/// Upstream aube writes a literal `link:` dep's `version:` relative to the
/// lockfile root rather than the importer, so a lockfile it wrote must not be
/// rebased again. That form is recognisable only when the specifier carries the
/// path: the version then equals the spec resolved from the importer, and
/// differs from the spec itself, which is what pnpm writes.
fn is_root_relative_link(specifier: &str, version_path: &Path, importer_path: &str) -> bool {
    let Some(spec_path) = specifier.strip_prefix("link:").map(Path::new) else {
        return false;
    };
    let version_path = normalize_lexical(version_path);
    normalize_lexical(spec_path) != version_path
        && normalize_lexical(&Path::new(importer_path).join(spec_path)) == version_path
}

/// The `lockfileVersion` major this reader understands. pnpm v9 replaced
/// the top-level `dependencies:` map and `/name@version` package keys
/// with `importers:` + `snapshots:`; every pass below assumes that
/// shape, so an older file must be rejected rather than parsed into an
/// empty graph. So must a newer one: pnpm 12's optional v13 format leaves
/// out fields that v9 always has.
pub(super) const LOCKFILE_MAJOR: u64 = 9;

/// Major component of a `lockfileVersion`. pnpm has written the value
/// both as a quoted string (`'9.0'`, `'6.0'`) and as a bare YAML float
/// (`5.4`), so both encodings are accepted.
///
/// Every dot-separated component must be digits: reading only the
/// leading component would accept `9.invalid` as version 9 and let a
/// lockfile of unknown shape through the guard. Returns `None` for
/// anything that isn't a well-formed version number, which the caller
/// treats as unsupported.
pub(super) fn lockfile_version_major(value: &yaml_serde::Value) -> Option<u64> {
    if let Some(s) = value.as_str() {
        let s = s.trim();
        let mut components = s.split('.');
        let major = components.next()?;
        if !components.all(|c| !c.is_empty() && c.bytes().all(|b| b.is_ascii_digit())) {
            return None;
        }
        return major.parse().ok();
    }
    if let Some(u) = value.as_u64() {
        return Some(u);
    }
    // A bare YAML float is numeric by construction, so truncating to
    // the major is safe here — `9.5` is a v9-family lockfile.
    let f = value.as_f64()?;
    (f.is_finite() && f >= 0.0).then_some(f.trunc() as u64)
}

/// Render a `lockfileVersion` back for the error message, preserving
/// whichever encoding the lockfile used.
fn render_lockfile_version(value: &yaml_serde::Value) -> String {
    if let Some(s) = value.as_str() {
        return s.to_string();
    }
    if let Some(u) = value.as_u64() {
        return u.to_string();
    }
    if let Some(i) = value.as_i64() {
        return i.to_string();
    }
    match value.as_f64() {
        Some(f) => f.to_string(),
        None => "(unreadable)".to_string(),
    }
}

fn unsupported_version(path: &Path, version: String) -> Error {
    let remedy = if version.starts_with("13") {
        "Remove `format: v13` under `lockfile` in pnpm-workspace.yaml and re-lock (`pnpm install`), then `aube install`."
    } else {
        "Re-lock under pnpm 9+ (`pnpm install`), then `aube install`."
    };
    Error::UnsupportedPnpmLockfileVersion {
        path: path.to_path_buf(),
        version,
        remedy,
    }
}

/// The error that [`parse`] has for the version of `content`, the lockfile at `path`,
/// without parsing the rest. A lockfile that says nothing about its version passes.
pub fn check_version(path: &Path, content: &str) -> Result<(), Error> {
    let Some(version) = declared_version(content) else {
        return Ok(());
    };
    let major = version.split('.').next().and_then(|it| it.parse().ok());
    if major == Some(LOCKFILE_MAJOR) {
        return Ok(());
    }
    Err(unsupported_version(path, version.to_string()))
}

/// The `lockfileVersion` of a `pnpm-lock.yaml`, read off its own line in the document after
/// pnpm 11's leading one. pnpm has written it quoted (`'9.0'`), bare (`5.4`) and, in the v13
/// format, as JSON.
pub(super) fn declared_version(content: &str) -> Option<&str> {
    let (_, main) = super::env::split_env_document(content);
    main.lines().find_map(|line| {
        let (key, value) = line.split_once(':')?;
        let version = value.trim_matches(|c: char| !c.is_ascii_digit());
        (key.trim().trim_matches('"') == "lockfileVersion" && !version.is_empty())
            .then_some(version)
    })
}

/// Parse a pnpm-lock.yaml file into a LockfileGraph.
pub fn parse(path: &Path) -> Result<LockfileGraph, Error> {
    parse_with_options(path, ParseOptions::default())
}

/// Erase pnpm's `(patch_hash=…)` markers from every key and dep-path
/// value the graph is built out of, before any of it is interpreted.
///
/// The marker is a write-time spelling of a patched package's identity,
/// not part of aube's dep_path model: the resolver never emits one, and
/// the writer re-derives every occurrence from
/// `patched_dependency_hashes`. Carrying it into the graph would key a
/// patched project's package table differently from the freshly
/// resolved graph it is compared against — the identity hash could
/// never match, so the no-churn write guard could never fire — and the
/// npm-alias synthesis would derive a marked alias key that no later
/// `<alias>@<version>` lookup reproduces.
fn strip_patch_hash_markers(raw: &mut RawPnpmLockfile) {
    respell_dep_paths(raw, |spelling| {
        spelling
            .contains(PATCH_HASH_MARKER)
            .then(|| strip_patch_hash_suffix(spelling))
    });
}

/// Read a directory inside a git repository from the key that names it.
///
/// pnpm records a directory of a hosted repository as the repository's archive
/// narrowed by a path, `<archive>#path:/sub`, where the graph keeps
/// `<repo>#<commit>&path:/sub`, the spelling the writer emits. Read as a plain
/// tarball it would install the repository's root. The key decides because
/// pnpm before pnpm/pnpm#12344 could leave `path:` out of the `resolution:`
/// beside it.
fn read_git_directories(raw: &mut RawPnpmLockfile) {
    respell_dep_paths(raw, |spelling| {
        let names_one = spelling.contains('#');
        names_one.then(|| respell_with_peers(spelling, &respell_git_directory))
    });
    for (key, package) in &mut raw.packages {
        if let Some(resolution) = &mut package.resolution
            && key.contains('#')
            && let Some((_, spec)) = parse_dep_path(key)
            && let Some((repo, commit, Some(subpath))) = parse_git_spec(&spec)
        {
            if resolution.tarball.take().is_some() {
                resolution.repo = Some(repo);
                resolution.commit = commit;
            }
            resolution.path = Some(subpath);
        }
    }
}

/// Give an archive that only its key has the address of that address. pnpm 10 and 11 leave it
/// out of the resolution where it is the one of the package on its own registry.
fn read_archive_addresses(raw: &mut RawPnpmLockfile) {
    for (key, package) in &mut raw.packages {
        if let Some(resolution) = &mut package.resolution
            && key.contains("://")
            && resolution.integrity.is_some()
            && resolution.tarball.is_none()
            && resolution.repo.is_none()
            && let Some((_, address)) = parse_dep_path(key)
            && address.starts_with("http")
        {
            resolution.tarball = Some(address);
        }
    }
}

/// Drop the hash beside a commit that is of no archive ([`crate::GitSource::is_hashed`]).
fn drop_hashes_of_no_archive(raw: &mut RawPnpmLockfile) {
    let resolutions = raw.packages.values_mut().flat_map(|p| &mut p.resolution);
    for resolution in resolutions.filter(|r| r.commit.is_some() && r.integrity.is_some()) {
        if let Some(LocalSource::Git(git)) = local_source_from_resolution(resolution)
            && !git.is_hashed()
        {
            resolution.integrity = None;
        }
    }
}

/// The graph's spelling of a dep path without peers that names a directory inside a git
/// repository.
fn respell_git_directory(spelling: &str) -> Option<String> {
    let (repository, fragment) = spelling.split_once('#')?;
    let (repository, commit, subpath) = match fragment.strip_prefix("path:") {
        // The commit can be an abbreviated one, which pnpm 10 kept as it
        // was declared.
        Some(subpath) => {
            let (name, archive) = repository.split_at(repository.find("https://")?);
            let (hosted, commit) = parse_hosted_git_archive(archive)?;
            let repository = format!("{name}{}", hosted.https_url());
            (Cow::Owned(repository), commit, subpath)
        }
        None => {
            let (commit, subpath) = fragment.split_once("&path:")?;
            (Cow::Borrowed(repository), commit, subpath)
        }
    };
    // pnpm writes the directory as it is, so it is encoded to be parsed.
    let subpath = subpath_fragment(subpath.trim_start_matches('/'));
    let subpath = parse_git_fragment(&subpath).subpath?;
    Some(format!(
        "{repository}#{commit}&{}",
        subpath_fragment(&subpath)
    ))
}

/// `spelling` with what `respell` gives for it and for each of its peers.
fn respell_with_peers(spelling: &str, respell: &impl Fn(&str) -> Option<String>) -> String {
    let (head, peers) = split_peer_suffix(spelling);
    let mut out = respell(head).unwrap_or_else(|| head.to_string());
    for peer in outer_paren_segments(peers) {
        let peer = respell_with_peers(&peer[1..peer.len() - 1], respell);
        out.push_str(&format!("({peer})"));
    }
    out
}

/// Give a lockfile that `lockfileDir` moved the paths of its graph, which start from the
/// project.
fn read_from_project(raw: &mut RawPnpmLockfile, frame: &Frame, path: &Path) -> Result<(), Error> {
    let importers = std::mem::take(&mut raw.importers).into_iter();
    let importers = importers.map(|(key, importer)| (frame.path(&key), key, importer));
    let (foreign, own): (Vec<_>, Vec<_>) = importers.partition(|it| frame.is_foreign(&it.0));
    if !foreign.is_empty() {
        let foreign: Vec<_> = foreign.into_iter().map(|it| it.1).collect();
        return Err(Error::OtherProjects(path.into(), foreign.join(", ")));
    }
    raw.importers = own.into_iter().map(|(own, _, it)| (own, it)).collect();
    let source = |spelling: &str| frame.source(spelling);
    respell_dep_paths(raw, |spelling| Some(respell_with_peers(spelling, &source)));
    let packages = raw.packages.values_mut();
    for resolution in packages.filter_map(|package| package.resolution.as_mut()) {
        if let Some(directory) = &mut resolution.directory {
            *directory = frame.path(directory);
        }
        if let Some(tarball) = &mut resolution.tarball
            && let Some(moved) = source(tarball)
        {
            *tarball = moved;
        }
    }
    Ok(())
}

/// Rewrite every key and dep-path value the graph is built out of for which
/// `respell` gives another spelling. A project's `link:` is none: it starts from the
/// project itself.
fn respell_dep_paths(raw: &mut RawPnpmLockfile, respell: impl Fn(&str) -> Option<String>) {
    // A key collision can only come from a hand-merged lockfile holding
    // both spellings of one package; first-wins keeps it deterministic.
    fn rekey<V>(map: &mut BTreeMap<String, V>, respell: impl Fn(&str) -> Option<String>) {
        if !map.keys().any(|key| respell(key).is_some()) {
            return;
        }
        for (key, value) in std::mem::take(map) {
            map.entry(respell(&key).unwrap_or(key)).or_insert(value);
        }
    }

    for importer in raw.importers.values_mut() {
        let specs = [
            &mut importer.dependencies,
            &mut importer.dev_dependencies,
            &mut importer.optional_dependencies,
            &mut importer.skipped_optional_dependencies,
        ];
        for spec in specs.into_iter().flatten().flat_map(BTreeMap::values_mut) {
            if !spec.version.starts_with("link:")
                && let Some(version) = respell(&spec.version)
            {
                spec.version = version;
            }
        }
    }
    rekey(&mut raw.packages, &respell);
    rekey(&mut raw.snapshots, &respell);
    for snapshot in raw.snapshots.values_mut() {
        let deps = [
            &mut snapshot.dependencies,
            &mut snapshot.optional_dependencies,
        ];
        for value in deps.into_iter().flatten().flat_map(BTreeMap::values_mut) {
            if let Some(respelled) = respell(value) {
                *value = respelled;
            }
        }
    }
}

pub fn parse_with_options(path: &Path, options: ParseOptions) -> Result<LockfileGraph, Error> {
    parse_str(path, crate::read_lockfile(path)?, options)
}

/// Parse `content`, which `path` names in errors.
pub(crate) fn parse_str(
    path: &Path,
    content: String,
    options: ParseOptions,
) -> Result<LockfileGraph, Error> {
    let frame = Frame::reading(path);
    let project_dir = path.parent().unwrap_or_else(|| Path::new("."));
    let path = &*on_disk(path);
    if !super::env::has_main_document(&content) {
        return Err(Error::NotFound(path.to_path_buf()));
    }
    // Parse the project document alone when pnpm 11+'s env document leads
    // the file, so the subset fast path still applies. A failure falls
    // back to the whole file so a diagnostic's span points into it.
    let main = match super::env::split_env_document(&content) {
        (Some(_), main) => parse_raw_lockfile(main).ok(),
        (None, _) => None,
    };
    let mut raw = match main {
        Some(raw) => raw,
        None => parse_raw_lockfile(&content)
            .map_err(|e| Error::parse_yaml_err(path, content.clone(), &e))?,
    };
    strip_patch_hash_markers(&mut raw);
    read_git_directories(&mut raw);
    read_archive_addresses(&mut raw);
    if let Some(frame) = &frame {
        read_from_project(&mut raw, frame, path)?;
    }
    drop_hashes_of_no_archive(&mut raw);

    // Version guard before any structural pass: a pre-v9 lockfile is
    // valid YAML that yields zero importers, which would otherwise
    // link nothing and exit 0.
    match lockfile_version_major(&raw.lockfile_version) {
        Some(LOCKFILE_MAJOR) => {}
        _ => {
            let version = render_lockfile_version(&raw.lockfile_version);
            return Err(unsupported_version(path, version));
        }
    }

    // Layout guard for a lockfile whose declared version does not match
    // its body: `lockfileVersion: '9.0'` over a pre-v9 body passes the
    // version check, and its root deps are then dropped on the floor —
    // the graph comes back empty and the declared dependencies go
    // unlinked.
    //
    // Two independent signatures, because either can appear alone: a
    // root-level dependency block (the only shape a `link:`/`file:`-only
    // project has, since it has no `packages:` at all), and a
    // slash-prefixed package key (`/is-odd@3.0.1` in v6,
    // `/is-odd/3.0.1` in v5). A package name cannot begin with `/`, and
    // no v9+ document puts dependencies at the root, so neither shape is
    // one pnpm or aube writes at v9.
    let legacy_marker = [
        ("dependencies", raw.dependencies.is_some()),
        ("devDependencies", raw.dev_dependencies.is_some()),
        ("optionalDependencies", raw.optional_dependencies.is_some()),
        ("specifiers", raw.specifiers.is_some()),
    ]
    .into_iter()
    .find_map(|(block, present)| present.then(|| format!("root-level `{block}:` block")))
    .or_else(|| {
        raw.packages
            .keys()
            .find(|key| key.starts_with('/'))
            .map(|key| format!("package key `{key}`"))
    });
    if let Some(marker) = legacy_marker {
        return Err(Error::PnpmLockfileLegacyLayout {
            path: path.to_path_buf(),
            version: render_lockfile_version(&raw.lockfile_version),
            marker,
        });
    }

    // Parse importers (direct deps of each workspace package).
    // We track synthesized LockedPackages for local (`file:` / `link:`)
    // deps here so the main packages loop below doesn't try to process
    // them off the canonical lockfile key.
    let mut importers = BTreeMap::new();
    let mut local_packages: BTreeMap<String, LockedPackage> = BTreeMap::new();
    let mut local_importers: BTreeMap<String, String> = BTreeMap::new();
    let mut local_snapshot_keys: BTreeMap<String, String> = BTreeMap::new();
    let mut all_local_snapshot_keys: std::collections::HashSet<String> =
        std::collections::HashSet::new();
    let mut workspace_extra_fields = BTreeMap::new();
    let mut skipped_optional_dependencies: BTreeMap<String, BTreeMap<String, String>> =
        BTreeMap::new();
    // pnpm v9 encodes npm-aliases implicitly: the importer key is
    // the alias (`express-fork`), `specifier:` carries `npm:<real>@<range>`,
    // and `version:` is `<real>@<resolved>`. There is no `aliasOf:`
    // field — that's an aube-specific writer extension. We record
    // each alias here and synthesize an alias-keyed LockedPackage
    // after the canonical packages loop, mirroring the shape the
    // resolver-fresh path emits so the linker stays single-shape.
    // Tuple: (alias_dep_path, real_dep_path, alias_name, real_name).
    let mut alias_remaps: Vec<(String, String, String, String)> = Vec::new();

    // pnpm 10.14+ records `devEngines.runtime` pins as synthetic
    // importer deps whose specifier/version carry a `runtime:` prefix
    // (`node: {specifier: runtime:^24.4.0, version: runtime:24.4.1}`).
    // Those are not packages — route them into `graph.runtimes`
    // instead of `DirectDep`s so the resolver/linker never tries to
    // fetch `node` from the npm registry. The artifacts are filled in
    // from the packages section below.
    let mut runtimes: BTreeMap<String, BTreeMap<String, RuntimePin>> = BTreeMap::new();
    let mut record_runtime =
        |importer: &str, name: &str, info: &RawDepSpec, dep_type: DepType| -> bool {
            let Some(version) = info.version.strip_prefix("runtime:") else {
                return false;
            };
            let specifier = info
                .specifier
                .strip_prefix("runtime:")
                .unwrap_or(&info.specifier);
            let pin = RuntimePin {
                specifier: specifier.to_string(),
                version: version.to_string(),
                dev: matches!(dep_type, DepType::Dev),
                ..Default::default()
            };
            let own = runtimes.entry(importer.to_string()).or_default();
            own.insert(name.to_string(), pin);
            true
        };

    let mut push_direct = |deps: &mut Vec<DirectDep>,
                           alias_remaps: &mut Vec<(String, String, String, String)>,
                           importer_path: &str,
                           name: &str,
                           info: &RawDepSpec,
                           dep_type: DepType| {
        // pnpm appends a `(peer@ver)` suffix to the importer
        // `version:` of URL- and git-based direct deps when the
        // resolved snapshot carries peer context, the same way it
        // does for semver versions. `LocalSource::parse` treats the
        // whole string as the URL, so a RemoteTarballSource built
        // from the raw value fetches `…/tar.gz/SHA(peer@ver)` and
        // 404s. Strip it here so the URL that reaches the fetcher
        // and the dep_path hash are both peer-context-free —
        // consistent with what `parse_dep_path` does for snapshot
        // keys downstream. The key keeps it: consumed with two sets of peers,
        // the package is two entries, each linking its own.
        let classify_version = info.version.split('(').next().unwrap_or(&info.version);
        let peer_suffix = &info.version[classify_version.len()..];
        if let Some(local) = LocalSource::parse(classify_version, Path::new("")) {
            // `Path::new("")` means tarball-vs-dir classification is
            // skipped; we default to Directory and rely on the
            // resolver's on-disk re-read for the authoritative source
            // type during a subsequent `aube install` (lockfile-only
            // path never materializes local deps anyway before the
            // fetch step re-classifies).
            //
            // Re-classify Directory → Tarball if the path looks
            // like a tarball filename, so `.tgz`/`.tar.gz`
            // targets round-trip correctly even when the file
            // isn't present at parse time. The filename
            // heuristic lives on `LocalSource` so this stays in
            // lockstep with `LocalSource::parse`.
            let local = match local {
                LocalSource::Directory(p) if LocalSource::path_looks_like_tarball(&p) => {
                    LocalSource::Tarball(p)
                }
                // Importer `version:` for git deps is the canonical
                // `<url>#<commit>` form pnpm writes. The parser
                // puts the `<commit>` into `committish`; since
                // this is a lockfile round-trip (not a raw user
                // spec), treat it as the pinned commit.
                LocalSource::Git(mut g) if g.resolved.is_empty() => {
                    if let Some(c) = g.committish.take() {
                        g.resolved = c;
                    }
                    LocalSource::Git(g)
                }
                other => other,
            };
            let snapshot_key = format!("{name}@{}{peer_suffix}", local.specifier());
            // pnpm anchors the two local protocols differently: a `link:`
            // version is relative to its importer, a `file:` version (directory
            // or tarball) to the lockfile directory (`fromLocal` in pnpm's
            // local-resolver). So only `link:` is rebased to root, whatever the
            // specifier was — a literal `link:`, `workspace:`, or a plain semver
            // range pnpm resolved to a workspace sibling (dub's
            // `@dub/embed-react` -> `@dub/embed-core: ^0.0.18`). Nub's writer
            // uses the same anchoring.
            let should_rebase = importer_path != "."
                && match &local {
                    LocalSource::Link(version_path) => {
                        !is_root_relative_link(&info.specifier, version_path, importer_path)
                    }
                    _ => false,
                };
            let local = if should_rebase {
                local.rebase(Path::new(importer_path), Path::new(""))
            } else {
                local
            };
            let dep_path = format!("{}{peer_suffix}", local.dep_path(name));
            deps.push(DirectDep {
                name: name.to_string(),
                dep_path: dep_path.clone(),
                dep_type,
                specifier: Some(info.specifier.clone()),
            });
            local_packages
                .entry(dep_path.clone())
                .or_insert_with(|| LockedPackage {
                    dep_path: dep_path.clone(),
                    ..LockedPackage::without_version(name, local)
                });
            if should_rebase {
                local_importers
                    .entry(dep_path.clone())
                    .or_insert_with(|| importer_path.to_string());
            }
            local_snapshot_keys
                .entry(dep_path)
                .or_insert_with(|| snapshot_key.clone());
            all_local_snapshot_keys.insert(snapshot_key);
        } else {
            // Detect npm-aliased deps purely from the shape of
            // `version:`. pnpm encodes aliases as
            // `<real_name>@<resolved>(peers…)` regardless of how the
            // alias was declared:
            //   - direct:  `specifier: npm:beamcoder-prebuild@0.7.1`
            //   - catalog: `specifier: 'catalog:'` (the alias lives
            //              in `pnpm-workspace.yaml#catalog`)
            // The earlier `specifier.starts_with("npm:")` gate missed
            // the catalog flavor and silently dropped those deps.
            // Strip any peer suffix before parsing so `version:
            // 18.2.0(react@18.2.0)` (a regular dep with peers) does
            // not parse as `name="18.2.0(react"`.
            let bare_version = info
                .version
                .split('(')
                .next()
                .unwrap_or(info.version.as_str());
            let dep_path = if let Some((real_name, resolved)) = parse_dep_path(bare_version)
                && real_name != name
            {
                let peer_suffix = info
                    .version
                    .find('(')
                    .map(|i| &info.version[i..])
                    .unwrap_or("");
                let resolved = format!("{resolved}{peer_suffix}");
                let alias_dep_path = format!("{name}@{}", alias_tail(&real_name, &resolved));
                let real_dep_path = info.version.clone();
                alias_remaps.push((
                    alias_dep_path.clone(),
                    real_dep_path,
                    name.to_string(),
                    real_name,
                ));
                alias_dep_path
            } else {
                // Nub through 0.11.5 kept the name of a dependency aliased to
                // itself (`version: foo@1.0.0`), which pnpm leaves out.
                version_to_dep_path(name, dep_path_tail(&info.version, name))
            };
            deps.push(DirectDep {
                name: name.to_string(),
                dep_path,
                dep_type,
                specifier: Some(info.specifier.clone()),
            });
        }
    };

    for (importer_path, importer) in &raw.importers {
        // pnpm writes the workspace root as either `'.'` (most
        // common / current) or `''` (seen on v9 lockfiles in the
        // wild, e.g. npmx.dev). Both mean "the repo root" — we key
        // the graph on `.` everywhere downstream (linker, filters,
        // stats), so normalize at parse time and keep the rest of
        // the pipeline single-shape.
        let importer_path = if importer_path.is_empty() {
            "."
        } else {
            importer_path.as_str()
        };

        // Guard against a malformed lockfile that writes both `''`
        // and `'.'` for root — `BTreeMap` iteration visits `''`
        // first, so the real `'.'` entry would otherwise silently
        // overwrite the normalized empty-key entry. pnpm never
        // emits this, but skipping the second visit is cheap and
        // makes the intent explicit.
        if importers.contains_key(importer_path) {
            continue;
        }

        let mut deps = Vec::new();

        if let Some(ref d) = importer.dependencies {
            for (name, info) in d {
                if record_runtime(importer_path, name, info, DepType::Production) {
                    continue;
                }
                push_direct(
                    &mut deps,
                    &mut alias_remaps,
                    importer_path,
                    name,
                    info,
                    DepType::Production,
                );
            }
        }
        if let Some(ref d) = importer.dev_dependencies {
            for (name, info) in d {
                if record_runtime(importer_path, name, info, DepType::Dev) {
                    continue;
                }
                push_direct(
                    &mut deps,
                    &mut alias_remaps,
                    importer_path,
                    name,
                    info,
                    DepType::Dev,
                );
            }
        }
        if let Some(ref d) = importer.optional_dependencies {
            for (name, info) in d {
                if record_runtime(importer_path, name, info, DepType::Optional) {
                    continue;
                }
                push_direct(
                    &mut deps,
                    &mut alias_remaps,
                    importer_path,
                    name,
                    info,
                    DepType::Optional,
                );
            }
        }

        if let Some(ref d) = importer.skipped_optional_dependencies
            && !d.is_empty()
        {
            let mut map = BTreeMap::new();
            for (name, info) in d {
                map.insert(name.clone(), info.specifier.clone());
            }
            skipped_optional_dependencies.insert(importer_path.to_string(), map);
        }

        let fields = [
            (DEPENDENCIES_META, &importer.dependencies_meta),
            (LINK_DIRECTORY, &importer.link_directory),
            (PUBLISH_DIRECTORY, &importer.publish_directory),
        ];
        let fields: BTreeMap<_, _> = fields
            .into_iter()
            .filter_map(|(name, value)| Some((name.to_string(), value.clone()?)))
            .collect();
        if !fields.is_empty() {
            workspace_extra_fields.insert(importer_path.to_string(), fields);
        }

        importers.insert(importer_path.to_string(), deps);
    }

    // pnpm v9 splits packages (canonical, keyed by `name@version`) from
    // snapshots (contextualized, keyed by the full dep_path with any
    // `(peer@ver)` suffix). The LockfileGraph needs one entry per snapshot
    // — the same canonical package can produce multiple snapshots when
    // different parts of the tree resolve its peers differently.
    //
    // If `snapshots:` is missing (older aube lockfiles where we wrote
    // everything into packages), fall back to iterating packages directly.
    let mut packages = BTreeMap::new();

    // Harvest snapshot dependencies for any local (`file:`) package
    // that showed up in the importers loop. The canonical snapshot
    // key for a local dep is `<name>@<specifier>` — e.g.
    // `foo@file:./vendor/foo` — so we construct it from each
    // synthesized entry and pull its `dependencies` block out of the
    // raw snapshots map.
    for local_pkg in local_packages.values_mut() {
        if let Some(ref local) = local_pkg.local_source {
            let canonical = format!("{}@{}", local_pkg.name, local.specifier());
            let snapshot_key = local_snapshot_keys
                .get(&local_pkg.dep_path)
                .map(String::as_str)
                .unwrap_or(canonical.as_str());
            // URL-based direct deps have their peer-context suffix
            // stripped (see `push_direct`), but the matching snapshot
            // entry pnpm wrote still carries the suffix. Fall back to
            // any snapshot whose peer-stripped canonical matches so
            // transitive dependency metadata still flows through.
            let snap = raw
                .snapshots
                .get(snapshot_key)
                .or_else(|| {
                    if snapshot_key == canonical {
                        None
                    } else {
                        raw.snapshots.get(&canonical)
                    }
                })
                .or_else(|| {
                    raw.snapshots.iter().find_map(|(k, v)| {
                        parse_dep_path(k)
                            .filter(|(n, ver)| format!("{n}@{ver}") == canonical)
                            .map(|_| v)
                    })
                });
            if let Some(snap) = snap
                && let Some(mut deps) = snap.dependencies.clone()
            {
                rewrite_snapshot_alias_deps(&mut deps, &mut alias_remaps);
                local_pkg.dependencies = deps;
            }
            if let Some(snap) = snap
                && let Some(mut opt_deps) = snap.optional_dependencies.clone()
            {
                rewrite_snapshot_alias_deps(&mut opt_deps, &mut alias_remaps);
                local_pkg.dependencies.extend(opt_deps.clone());
                local_pkg.optional_dependencies = opt_deps;
            }
            // Prefer the authoritative LocalSource classification
            // from the `resolution:` block over the guess the
            // importers loop made from the bare specifier. For git
            // deps, preserve any `path:` selector already captured
            // from the importer's `version:` URL — pnpm v9 encodes
            // the subpath in the snapshot key and doesn't always
            // echo it on the resolution block.
            let pkg_info = raw.packages.get(&canonical).or_else(|| {
                let written = format!("{}@{}", local_pkg.name, local.pnpm_specifier());
                raw.packages.get(&written)
            });
            let pkg_info = pkg_info.or_else(|| match local {
                LocalSource::Git(git) => raw.packages.iter().find_map(|(key, pkg_info)| {
                    parse_dep_path(key)
                        .filter(|(name, _)| name == &local_pkg.name)
                        .and(pkg_info.resolution.as_ref())
                        .and_then(local_source_from_resolution)
                        .and_then(|candidate| match candidate {
                            LocalSource::Git(candidate)
                                if candidate.same_commit(git)
                                    && candidate.subpath == git.subpath =>
                            {
                                Some(pkg_info)
                            }
                            _ => None,
                        })
                }),
                LocalSource::RemoteTarball(tarball) => {
                    raw.packages.iter().find_map(|(key, pkg_info)| {
                        parse_dep_path(key)
                            .filter(|(name, _)| name == &local_pkg.name)
                            .and(pkg_info.resolution.as_ref())
                            .and_then(local_source_from_resolution)
                            .and_then(|candidate| match candidate {
                                LocalSource::RemoteTarball(candidate)
                                    if candidate.url == tarball.url =>
                                {
                                    Some(pkg_info)
                                }
                                _ => None,
                            })
                    })
                }
                _ => None,
            });
            // The main package loop below skips these entries, so what the
            // writer persisted for them is restored here or nowhere. Platform
            // arrays decide whether a direct URL optional survives
            // `filter_graph` on this host; peers decide what the linker places
            // beside it.
            let mut recorded = RawPackageInfo::recorded(pkg_info, snap);
            // pnpm records the real semver of a package keyed by its source
            // (git clone, remote tarball, hosted-git codeload archive) on the
            // `packages:` entry's `version:` field, since the dep-path key is a
            // URL rather than a `name@semver` pin. The importer loop seeds these
            // with a `0.0.0` placeholder; lift the recorded semver here so a
            // conversion writer (yarn's `version "x.y.z"`, bun's `name@x.y.z`
            // for non-git tarballs) emits the real version instead of
            // `0.0.0` — which yarn frozen-rejects on a git dep.
            match pkg_info.and_then(|info| info.version.as_ref()) {
                Some(version) => local_pkg.version = version.clone(),
                None => recorded.version_unrecorded = true,
            }
            *local_pkg = LockedPackage {
                name: std::mem::take(&mut local_pkg.name),
                version: std::mem::take(&mut local_pkg.version),
                dep_path: std::mem::take(&mut local_pkg.dep_path),
                dependencies: std::mem::take(&mut local_pkg.dependencies),
                optional_dependencies: std::mem::take(&mut local_pkg.optional_dependencies),
                local_source: local_pkg.local_source.take(),
                ..recorded
            };
            if let Some(pkg_info) = pkg_info
                && let Some(ref res) = pkg_info.resolution
                && let Some(mut ls) = local_source_from_resolution(res)
            {
                if let Some(importer_path) = local_importers.get(&local_pkg.dep_path) {
                    ls = ls.rebase(Path::new(importer_path), Path::new(""));
                }
                if matches!(
                    ls,
                    LocalSource::Git(_) | LocalSource::RemoteTarball(_) | LocalSource::Tarball(_)
                ) {
                    local_pkg.integrity = res.integrity.clone();
                }
                if let LocalSource::Git(ref mut g) = ls
                    && let Some(LocalSource::Git(prior)) = &local_pkg.local_source
                {
                    if git_commits_match(&g.resolved, &prior.resolved) {
                        g.resolved = prior.resolved.clone();
                    }
                    if g.subpath.is_none() {
                        g.subpath = prior.subpath.clone();
                    }
                }
                local_pkg.local_source = Some(ls);
            }
        }
    }
    // Rebuild keys in case the local_source rewrite above changed
    // the classification — kind alone doesn't affect the encoded
    // dep_path (the hash is over the path string only), but the
    // `resolution:` block can also hand us a *different path* than
    // the importer's specifier, which does. Recompute both the map
    // key and the struct field from the final `local_source` so
    // `graph.packages.get(&dep.dep_path)` stays consistent with how
    // DirectDeps were keyed up in the importer loop above. Resolution
    // metadata can refine the importer `version:` form (for example,
    // preserving a `git+ssh://` repo URL), so update DirectDeps for
    // any key that shifts during reclassification.
    let mut rekeyed: BTreeMap<String, LockedPackage> = BTreeMap::new();
    let mut local_rekeys: BTreeMap<String, String> = BTreeMap::new();
    for (old_key, mut pkg) in local_packages {
        let peer_suffix = old_key.find('(').map_or("", |i| &old_key[i..]);
        let new_key = format!(
            "{}{peer_suffix}",
            pkg.local_source.as_ref().unwrap().dep_path(&pkg.name)
        );
        pkg.dep_path = new_key.clone();
        if old_key != new_key {
            local_rekeys.insert(old_key, new_key.clone());
        }
        rekeyed.insert(new_key, pkg);
    }
    let local_packages = rekeyed;
    if !local_rekeys.is_empty() {
        for deps in importers.values_mut() {
            for dep in deps {
                if let Some(new_key) = local_rekeys.get(&dep.dep_path) {
                    dep.dep_path.clone_from(new_key);
                }
            }
        }
    }
    // Canonical keys the main loop should ignore — those are the
    // snapshot keys we already absorbed above.
    let mut local_canonical_keys: std::collections::HashSet<String> = local_packages
        .values()
        .filter(|p| !p.dep_path.contains('('))
        .filter_map(|p| {
            p.local_source
                .as_ref()
                .map(|l| format!("{}@{}", p.name, l.specifier()))
        })
        .collect();
    local_canonical_keys.extend(all_local_snapshot_keys);

    let snapshot_keys: Vec<String> = if raw.snapshots.is_empty() {
        raw.packages.keys().cloned().collect()
    } else {
        raw.snapshots.keys().cloned().collect()
    };

    let mut registries_in_keys = false;
    for dep_path in snapshot_keys {
        if local_canonical_keys.contains(&dep_path) {
            continue;
        }
        let (name, version) = parse_dep_path(&dep_path)
            .ok_or_else(|| Error::parse(path, format!("invalid dep path: {dep_path}")))?;
        // Runtime pin entries (`node@runtime:24.4.1`) are not packages
        // — they're absorbed into `graph.runtimes` below. Skipping them
        // here keeps them out of the package table so the fetch/link
        // pipeline never sees them.
        if version.starts_with("runtime:") {
            continue;
        }
        // Look up the canonical package entry by stripping any peer suffix.
        let canonical_key = version_to_dep_path(&name, &version);
        let pkg_info = raw
            .packages
            .get(&canonical_key)
            .or_else(|| raw.packages.get(&dep_path));

        let integrity = pkg_info
            .and_then(|p| p.resolution.as_ref())
            .and_then(|r| r.integrity.clone());

        // Registry packages record a `tarball:` URL only when
        // `lockfileIncludeTarballUrl=true` was active at write time.
        // Preserve it on read so the round-trip writes the same URL
        // back without having to reconsult the registry client.
        //
        // pnpm also writes a `tarball:` entry for non-registry transitive
        // deps whose key is a URL (remote tarball from a github override,
        // pkg.pr.new, etc.) — capture those on the same field so the
        // install path can fetch them verbatim instead of deriving a
        // registry URL that would 404.
        let tarball_url = pkg_info
            .and_then(|p| p.resolution.as_ref())
            .and_then(|r| r.tarball.as_ref())
            .filter(|t| t.starts_with("http://") || t.starts_with("https://"))
            .cloned();
        let registry_git_hosted = pkg_info
            .and_then(|p| p.resolution.as_ref())
            .is_some_and(|r| r.git_hosted);

        let version_is_http_url = version.starts_with("http://") || version.starts_with("https://");
        let dep_path_git_commit = git_commit_from_dep_path_version(&version).map(str::to_string);
        // Reclassify transitive URL-keyed entries — github forks,
        // pkg.pr.new, `file:` targets — so they round-trip with the
        // right `local_source`. Without this, the install path sees
        // `local_source: None` + a URL-form version and tries to
        // fetch the dep from the npm registry (404).
        let local_source = pkg_info
            .and_then(|p| p.resolution.as_ref())
            .and_then(local_source_from_resolution);
        let local_source = local_source.map(|mut source| {
            if let LocalSource::Git(git) = &mut source
                && let Some(commit) = dep_path_git_commit.as_deref()
                && git_commits_match(&git.resolved, commit)
            {
                git.resolved = commit.to_string();
            }
            source
        });
        // `lockfileIncludeTarballUrl` puts registry tarball URLs on
        // ordinary `name@version` entries; only URL-keyed entries are
        // true remote-tarball deps.
        let local_source = match local_source {
            Some(LocalSource::RemoteTarball(_)) if !version_is_http_url => None,
            other => other,
        };
        // The key of a package from outside the registry ends in where it comes
        // from, and pnpm writes its version beside the resolution, except for a
        // directory. Without one, an archive keeps its URL, which the install
        // knows not to check against the package's own manifest.
        let recorded_version = pkg_info
            .filter(|_| local_source.is_some())
            .and_then(|p| p.version.clone());
        let version_unrecorded = local_source.is_some() && recorded_version.is_none();
        let named = split_registry_version(&version).map(|(_, plain)| plain.to_string());
        registries_in_keys |= named.is_some();
        let version = recorded_version
            .or(named)
            .unwrap_or_else(|| match &local_source {
                None => version,
                Some(LocalSource::RemoteTarball(_)) => without_credentials(&version),
                Some(_) => "0.0.0".to_string(),
            });

        let snapshot = raw.snapshots.get(&dep_path);
        let mut optional_dependencies = snapshot
            .and_then(|s| s.optional_dependencies.clone())
            .unwrap_or_default();
        let mut dependencies = snapshot
            .and_then(|s| s.dependencies.clone())
            .unwrap_or_default();
        rewrite_snapshot_alias_deps(&mut dependencies, &mut alias_remaps);
        rewrite_snapshot_alias_deps(&mut optional_dependencies, &mut alias_remaps);
        dependencies.extend(optional_dependencies.clone());
        let mut recorded = RawPackageInfo::recorded(pkg_info, snapshot);
        recorded.version_unrecorded = version_unrecorded;
        // An archive has its address in the key. Marked, it would hand the address on to the
        // registry's package of that version when a resolve replaces it by that.
        if local_source.is_none()
            && tarball_url
                .as_deref()
                .is_some_and(crate::is_outside_npm_registry)
        {
            recorded.extra_meta.insert(
                crate::EXTRA_PRESERVE_TARBALL_URL.to_string(),
                serde_json::Value::Bool(true),
            );
        }
        // Not an alias when it names the package itself.
        recorded.alias_of = recorded.alias_of.filter(|real| *real != name);
        if options.strict_store_integrity
            && integrity.is_none()
            && resolution_requires_integrity(
                pkg_info.and_then(|p| p.resolution.as_ref()),
                &local_source,
            )
        {
            return Err(Error::parse(
                path,
                format!(
                    "lockfile entry {dep_path:?} has a remote tarball resolution without integrity"
                ),
            ));
        }

        packages.insert(
            dep_path.clone(),
            LockedPackage {
                name,
                version,
                integrity,
                dependencies,
                optional_dependencies,
                dep_path,
                local_source,
                tarball_url,
                registry_git_hosted,
                // The rest stays at its default: pnpm's format records
                // neither declared ranges (npm / yarn / bun writers fall
                // back to the resolved pins), nor license or funding (npm
                // writers skip them), nor npm's verbatim flags. The resolver
                // re-derives `force_tarball_url`, and `tarball_url` above
                // already carries the URL a frozen install fetches from.
                ..recorded
            },
        );
    }

    // Bridge from the lockfile-canonical spelling of each
    // importer-declared local package (`<name>@<specifier>`, e.g.
    // `pkg@file:vendor/pkg` — the exact string an npm-alias
    // `version:` or a rewritten transitive alias value references)
    // to the final hashed key the package is stored under. Needed
    // by the alias synthesis below: aliases whose target is a
    // `file:` package reference it by the canonical spelling, but
    // `local_packages` is keyed by `LocalSource::dep_path` hashes. Values carry no
    // peer suffix: that comes from whichever edge or alias refers to the package.
    let peerless = |key: &str| key.split('(').next().unwrap_or(key).to_string();
    let local_by_canonical: BTreeMap<String, String> = {
        let mut m = BTreeMap::new();
        for pkg in local_packages.values() {
            if let Some(l) = &pkg.local_source {
                m.insert(
                    format!("{}@{}", pkg.name, l.specifier()),
                    l.dep_path(&pkg.name),
                );
            }
        }
        // The snapshot keys recorded at importer-parse time cover
        // spellings that a later resolution-block refinement or
        // importer rebase no longer reproduces from the final
        // `local_source`.
        for (dep_path, snapshot_key) in &local_snapshot_keys {
            let final_key = local_rekeys.get(dep_path).unwrap_or(dep_path);
            m.entry(peerless(snapshot_key))
                .or_insert_with(|| peerless(final_key));
        }
        m
    };

    // Merge the synthesized local (`file:`/`link:`) packages in
    // *before* alias synthesis so alias targets can resolve against
    // them. No same-key collision is possible: the main loop above
    // skips every key in `local_canonical_keys`.
    for (k, v) in local_packages {
        packages.insert(k, v);
    }

    // Synthesize alias-keyed LockedPackages for npm-aliased importer
    // deps. pnpm v9 only writes the canonical (real-name-keyed) entry
    // in `packages:`; we clone it under the alias dep_path with
    // `name=alias` and `alias_of=Some(real)` so the linker — which
    // already supports this shape via the resolver-fresh path — can
    // create `node_modules/<alias>` symlinks correctly.
    //
    // Aliases targeting an importer-declared *local* (`file:`)
    // package — pnpm writes `version: <real>@file:<path>` when a
    // local dep is consumed under a different in-tree name, e.g.
    // vite's playground/ssr-deps fixtures — get the same treatment,
    // except the clone is keyed like every other local package
    // (`LocalSource::dep_path(alias)`, the hashed form that is safe
    // as a filesystem name) and every reference to the raw alias
    // spelling is remapped afterwards.
    let mut alias_local_renames: BTreeMap<String, String> = BTreeMap::new();
    // Canonical keys the loop below cloned an alias out of. Collected so the
    // orphan sweep after it can drop the ones nothing else references — see
    // the sweep for why.
    let mut alias_clone_sources: BTreeSet<String> = BTreeSet::new();
    for (alias_dep_path, real_dep_path, alias_name, real_name) in alias_remaps {
        // Skip if the alias entry already exists (aube-written
        // lockfile that emitted both `aliasOf:` and an alias-keyed
        // packages entry), or if an earlier remap for the same
        // alias spelling already synthesized the local clone.
        if packages.contains_key(&alias_dep_path)
            || alias_local_renames.contains_key(&alias_dep_path)
        {
            continue;
        }
        let bare_real = peerless(&real_dep_path);
        let real_peers = &real_dep_path[bare_real.len()..];
        let local_target = local_by_canonical.get(&bare_real).and_then(|key| {
            packages
                .get(&format!("{key}{real_peers}"))
                .map(|pkg| (pkg, real_peers))
                .or_else(|| packages.get(key).map(|pkg| (pkg, "")))
        });
        if let Some((real_pkg, peer_suffix)) = local_target
            && let Some(local) = real_pkg.local_source.clone()
        {
            let final_alias_key = format!("{}{peer_suffix}", local.dep_path(&alias_name));
            let mut aliased = real_pkg.clone();
            aliased.name = alias_name;
            aliased.dep_path = final_alias_key.clone();
            aliased.alias_of = Some(real_name);
            alias_local_renames.insert(alias_dep_path, final_alias_key.clone());
            packages.insert(final_alias_key, aliased);
            continue;
        }
        let Some(real_pkg) = packages
            .get(&real_dep_path)
            .or_else(|| peerless_alias_target(&packages, &real_dep_path))
            .or_else(|| {
                // An edge can name the package that a file of an older Nub keys by the alias.
                let version = unaliased_version(dep_path_tail(&alias_dep_path, &alias_name));
                let keyed = packages.get(&version_to_dep_path(&alias_name, version))?;
                (keyed.alias_of.as_ref() == Some(&real_name)).then_some(keyed)
            })
        else {
            return Err(Error::parse(
                path,
                format!(
                    "npm-alias references missing package {real_dep_path} (alias dep_path: {alias_dep_path})"
                ),
            ));
        };
        // Record the key actually cloned from — `peerless_alias_target`
        // may resolve to a peerless variant rather than `real_dep_path`.
        alias_clone_sources.insert(real_pkg.dep_path.clone());
        let mut aliased = real_pkg.clone();
        aliased.name = alias_name;
        aliased.dep_path = alias_dep_path.clone();
        aliased.alias_of = Some(real_name);
        packages.insert(alias_dep_path, aliased);
    }

    // Point every reference at the rekeyed local-alias entries: the
    // importer DirectDeps and the snapshot dep values were written
    // with the raw `<alias>@file:<path>` spelling before the hashed
    // key existed.
    if !alias_local_renames.is_empty() {
        for deps in importers.values_mut() {
            for dep in deps {
                if let Some(new_key) = alias_local_renames.get(&dep.dep_path) {
                    dep.dep_path.clone_from(new_key);
                }
            }
        }
        for pkg in packages.values_mut() {
            for map in [&mut pkg.dependencies, &mut pkg.optional_dependencies] {
                for (dep_name, value) in map.iter_mut() {
                    let referenced = format!("{dep_name}@{value}");
                    if let Some(new_key) = alias_local_renames.get(&referenced) {
                        *value = dep_path_tail(new_key, dep_name).to_string();
                    }
                }
            }
        }
    }

    // Same for an importer-declared local package that another package also
    // depends on (root -> `file:./a`, `file:./b`; `a` -> `file:../b`). The
    // snapshot edge keeps the lockfile spelling `file:./b`, but the package was
    // re-keyed to the hashed `b@file+<hash>`, so no graph key carries that
    // spelling and every `resolve_dep_edge` walker dropped the edge: the linker
    // wrote a dangling sibling symlink, and optional marking treated a
    // required package as optional-only. A fresh resolve stores the hashed
    // tail, and the writer renders it back to `file:`, so this matches both.
    // Git and remote-tarball edges keep their values: they already resolve
    // through `shared_local_dep_path`.
    let file_source_key = |pkg: &LockedPackage| match &pkg.local_source {
        Some(local @ (LocalSource::Directory(_) | LocalSource::Tarball(_))) => {
            Some(local.dep_path(&pkg.name))
        }
        _ => None,
    };
    let file_sources: BTreeSet<String> = packages.values().filter_map(file_source_key).collect();
    let mut file_local_keys: BTreeMap<String, String> = local_by_canonical
        .iter()
        .filter(|(_, key)| file_sources.contains(*key))
        .map(|(canonical, key)| (canonical.clone(), key.clone()))
        .collect();
    // A local package only other packages depend on, or an alias of one, reaches
    // here under its lockfile key (`b@file:./b`). A fresh resolve hashes that key
    // too, and the package's parents hash theirs from it, so without this a
    // project re-keys on every re-resolve: `dedupe --check` fails forever, and
    // the shared store holds a second copy of each parent.
    let transitive_local_keys: Vec<String> = packages
        .iter()
        .filter(|(key, pkg)| file_source_key(pkg).is_some_and(|source| peerless(key) != source))
        .map(|(key, _)| key.clone())
        .collect();
    for key in transitive_local_keys {
        let Some(mut pkg) = packages.remove(&key) else {
            continue;
        };
        let Some(source_key) = file_source_key(&pkg) else {
            continue;
        };
        let final_key = format!("{source_key}{}", &key[peerless(&key).len()..]);
        if alias_clone_sources.remove(&key) {
            alias_clone_sources.insert(final_key.clone());
        }
        pkg.dep_path = final_key.clone();
        for dep in importers.values_mut().flatten() {
            if dep.dep_path == key {
                dep.dep_path.clone_from(&final_key);
            }
        }
        file_local_keys.insert(peerless(&key), source_key);
        packages.entry(final_key).or_insert(pkg);
    }
    // pnpm keeps a `link:` target out of `packages:`, so the edge is its only
    // record. It is relative to the lockfile directory on every parent, a directory
    // parent's own dependency included: pnpm 10 and 12 link it from there. Build the
    // package a fresh resolve stores, or the edge reaches nothing.
    let mut link_targets: BTreeMap<String, LockedPackage> = BTreeMap::new();
    for pkg in packages.values_mut() {
        for map in [&mut pkg.dependencies, &mut pkg.optional_dependencies] {
            for (dep_name, value) in map.iter_mut() {
                let bare = value.split('(').next().unwrap_or(value);
                if let Some(key) = file_local_keys.get(&format!("{dep_name}@{bare}")) {
                    *value = format!("{}{}", dep_path_tail(key, dep_name), &value[bare.len()..]);
                } else if let Some(target) = bare.strip_prefix("link:") {
                    let local = LocalSource::Link(normalize_lexical(Path::new(target)));
                    let key = local.dep_path(dep_name);
                    *value = dep_path_tail(&key, dep_name).to_string();
                    link_targets
                        .entry(key)
                        .or_insert_with(|| LockedPackage::without_version(dep_name, local));
                }
            }
        }
    }
    for (key, pkg) in link_targets {
        packages.entry(key).or_insert(pkg);
    }

    // Drop each alias-clone source that nothing else in the graph reaches.
    //
    // pnpm v9 writes only the canonical (real-name-keyed) entry for an
    // `npm:` alias, so the loop above clones it under the alias key. That
    // left BOTH in the graph, while a fresh resolve produces only the
    // alias-keyed one — an asymmetry every consumer that walks `packages`
    // raw then disagreed on (#578: dedupe reported a phantom removal on
    // every run and `--check` failed forever; `fetch` over-counted and
    // re-imported the tarball; `rebuild <real-name>` matched a package
    // that is not an installed dependency). `install`/linker were immune
    // only because they run `filter_graph`'s reachability GC first.
    //
    // Dropping is safe for serialization: the pnpm writer regenerates the
    // canonical `packages:`/`snapshots:` key from the alias clone via
    // `alias_of`. It is NOT safe unconditionally — an aliased package is
    // frequently also a genuine dep of something else (`@isaacs/cliui`
    // reaches `string-width@4.2.3` both through its `string-width-cjs`
    // alias and through `wrap-ansi@7.0.0`'s own edge), so the entry only
    // goes when no importer and no surviving package edge resolves to it.
    // Edges resolve through `resolve_dep_edge` — the same convention
    // `filter_graph` uses — so a git/remote-tarball child keyed
    // `name@url+<hash>` is not mistaken for unreferenced. Both dep maps
    // are scanned even though the parse loop already folds
    // `optional_dependencies` into `dependencies`: a missed edge would
    // drop a live entry, so the scan errs toward keeping.
    if !alias_clone_sources.is_empty() {
        let mut referenced: BTreeSet<String> = BTreeSet::new();
        for deps in importers.values() {
            for dep in deps {
                referenced.insert(dep.dep_path.clone());
            }
        }
        for pkg in packages.values() {
            for map in [&pkg.dependencies, &pkg.optional_dependencies] {
                for (dep_name, value) in map {
                    if let Some(child) =
                        crate::resolve_dep_edge(dep_name, value, |k| packages.contains_key(k))
                    {
                        referenced.insert(child);
                    }
                }
            }
        }
        packages.retain(|key, pkg| {
            pkg.alias_of.is_some() || !alias_clone_sources.contains(key) || referenced.contains(key)
        });
    }

    // Normalize git / remote-tarball references so a lockfile round-trip
    // produces the same graph a fresh resolve does. pnpm (and aube's own
    // writer) record these deps by their resolved URL, but aube's linker
    // and graph hasher look them up under the FS-safe hashed form
    // (`request@url+<hash>` / `request@git+<hash>`) — the same form
    // `push_direct` already uses for *direct* git/tarball deps. Two
    // independent rewrites are needed, and both run whenever a package from
    // outside the registry is present (not only when a peer suffix exists):
    //
    //   1. Package keys. A *transitive* git/tarball package keyed by URL
    //      (`<pkg>@https://codeload.…/<sha>`) has its own virtual-store
    //      dir materialized at the escaped `https+++…` name, while every
    //      parent's sibling symlink (and the hasher's child lookup, via
    //      `shared_local_dep_path`) targets the `url+<hash>` name. The
    //      symlink then dangles — Node throws `Cannot find module '<dep>'`
    //      — and the child's content/engine taint never reaches the
    //      parent's GVS hash. Re-key the head to the canonical hashed form.
    //   2. Peer suffixes. `request-promise-core@1.1.4(request@https://…/<sha>)`
    //      → `…(request@url+<hash>)`, the inverse of the writer's
    //      hashed→spec pass. Without it a registry package that peers with
    //      a git/tarball dep would re-key on the next install, busting the
    //      warm path (and emitting a churned lockfile).
    let spec_peer_to_hashed = |head: &str| -> Option<String> {
        let (name, value) = parse_dep_path(head)?;
        if value.starts_with("file:") {
            return Some(LocalSource::parse(&value, Path::new(""))?.dep_path(&name));
        }
        crate::shared_local_dep_path(&name, &value)
    };
    // Canonicalize a git/remote-tarball package's own `name@<url>` head to
    // the hashed form, preserving any peer suffix verbatim (URLs aube keys
    // never contain `(`, so the first `(` always starts the suffix).
    let canonical_local_head = |key: &str, pkg: &LockedPackage| -> Option<String> {
        let local @ (LocalSource::Git(_) | LocalSource::RemoteTarball(_)) =
            pkg.local_source.as_ref()?
        else {
            return None;
        };
        let suffix = key.find('(').map_or("", |i| &key[i..]);
        let new_key = format!("{}{suffix}", local.dep_path(&pkg.name));
        (new_key != key).then_some(new_key)
    };
    // An edge with peers lands on that set's entry, which `shared_local_dep_path`
    // cannot name: it re-derives the bare key. The hashed tail reaches it the way a
    // fresh resolve's edge does. An edge with no peers keeps its URL.
    let with_peers_to_hashed = |(name, value): (String, String)| {
        let value = rewrite_peer_suffix(&value, &spec_peer_to_hashed);
        let hashed = value.find('(').and_then(|peers| {
            let key = crate::shared_local_dep_path(&name, &value)?;
            Some(format!("{}{}", dep_path_tail(&key, &name), &value[peers..]))
        });
        (name, hashed.unwrap_or(value))
    };
    let has_local_source = packages.values().any(|p| {
        matches!(
            p.local_source,
            Some(
                LocalSource::Git(_)
                    | LocalSource::RemoteTarball(_)
                    | LocalSource::Directory(_)
                    | LocalSource::Tarball(_)
            )
        )
    });
    if has_local_source {
        // The importer edge to a renamed one (`dep: real@https://…`) still has the
        // spelled key; every other importer edge was hashed when it was read.
        let mut heads: BTreeMap<String, String> = BTreeMap::new();
        let rekeyed: BTreeMap<String, LockedPackage> = std::mem::take(&mut packages)
            .into_iter()
            .map(|(key, mut pkg)| {
                let head = match canonical_local_head(&key, &pkg) {
                    Some(head) => heads.entry(key).or_insert(head).clone(),
                    None => key,
                };
                let new_key = rewrite_peer_suffix(&head, &spec_peer_to_hashed);
                pkg.dep_path = new_key.clone();
                pkg.dependencies = pkg
                    .dependencies
                    .into_iter()
                    .map(with_peers_to_hashed)
                    .collect();
                pkg.optional_dependencies = pkg
                    .optional_dependencies
                    .into_iter()
                    .map(with_peers_to_hashed)
                    .collect();
                (new_key, pkg)
            })
            .collect();
        packages = rekeyed;
        for deps in importers.values_mut() {
            for dep in deps {
                let head = heads.get(&dep.dep_path).unwrap_or(&dep.dep_path);
                dep.dep_path = rewrite_peer_suffix(head, &spec_peer_to_hashed);
            }
        }
    }

    // Link a peer the key claims but the snapshot never recorded. Earlier
    // nub releases could write a package keyed with a peer it declares
    // while leaving that peer out of the snapshot's `dependencies`
    // (#937), and a lockfile read takes the snapshot as the whole truth,
    // so the package stayed unable to import its peer on every later
    // install. A peer named in a key is a peer resolved for that package
    // (pnpm records each one as a snapshot edge), so the edge is
    // recoverable from the key; for any lockfile pnpm wrote this is a
    // no-op. Adding the edge also changes the package's virtual-store
    // hash, so a broken global-store entry is not reused.
    let mut missing_peer_edges: Vec<(String, String, String)> = Vec::new();
    for (key, pkg) in &packages {
        if pkg.peer_dependencies.is_empty() {
            continue;
        }
        for peer_key in super::dep_path::peer_references(key) {
            let Some((name, _)) = parse_dep_path(peer_key) else {
                continue;
            };
            if pkg.peer_dependencies.contains_key(&name)
                && !pkg.dependencies.contains_key(&name)
                && packages.contains_key(peer_key)
            {
                let tail = dep_path_tail(peer_key, &name).to_string();
                missing_peer_edges.push((key.clone(), name, tail));
            }
        }
    }
    for (key, name, tail) in missing_peer_edges {
        if let Some(pkg) = packages.get_mut(&key) {
            // An optional peer is an optional edge (pnpm's snapshot
            // `optionalDependencies`), so platform filtering can still
            // drop a provider that only an optional dependency brought in.
            if pkg
                .peer_dependencies_meta
                .get(&name)
                .is_some_and(|m| m.optional)
            {
                pkg.optional_dependencies.insert(name.clone(), tail.clone());
            }
            pkg.dependencies.insert(name, tail);
        }
    }

    let settings = raw
        .settings
        .map(|s| crate::LockfileSettings {
            auto_install_peers: s.auto_install_peers.unwrap_or(true),
            exclude_links_from_lockfile: s.exclude_links_from_lockfile.unwrap_or(false),
            dedupe_peers: s.dedupe_peers.unwrap_or(false),
            add_missing_peer_types: s.add_missing_peer_types.unwrap_or(false),
            peers_suffix_max_length: s.peers_suffix_max_length.unwrap_or(1000),
            inject_workspace_packages: s.inject_workspace_packages.unwrap_or(false),
            resolution: s.resolution(),
            lockfile_include_tarball_url: s.lockfile_include_tarball_url.unwrap_or(false),
        })
        .unwrap_or_default();

    let times = raw.time.unwrap_or_default();

    let catalogs = raw
        .catalogs
        .unwrap_or_default()
        .into_iter()
        .map(|(name, entries)| {
            let inner = entries
                .into_iter()
                .map(|(pkg, e)| {
                    // pnpm 12 says here too which registry the version is from.
                    let named = split_registry_version(&e.version);
                    let version = named.map(|(_, plain)| plain.to_string());
                    (
                        pkg,
                        CatalogEntry {
                            specifier: e.specifier,
                            version: version.unwrap_or(e.version),
                        },
                    )
                })
                .collect();
            (name, inner)
        })
        .collect();

    // pnpm models the `patchedDependencies` value as a per-file *hash*,
    // not a path (the current CLI writes a bare hash; older 9.x wrote a
    // `{ hash, path }` object that pnpm migrates to the bare hash on
    // read). So the hash lands in `patched_dependency_hashes`, and the
    // path map stays empty — the install path derives the patch *path*
    // from the manifest/workspace `patchedDependencies` declaration, and
    // drift compares hash-against-hash. (Bun keeps storing a real path
    // in `patched_dependencies`; that reader is unchanged.)
    // The path map stays empty for pnpm regardless of which on-disk
    // form we read — pnpm itself discards the legacy object's `path` on
    // migration (`migratePatchedDependencies` keeps only `.hash`), and
    // the install path derives the patch path from the manifest. The
    // one exception is a hash-less entry, where the path is all there
    // is and dropping it would silently lose the declaration.
    let mut patched_dependencies: BTreeMap<String, String> = BTreeMap::new();
    let mut patched_dependency_hashes: BTreeMap<String, String> = BTreeMap::new();
    for (k, v) in raw.patched_dependencies.unwrap_or_default() {
        match v.into_path_and_hash() {
            (_, Some(hash)) => {
                patched_dependency_hashes.insert(k, hash);
            }
            (Some(path), None) => {
                patched_dependencies.insert(k, path);
            }
            (None, None) => {}
        }
    }

    // Pull each pin's per-platform artifact list out of the matching
    // `<name>@runtime:<version>` packages entry. A missing or
    // variant-less packages entry still yields a pin (version intent
    // survives); installs on platforms not covered by the variant list
    // re-resolve against live SHASUMS.
    for (name, pin) in runtimes.values_mut().flatten() {
        let pkg_info = raw.packages.get(&format!("{name}@runtime:{}", pin.version));
        pin.has_bin = pkg_info.is_none_or(|p| p.has_bin);
        pin.variants = pkg_info
            .and_then(|p| p.resolution.as_ref())
            .and_then(|r| r.variants.as_ref())
            .map(|vs| {
                vs.iter()
                    .map(|v| convert_runtime_variant(name, v))
                    .collect()
            })
            .unwrap_or_default();
    }

    let mut graph = LockfileGraph {
        importers,
        packages,
        registries_in_keys,
        unlinked_members: BTreeSet::new(),
        is_unfinished: false,
        nested_peers: BTreeSet::new(),
        settings,
        overrides: raw.overrides.unwrap_or_default(),
        package_extensions_checksum: raw.package_extensions_checksum,
        pnpmfile_checksum: raw.pnpmfile_checksum,
        ignored_optional_dependencies: raw
            .ignored_optional_dependencies
            .unwrap_or_default()
            .into_iter()
            .collect(),
        times,
        skipped_optional_dependencies,
        recorded_projects: BTreeMap::new(),
        npm_tree: BTreeMap::new(),
        npm_header: Default::default(),
        kept_npm_copies: BTreeMap::new(),
        bun_file: Default::default(),
        catalogs,
        bun_config_version: None,
        bun_lockfile_version: None,
        patched_dependencies,
        patched_dependency_hashes,
        stacked_patches: BTreeMap::new(),
        unlocked_resolutions: Vec::new(),
        trusted_dependencies: None,
        runtimes,
        extra_fields: BTreeMap::new(),
        workspace_extra_fields,
        required_peers: BTreeMap::new(),
    };
    super::excluded_links::restore(&mut graph, project_dir, options.plain_ranges);
    graph.read_registries(&aube_util::engine_context().named_registries);
    graph.tell_aliases_apart();
    Ok(graph)
}

/// Convert a raw `variations` variant into the typed graph shape.
/// pnpm's bare-string `bin:` form names a single executable after the
/// runtime itself (`bin: bin/node` on the `node` entry).
fn convert_runtime_variant(runtime_name: &str, raw: &RawRuntimeVariant) -> RuntimeVariant {
    let (bin, bin_is_bare_string) = match &raw.resolution.bin {
        Some(RawBinSpec::Single(path)) => {
            let mut m = BTreeMap::new();
            m.insert(runtime_name.to_string(), path.clone());
            (m, true)
        }
        Some(RawBinSpec::Map(m)) => (m.clone(), false),
        None => (BTreeMap::new(), false),
    };
    RuntimeVariant {
        targets: raw
            .targets
            .iter()
            .map(|t| RuntimeTarget {
                os: t.os.clone(),
                cpu: t.cpu.clone(),
                libc: t.libc.clone(),
            })
            .collect(),
        archive: raw
            .resolution
            .archive
            .clone()
            .unwrap_or_else(|| "tarball".to_string()),
        url: raw.resolution.url.clone(),
        integrity: raw.resolution.integrity.clone().unwrap_or_default(),
        bin,
        bin_is_bare_string,
        prefix: raw.resolution.prefix.clone(),
    }
}

fn resolution_requires_integrity(
    resolution: Option<&super::raw::Resolution>,
    local_source: &Option<LocalSource>,
) -> bool {
    let Some(resolution) = resolution else {
        return false;
    };
    if resolution.integrity.is_some() || resolution.git_hosted {
        return false;
    }
    match local_source {
        Some(LocalSource::Tarball(_))
        | Some(LocalSource::Directory(_))
        | Some(LocalSource::Link(_))
        | Some(LocalSource::Portal(_))
        | Some(LocalSource::Git(_))
        | Some(LocalSource::Exec(_)) => false,
        Some(LocalSource::RemoteTarball(t)) => {
            !t.git_hosted && !super::tarball_url_is_hosted_git(&t.url)
        }
        None => resolution
            .tarball
            .as_deref()
            .is_some_and(|t| is_http_url(t) && !super::tarball_url_is_hosted_git(t)),
    }
}

fn is_http_url(url: &str) -> bool {
    url.starts_with("http://") || url.starts_with("https://")
}

fn git_commit_from_dep_path_version(version: &str) -> Option<&str> {
    let (_, fragment) = version.rsplit_once('#')?;
    let commit = fragment.split('&').next().unwrap_or(fragment);
    if commit.len() == 40 && commit.bytes().all(|b| b.is_ascii_hexdigit()) {
        Some(commit)
    } else {
        None
    }
}
