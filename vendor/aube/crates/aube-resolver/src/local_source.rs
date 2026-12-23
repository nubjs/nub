use crate::locked_commits::HeldCommit;
use crate::{Error, ResolveTask};
use aube_lockfile::{
    GitSource, HostedGitHost, LocalSource, LockedPackage, git_commits_match, git_remote_urls,
    parse_hosted_git,
};
use aube_registry::{NetworkMode, client::RegistryClient};
use aube_store::TagId;
use aube_util::path::{normalize_dep_path, normalize_lexical};
use aube_util::pkg::{WorkspaceSpec, parse_workspace_spec};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// The part of a non-registry package's `package.json` the resolver
/// acts on — the same fields the registry path reads off a packument
/// version, so a git / tarball / directory package gets its optional
/// deps, peers, bundled deps and platform constraints honored, and its
/// `engines` and commands recorded, exactly like the registry copy of the
/// same package would.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct LocalManifest {
    pub name: Option<String>,
    pub version: String,
    pub dependencies: BTreeMap<String, String>,
    pub optional_dependencies: BTreeMap<String, String>,
    pub peer_dependencies: BTreeMap<String, String>,
    pub peer_dependencies_meta: BTreeMap<String, aube_lockfile::PeerDepMeta>,
    pub bundled_dependencies: Vec<String>,
    pub os: Vec<String>,
    pub cpu: Vec<String>,
    pub libc: Vec<String>,
    pub engines: BTreeMap<String, String>,
    pub bin: BTreeMap<String, String>,
}

impl LocalManifest {
    pub fn from_package_json(pj: aube_manifest::PackageJson) -> Self {
        // npm accepts `"os": "linux"` as well as an array, and napi-rs
        // writes `"libc": [null]`; keep the string entries only, the
        // same normalization `aube_util::string_or_seq` gives packuments.
        let platform = |key: &str| -> Vec<String> {
            match pj.extra.get(key) {
                Some(serde_json::Value::String(s)) => vec![s.clone()],
                Some(serde_json::Value::Array(a)) => a
                    .iter()
                    .filter_map(|v| v.as_str().map(str::to_string))
                    .collect(),
                _ => Vec::new(),
            }
        };
        let (os, cpu, libc) = (platform("os"), platform("cpu"), platform("libc"));
        let bin = match pj.extra.get("bin") {
            // One path is a command named after the package, without its scope.
            Some(serde_json::Value::String(path)) if !path.is_empty() => {
                let name = pj.name.as_deref().and_then(|name| name.rsplit('/').next());
                name.map(|name| (name.to_string(), path.clone()))
                    .into_iter()
                    .collect()
            }
            Some(serde_json::Value::Object(commands)) => commands
                .iter()
                .filter_map(|(name, path)| Some((name.clone(), path.as_str()?.to_string())))
                .collect(),
            _ => BTreeMap::new(),
        };
        let peer_dependencies_meta = pj
            .extra
            .get("peerDependenciesMeta")
            .and_then(|v| v.as_object())
            .map(|meta| {
                meta.iter()
                    .map(|(name, entry)| {
                        let optional = entry
                            .get("optional")
                            .and_then(|v| v.as_bool())
                            .unwrap_or(false);
                        (name.clone(), aube_lockfile::PeerDepMeta { optional })
                    })
                    .collect()
            })
            .unwrap_or_default();
        let bundled_dependencies = pj
            .bundled_dependencies
            .as_ref()
            .map(|b| {
                b.names(&pj.dependencies)
                    .into_iter()
                    .map(String::from)
                    .collect()
            })
            .unwrap_or_default();
        Self {
            name: pj.name,
            version: pj.version.unwrap_or_else(|| "0.0.0".to_string()),
            dependencies: pj.dependencies,
            optional_dependencies: pj.optional_dependencies,
            peer_dependencies: pj.peer_dependencies,
            peer_dependencies_meta,
            bundled_dependencies,
            os,
            cpu,
            libc,
            engines: (*pj.engines).clone(),
            bin,
        }
    }

    /// What the registry says of a published version's manifest.
    pub fn from_registry(meta: &aube_registry::VersionMetadata) -> Self {
        let bundled = meta.bundled_dependencies.as_ref();
        let peers = meta.peer_dependencies_meta.iter();
        Self {
            name: Some(meta.name.clone()),
            version: meta.version.clone(),
            dependencies: meta.dependencies.clone(),
            optional_dependencies: meta.optional_dependencies.clone(),
            peer_dependencies: meta.peer_dependencies.clone(),
            peer_dependencies_meta: peers
                .map(|(name, peer)| {
                    let optional = peer.optional;
                    (name.clone(), aube_lockfile::PeerDepMeta { optional })
                })
                .collect(),
            bundled_dependencies: bundled
                .map(|bundled| bundled.names(&meta.dependencies))
                .unwrap_or_default()
                .into_iter()
                .map(String::from)
                .collect(),
            os: meta.os.clone(),
            cpu: meta.cpu.clone(),
            libc: meta.libc.clone(),
            engines: meta.engines.clone(),
            bin: meta.bin.clone(),
        }
    }

    fn parse(bytes: &[u8]) -> Result<Self, String> {
        aube_manifest::PackageJson::from_slice(bytes)
            .map(Self::from_package_json)
            .map_err(|e| e.to_string())
    }
}

/// An override value as pnpm records it for a dependency of the importer at
/// `importer_path`. A relative `file:`, `link:` or `workspace:` path is written
/// from the project root in an override, and from the importer in its specifier.
pub(crate) fn importer_specifier(value: &str, importer_path: &str) -> String {
    let relative = |protocol: &str| {
        let path = Path::new(value.strip_prefix(protocol)?);
        if path.is_absolute() || path.starts_with("~") {
            return None;
        }
        let importer = normalize_lexical(Path::new(importer_path));
        let path = pathdiff::diff_paths(normalize_lexical(path), importer)?;
        let path = normalize_dep_path(&path.to_string_lossy());
        Some(format!("{protocol}{path}"))
    };
    let workspace_path = || {
        matches!(parse_workspace_spec(value), Some(WorkspaceSpec::Path(_)))
            .then(|| relative("workspace:"))
            .flatten()
            // Only a leading `.` makes it a path.
            .map(|spec| match spec.strip_prefix("workspace:") {
                Some(path) if !path.starts_with('.') => format!("workspace:./{path}"),
                _ => spec,
            })
    };
    relative("file:")
        .or_else(|| relative("link:"))
        .or_else(workspace_path)
        .unwrap_or_else(|| value.to_string())
}

/// Rewrite a `LocalSource` whose path is relative to `importer_root`
/// into one whose path is relative to `project_root`, so downstream
/// code (install.rs, linker) can resolve the target with a single
/// `project_root.join(rel)` regardless of which workspace importer
/// declared it.
///
/// Both the join-then-diff intermediate and the returned path are
/// lexically normalized — `Path::join` and `pathdiff::diff_paths`
/// leave `..` components in place, which means `packages/app` +
/// `../../vendor-dir` would otherwise produce
/// `packages/app/../../vendor-dir`. That non-canonical form fed into
/// `dep_path`'s hash would produce a different key for every
/// importer declaring the same target, and would also leak into the
/// lockfile's `version:` string.
pub(crate) fn rebase_local(
    local: &LocalSource,
    importer_root: &Path,
    project_root: &Path,
) -> LocalSource {
    // The fast path: importer_root == project_root. Root-importer
    // installs take this branch, which is also the single-project
    // case — no rewrite needed and we preserve the raw specifier
    // bytes for a byte-identical lockfile round-trip.
    if importer_root == project_root {
        if let LocalSource::Exec(path) = local {
            return LocalSource::Exec(normalize_lexical(path));
        }
        return local.clone();
    }
    let Some(local_path) = local.path() else {
        // Non-path sources (git) have nothing to rebase.
        return local.clone();
    };
    let abs = normalize_lexical(&importer_root.join(local_path));
    let rebased = pathdiff::diff_paths(&abs, project_root).map_or(abs, |p| normalize_lexical(&p));
    match local {
        LocalSource::Directory(_) => LocalSource::Directory(rebased),
        LocalSource::Tarball(_) => LocalSource::Tarball(rebased),
        LocalSource::Link(_) => LocalSource::Link(rebased),
        LocalSource::Portal(_) => LocalSource::Portal(rebased),
        LocalSource::Exec(_) => LocalSource::Exec(rebased),
        LocalSource::Git(_) | LocalSource::RemoteTarball(_) => local.clone(),
    }
}

/// Resolve an `exec:` generator path and reject scripts outside the project root.
pub fn resolve_exec_script_path(
    local: &LocalSource,
    project_root: &Path,
) -> Result<PathBuf, String> {
    let LocalSource::Exec(rel) = local else {
        return Err("resolve_exec_script_path called on non-exec source".to_string());
    };
    let script = project_root.join(rel);
    if !script.is_file() {
        return Err(format!("{} is not a file", script.display()));
    }
    let canonical_root = project_root
        .canonicalize()
        .map_err(|e| format!("canonicalize project root {}: {e}", project_root.display()))?;
    let canonical_script = script
        .canonicalize()
        .map_err(|e| format!("canonicalize exec script {}: {e}", script.display()))?;
    if !canonical_script.starts_with(&canonical_root) {
        return Err(format!(
            "{} resolves outside project root {}",
            script.display(),
            canonical_root.display()
        ));
    }
    Ok(canonical_script)
}

/// Walk a gzipped npm tarball once and return the raw bytes of its
/// top-level `package.json` entry. The wrapper directory name varies
/// (`package/`, but also e.g. GitHub's `owner-repo-<sha>/`), so we
/// match on the entry's basename plus a 2-component depth check
/// rather than a hardcoded prefix. Errors come back as plain
/// `String`s so each caller can wrap them with its own package
/// identity in whatever error type it prefers — used by both the
/// `file:` tarball path (`read_local_manifest`) and the remote
/// tarball resolver (`resolve_remote_tarball`).
/// Hard upper bound on the DECOMPRESSED bytes read from the gzipped
/// tarball stream while looking for `package.json`. Every entry that
/// precedes the manifest is skipped through this reader, so the cap
/// has to cover the whole unpacked size of a real package, not just
/// the manifest: `next`'s tarball unpacks to ~186 MiB and its
/// `package/package.json` sits after 80 MiB of other entries, which
/// an earlier 64 MiB ceiling rejected as `unexpected EOF during skip`
/// (a remote-tarball `next` dependency failed to resolve while the
/// same tarball installed fine from the registry). Mirrors
/// `aube-store::MAX_TARBALL_DECOMPRESSED_BYTES` (1 GiB) exactly, so a
/// tarball the store would extract is one the resolver can read.
const MAX_RESOLVE_TARBALL_DECOMPRESSED_BYTES: u64 = 1 << 30;
const MAX_RESOLVE_PACKAGE_JSON_BYTES: u64 = 8 * 1024 * 1024;

pub fn read_tarball_package_json(bytes: &[u8]) -> Result<Vec<u8>, String> {
    read_tarball_package_json_capped(bytes, MAX_RESOLVE_TARBALL_DECOMPRESSED_BYTES)
}

/// `read_tarball_package_json` with the decompressed-byte cap as a
/// parameter, so the bomb tests can exercise the ceiling without
/// building a gibibyte of tar in memory.
fn read_tarball_package_json_capped(
    bytes: &[u8],
    max_decompressed: u64,
) -> Result<Vec<u8>, String> {
    use std::io::Read;
    // Cap on the DECOMPRESSED output of the gzip stream so a hostile
    // tarball with large dummy entries before `package.json` cannot
    // amplify the fixed compressed input window into arbitrary RAM.
    // `bytes.take` would only bound the compressed read, which the
    // decoder is free to expand without ceiling.
    let gz = flate2::read::GzDecoder::new(bytes);
    let capped = gz.take(max_decompressed);
    let mut archive = tar::Archive::new(capped);
    for entry in archive.entries().map_err(|e| e.to_string())? {
        let entry = entry.map_err(|e| e.to_string())?;
        // Before the path, which Windows cannot always decode.
        if !aube_store::is_package_file(&entry) {
            continue;
        }
        let entry_path = entry.path().map_err(|e| e.to_string())?.to_path_buf();
        if entry_path
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n == "package.json")
            && entry_path.components().count() == 2
        {
            let mut buf = Vec::new();
            entry
                .take(MAX_RESOLVE_PACKAGE_JSON_BYTES + 1)
                .read_to_end(&mut buf)
                .map_err(|e| e.to_string())?;
            if buf.len() as u64 > MAX_RESOLVE_PACKAGE_JSON_BYTES {
                return Err("package.json exceeds 8 MiB cap".to_string());
            }
            return Ok(buf);
        }
    }
    Err("tarball has no top-level package.json".to_string())
}

/// Read the `package.json` of a `file:` / `link:` target to discover
/// the real version, dependencies, peers and platform constraints.
///
/// For `LocalSource::Directory`, `LocalSource::Link`, and
/// `LocalSource::Portal` we read the target dir's `package.json`
/// directly. For `LocalSource::Tarball` we open the `.tgz`, find the
/// first `*/package.json` entry, and parse its contents without
/// extracting the rest of the archive.
pub fn read_local_manifest(
    local: &LocalSource,
    importer_root: &Path,
) -> Result<LocalManifest, Error> {
    let Some(local_path) = local.path() else {
        return Err(Error::Registry(
            local.specifier(),
            "read_local_manifest called on non-path source".to_string(),
        ));
    };
    let path = importer_root.join(local_path);

    let content = match local {
        LocalSource::Directory(_) | LocalSource::Link(_) | LocalSource::Portal(_) => {
            aube_util::package_json::read(path.join("package.json"))
                .map_err(|e| Error::Registry(local.specifier(), e.to_string()))?
                .into_bytes()
        }
        LocalSource::Tarball(_) => {
            let bytes = std::fs::read(&path)
                .map_err(|e| Error::Registry(local.specifier(), e.to_string()))?;
            read_tarball_package_json(&bytes).map_err(|e| Error::Registry(local.specifier(), e))?
        }
        LocalSource::Exec(_) | LocalSource::Git(_) | LocalSource::RemoteTarball(_) => {
            return Err(Error::Registry(
                local.specifier(),
                "read_local_manifest: generated or remote source handled separately".to_string(),
            ));
        }
    };

    LocalManifest::parse(&content).map_err(|e| Error::Registry(local.specifier(), e))
}

pub(crate) async fn resolve_exec_manifest(
    name: &str,
    local: &LocalSource,
    project_root: &Path,
) -> Result<LocalManifest, Error> {
    let LocalSource::Exec(_) = local else {
        return Err(Error::Registry(
            name.to_string(),
            "resolve_exec_manifest called on non-exec source".to_string(),
        ));
    };
    let script = resolve_exec_script_path(local, project_root).map_err(|e| {
        Error::Registry(
            name.to_string(),
            format!("exec dependency {}: {e}", local.specifier()),
        )
    })?;

    let temp = tempfile::Builder::new()
        .prefix(&format!("{}-exec-resolve-", aube_util::prog()))
        .tempdir()
        .map_err(|e| Error::Registry(name.to_string(), e.to_string()))?;
    let build_dir = temp.path().join("build");
    let temp_dir = temp.path().join("temp");
    std::fs::create_dir_all(&build_dir)
        .map_err(|e| Error::Registry(name.to_string(), e.to_string()))?;
    std::fs::create_dir_all(&temp_dir)
        .map_err(|e| Error::Registry(name.to_string(), e.to_string()))?;

    let env = serde_json::json!({
        "tempDir": temp_dir,
        "buildDir": build_dir,
        "locator": format!("{name}@{}", local.specifier()),
    });
    let status = tokio::process::Command::new("node")
        .arg("-e")
        .arg(crate::YARN_EXEC_WRAPPER)
        .arg(&script)
        .env("AUBE_YARN_EXEC_ENV", env.to_string())
        .current_dir(project_root)
        .status()
        .await
        .map_err(|e| {
            Error::Registry(
                name.to_string(),
                format!("execute {} with Node.js from PATH: {e}", local.specifier()),
            )
        })?;
    if !status.success() {
        return Err(Error::Registry(
            name.to_string(),
            format!(
                "exec dependency {} failed with status {status}",
                local.specifier()
            ),
        ));
    }

    let content = aube_util::package_json::read(build_dir.join("package.json")).map_err(|e| {
        Error::Registry(
            name.to_string(),
            format!("read generated package.json for {}: {e}", local.specifier()),
        )
    })?;
    LocalManifest::parse(content.as_bytes()).map_err(|e| Error::Registry(name.to_string(), e))
}

pub(crate) fn dep_path_for(name: &str, version: &str) -> String {
    format!("{name}@{version}")
}

/// Whether a specifier names a source other than a registry: `file:`, `link:`,
/// `portal:`, `exec:`, a bare path, a tarball URL or a git form. Such a package
/// has no version range and no `latest`.
pub fn is_non_registry_specifier(s: &str) -> bool {
    if s.starts_with("link:") {
        return true;
    }
    if s.starts_with("portal:") {
        return true;
    }
    if s.starts_with("exec:") {
        return true;
    }
    // Git first so `https://host/repo.git` dispatches the git branch
    // rather than the broader bare-http tarball branch below.
    if aube_lockfile::parse_git_spec(s).is_some() {
        return true;
    }
    // Any remaining bare `http(s)://` URL is a tarball URL, per npm
    // semantics — the `.tgz` suffix is not required.
    if aube_lockfile::LocalSource::looks_like_remote_tarball_url(s) {
        return true;
    }
    // `file:` is a local-path prefix only when it *isn't* also a git
    // URL form — parse_git_spec already matched `file://…/repo.git`
    // above, so anything that reaches here is treated as a path.
    s.starts_with("file:") || aube_util::pkg::is_path_spec(s)
}

/// Whether `held`, the source a locked edge lands on, is what `declared` asks for.
/// One git repository has several spellings and can be stored as its hosted archive,
/// so git compares by repository and commit. A branch or tag has no commit to compare,
/// and the commit the lockfile pinned is what reuse is there to keep.
pub(crate) fn source_matches_declaration(held: &LocalSource, declared: &str) -> bool {
    let Some(declared) = LocalSource::parse(declared, Path::new("")) else {
        return false;
    };
    match (git_source(held), git_source(&declared)) {
        (Some(held), Some(declared)) => {
            let names_a_commit = |git_ref: &&str| {
                git_ref.len() >= 7 && git_ref.bytes().all(|b| b.is_ascii_hexdigit())
            };
            same_repository(&held.url, &declared.url)
                && held.subpath == declared.subpath
                && declared
                    .committish
                    .as_deref()
                    .or(Some(declared.resolved.as_str()))
                    .filter(names_a_commit)
                    .is_none_or(|commit| git_commits_match(&held.resolved, commit))
        }
        (None, None) => held.pnpm_specifier() == declared.pnpm_specifier(),
        _ => false,
    }
}

/// Whether two specs ask one repository for the same thing: the same branch, tag,
/// commit or range, and the same directory of it.
pub(crate) fn same_git_request(a: &str, b: &str) -> bool {
    let git = |spec: &str| git_source(&LocalSource::parse(spec, Path::new(""))?);
    match (git(a), git(b)) {
        (Some(a), Some(b)) => {
            same_repository(&a.url, &b.url)
                && (a.committish, a.resolved, a.subpath) == (b.committish, b.resolved, b.subpath)
        }
        _ => false,
    }
}

/// The repository behind `source`, which can be stored as its host's archive.
pub(crate) fn git_source(source: &LocalSource) -> Option<GitSource> {
    match source {
        LocalSource::Git(git) => Some(git.clone()),
        LocalSource::RemoteTarball(tarball) => tarball.as_hosted_git_source(),
        _ => None,
    }
}

/// A login says how to reach a repository, not which one it is.
pub(crate) fn same_repository(a: &str, b: &str) -> bool {
    match (parse_hosted_git(a), parse_hosted_git(b)) {
        (Some(a), Some(b)) => a.same_repository(&b),
        _ => git_remote_urls(a) == git_remote_urls(b),
    }
}

/// Whether a lockfile edge holds a source rather than a registry version: a
/// specifier, or the hashed tail of a local package's key (`file+<16 hex>`).
pub(crate) fn edge_names_a_source(edge: &str) -> bool {
    is_non_registry_specifier(edge)
        || edge.split_once('+').is_some_and(|(kind, hash)| {
            kind.bytes().all(|b| b.is_ascii_lowercase())
                && hash.len() == 16
                && hash.bytes().all(|b| b.is_ascii_hexdigit())
        })
}

pub(crate) fn should_block_exotic_subdep(
    task: &ResolveTask,
    resolved: &BTreeMap<String, LockedPackage>,
    block_exotic_subdeps: bool,
) -> bool {
    block_exotic_subdeps
        && !task.is_root
        && !task
            .parent
            .as_ref()
            .and_then(|parent| resolved.get(parent))
            .is_some_and(|pkg| {
                matches!(
                    pkg.local_source,
                    Some(LocalSource::Directory(_))
                        | Some(LocalSource::Link(_))
                        | Some(LocalSource::Portal(_))
                        | Some(LocalSource::Exec(_))
                )
            })
}

/// Pick the lockfile source representation for a *resolved* hosted-git
/// dependency. pnpm records a github / gitlab / bitbucket dep pinned to
/// a 40-char commit SHA as a **codeload tarball** (`RemoteTarball`) —
/// not a `git` resolution — whenever a flat HTTPS archive URL exists
/// (`codeload_url`) and there's no `&path:` subdir selector. aube
/// already *fetches* that tarball; emitting it as `RemoteTarball` makes
/// the written lockfile match pnpm (codeload key + `version:` +
/// `resolution: {tarball, gitHosted}`) instead of the divergent
/// `<url>.git#<sha>` / `resolution: {type: git, repo, commit}` form.
///
/// Falls back to `Git` for: non-hosted or `git+ssh://` sources (no
/// codeload URL — pnpm keeps those as `type: git` too), branch/tag refs
/// that never pinned to a SHA, and `&path:` subpath selectors (a flat
/// tarball can't address a repo subdirectory).
fn hosted_git_local_source(
    url: String,
    committish: Option<String>,
    resolved: String,
    subpath: Option<String>,
    integrity: Option<String>,
    codeload_url: Option<&str>,
) -> LocalSource {
    match (subpath.as_deref(), codeload_url) {
        (None, Some(codeload)) => LocalSource::RemoteTarball(aube_lockfile::RemoteTarballSource {
            url: codeload.to_string(),
            integrity: integrity.unwrap_or_default(),
            git_hosted: true,
        }),
        _ => LocalSource::Git(aube_lockfile::GitSource {
            url,
            committish,
            resolved,
            integrity,
            subpath,
        }),
    }
}

/// The files of a GitHub package at the commit `bun.lock` has for it, from the archive
/// Bun installs it from: one download, where the lockfile's digits of a commit otherwise
/// take a clone of the whole repository. `None` where GitHub doesn't serve it, as for a
/// private repository.
///
/// `integrity` is what makes the digits enough: GitHub also serves the commits of a
/// repository's forks.
pub async fn fetch_bun_archive(
    client: &RegistryClient,
    git: &aube_lockfile::GitSource,
    integrity: &str,
) -> Result<Option<aube_store::CachedCheckout>, aube_store::Error> {
    let hosted = aube_lockfile::parse_hosted_git(&git.url);
    let archive = hosted.and_then(|hosted| {
        let url = hosted.bun_archive_url(&git.resolved)?;
        Some((url, hosted.https_url()))
    });
    let Some((archive, url)) = archive else {
        return Ok(None);
    };
    let bytes = match client.fetch_commit_archive(&archive).await {
        Ok(bytes) => bytes,
        Err(e) => {
            tracing::debug!("{archive} is not served, falling back to git clone: {e}");
            return Ok(None);
        }
    };
    aube_store::verify_integrity(&bytes, integrity)?;
    let (id, integrity) = (git.resolved.clone(), integrity.to_string());
    let unpack = move || aube_store::extract_bun_archive(&bytes, &url, &id, &integrity);
    match tokio::task::spawn_blocking(unpack).await {
        Ok(Ok(checkout)) => Ok(Some(checkout)),
        Ok(Err(e)) => {
            tracing::debug!("{archive} can't be unpacked, falling back to git clone: {e}");
            Ok(None)
        }
        Err(e) => Err(aube_store::Error::Git(format!("unpacking {archive}: {e}"))),
    }
}

fn read_git_package_manifest(
    name: &str,
    pkg_root: &Path,
    location: &str,
    subpath: Option<&str>,
) -> Result<LocalManifest, Error> {
    let where_ = subpath.map(|s| format!(" at /{s}")).unwrap_or_default();
    let meta = std::fs::metadata(pkg_root).map_err(|e| {
        Error::Registry(
            name.to_string(),
            format!("stat git package root in {location}{where_}: {e}"),
        )
    })?;
    if !meta.is_dir() {
        return Err(Error::Registry(
            name.to_string(),
            format!(
                "git package root in {location}{where_} is not a directory: {}",
                pkg_root.display()
            ),
        ));
    }

    let manifest_path = pkg_root.join("package.json");
    let content = match aube_util::package_json::read(&manifest_path) {
        Ok(content) => content,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            tracing::debug!(
                package = name,
                root = %pkg_root.display(),
                "git dependency has no package.json; resolving as version 0.0.0 with no dependencies",
            );
            return Ok(LocalManifest {
                version: "0.0.0".to_string(),
                ..Default::default()
            });
        }
        Err(e) => {
            return Err(Error::Registry(
                name.to_string(),
                format!("read package.json in {location}{where_}: {e}"),
            ));
        }
    };
    LocalManifest::parse(content.as_bytes()).map_err(|e| {
        Error::Registry(
            name.to_string(),
            format!("parse package.json in {location}{where_}: {e}"),
        )
    })
}

/// The commit for a `#semver:<range>` git spec, as pnpm's git resolver picks
/// it: the highest `refs/tags/[v]X.Y.Z[-pre|+build]` tag that satisfies the
/// range (both read loosely, prereleases only when the range names one), and
/// for an annotated tag the commit its `^{}` line points at. `refs` is
/// `git ls-remote` output.
fn pick_semver_tag(refs: &str, range: &str) -> Result<String, String> {
    let parsed = aube_semver::Range::parse_loose(range)
        .ok_or_else(|| format!("invalid semver range `{range}` in git spec"))?;
    let mut tags: Vec<(&str, Option<&str>, Option<&str>)> = Vec::new();
    for line in refs.lines() {
        let Some((sha, name)) = line.split_once('\t') else {
            continue;
        };
        let Some(tag) = name.trim().strip_prefix("refs/tags/") else {
            continue;
        };
        let (tag, peeled) = match tag.strip_suffix("^{}") {
            Some(tag) => (tag, true),
            None => (tag, false),
        };
        if !is_version_tag(tag) {
            continue;
        }
        let entry = match tags.iter().position(|(t, _, _)| *t == tag) {
            Some(i) => &mut tags[i],
            None => {
                tags.push((tag, None, None));
                tags.last_mut().expect("just pushed")
            }
        };
        let sha = sha.trim();
        if peeled {
            entry.2 = Some(sha)
        } else {
            entry.1 = Some(sha)
        }
    }
    let mut best: Option<(aube_semver::Version, &str)> = None;
    for (tag, _, _) in &tags {
        let Some(version) = aube_semver::Version::parse_loose(tag) else {
            continue;
        };
        if parsed.satisfies(&version) && best.as_ref().is_none_or(|(b, _)| version > *b) {
            best = Some((version, tag));
        }
    }
    let Some((_, tag)) = best else {
        let available: Vec<&str> = tags.iter().map(|(t, _, _)| *t).collect();
        return Err(format!(
            "no tag satisfies semver:{range}; available versions are: {}",
            available.join(", ")
        ));
    };
    let (_, direct, peeled) = tags
        .iter()
        .find(|(t, _, _)| *t == tag)
        .expect("picked from tags");
    Ok(peeled
        .or(*direct)
        .expect("a listed tag has a sha")
        .to_string())
}

/// pnpm's tag filter, `/^v?\d+\.\d+\.\d+(?:[-+].+)?$/`.
fn is_version_tag(tag: &str) -> bool {
    let rest = tag.strip_prefix('v').unwrap_or(tag);
    let mut parts = rest.splitn(3, '.');
    let (Some(major), Some(minor), Some(tail)) = (parts.next(), parts.next(), parts.next()) else {
        return false;
    };
    let patch_len = tail.bytes().take_while(u8::is_ascii_digit).count();
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    digits(major)
        && digits(minor)
        && patch_len > 0
        && match tail.as_bytes().get(patch_len) {
            None => true,
            Some(b'-' | b'+') => tail.len() > patch_len + 1,
            Some(_) => false,
        }
}

/// Turn a raw `GitSource` (committish parsed from the user's
/// specifier, empty `resolved`) into a fully-resolved one by either
/// fetching a hosted-tarball over HTTPS (github / gitlab / bitbucket
/// public reads, matching what npm `pacote` and pnpm
/// `gitHostedTarballFetcher` do) or, for any other host or any
/// codeload-unreachable case, falling back to `git ls-remote` +
/// shallow clone. The materialized tree lives in a commit-keyed temp
/// directory shared with install-time materialization, so the same
/// extraction or clone is never repeated within a single `aube
/// install`.
///
/// Hosted-tarball routing matches npm/pnpm semantics: the lockfile's
/// stored `url` is canonical-identity only — even when it carries an
/// SSH form the user has no key for, we re-derive an HTTPS URL from
/// the `(host, owner, repo)` tuple at fetch time, and fall back to its
/// SSH URL when HTTPS cannot reach the repo, as a private one on a host
/// with only an SSH key ([`aube_lockfile::git_remote_urls`]).
/// `LocalSource::Git.url` is the address pnpm records, so its next install
/// leaves the lockfile alone: the repository's HTTPS clone URL however the
/// spec spells it, or the SSH one (see the end of this function).
///
/// `locked_commit` is the commit to stay at, whatever the spec leads to by now.
pub(crate) async fn resolve_git_source(
    name: &str,
    git: &aube_lockfile::GitSource,
    locked_commit: Option<&HeldCommit>,
    shallow: bool,
    client: &RegistryClient,
    locked_tarball: impl FnOnce(&str) -> Option<(LocalSource, LocalManifest)>,
) -> Result<(LocalSource, LocalManifest, Option<String>), Error> {
    let network = client.network_mode();
    let committish = git.committish.clone();
    let subpath = git.subpath.clone();
    let hosted = aube_lockfile::parse_hosted_git(&git.url);
    let remotes = aube_lockfile::git_remote_urls(&git.url);
    let url = match &hosted {
        Some(hosted) => hosted.https_url(),
        None => git.url.clone(),
    };

    // Bun clones over SSH and with a login.
    let archived = hosted
        .as_ref()
        .is_some_and(|hosted| hosted.host == HostedGitHost::GitHub && hosted.login.is_empty())
        && !git.url.starts_with("ssh://");
    let tag_id = match archived && aube_util::engine_context().pins_github_tag_ids {
        true => TagId::Own,
        false => TagId::Commit,
    };

    // Resolve the committish to a 40-char SHA. `git_resolve_ref`
    // short-circuits on a SHA and shells `git ls-remote` for branch /
    // tag / HEAD. Trying the rewritten HTTPS URL first means hosted
    // branch/tag refs are pinnable from a host with no SSH key
    // configured.
    let remotes_for_ref = remotes.clone();
    let committish_for_ref = committish.clone();
    let name_for_ref = name.to_string();
    let resolve_ref = move || -> Result<String, Error> {
        if let Some(range) = committish_for_ref
            .as_deref()
            .and_then(|c| c.strip_prefix("semver:"))
        {
            let (url, refs) = aube_store::git_ls_first_remote(&remotes_for_ref, network)
                .map_err(|e| Error::Registry(name_for_ref.clone(), e.to_string()))?;
            return pick_semver_tag(&refs, range).map_err(|e| {
                Error::Registry(
                    name_for_ref.clone(),
                    format!("{e} in {}", aube_util::url::redact_url(url)),
                )
            });
        }
        let wanted = committish_for_ref.as_deref();
        let seed = aube_store::git_resolve_ref(&remotes_for_ref, wanted, tag_id, network)
            .map_err(|e| Error::Registry(name_for_ref.clone(), e.to_string()))?;
        // Only full SHAs survive — abbreviated user-written prefixes
        // come back unchanged from `git_resolve_ref` and need to fall
        // through to the clone path so `git checkout <prefix>` can
        // expand them.
        Ok(seed)
    };
    let short = locked_commit.filter(|commit| commit.id.len() < 40);
    let mut expanded = short.and_then(|commit| {
        let cached = aube_store::cached_checkout(&url, &commit.id, None)?;
        Some(cached.commit)
    });
    let bun_integrity = locked_commit.and_then(|commit| commit.bun_integrity.as_deref());
    if let (None, Some(commit), Some(integrity)) = (&expanded, short, bun_integrity) {
        let locked = aube_lockfile::GitSource {
            resolved: commit.id.clone(),
            ..git.clone()
        };
        let archive = fetch_bun_archive(client, &locked, integrity).await;
        let archive = archive.map_err(|e| Error::Registry(name.to_string(), e.to_string()))?;
        expanded = archive.map(|archive| archive.commit);
    }
    // An annotated tag is locked by its own id, which the commit it leads to isn't.
    let expanded = expanded.filter(|full| short.is_some_and(|commit| full.starts_with(&commit.id)));
    let locked_id = locked_commit.map(|commit| commit.id.as_str());
    let resolved_sha = match expanded.as_deref().or(locked_id) {
        Some(commit) if commit.len() == 40 => commit.to_string(),
        locked => {
            let short = locked.map(str::to_string);
            let remotes = remotes.clone();
            let look_up = move || match short {
                Some(commit) => Ok(aube_store::git_expand_commit(&remotes, &commit, network)),
                None => resolve_ref(),
            };
            tokio::task::spawn_blocking(look_up).await.map_err(|e| {
                Error::Registry(
                    name.to_string(),
                    format!("git ls-remote task panicked: {e}"),
                )
            })??
        }
    };

    let codeload_url = hosted.as_ref().and_then(|h| h.tarball_url(&resolved_sha));

    // The lockfile already records this commit as its codeload tarball,
    // and the store holds those bytes: the ref lookup above is all the
    // network this resolve needs.
    if subpath.is_none()
        && let Some(url) = codeload_url.as_deref()
        && let Some((local, manifest)) = locked_tarball(url)
    {
        let integrity = match &local {
            LocalSource::RemoteTarball(t) => Some(t.integrity.clone()),
            _ => None,
        };
        return Ok((local, manifest, integrity));
    }

    // Cache hit fast path: skip the HTTPS round-trip when a prior call
    // (the resolver's earlier visit to this dep, or a previous install)
    // already fetched the archive. Without the hash of the one at `codeload_url`, only a
    // `bun.lock` can take it, which records none for it.
    if codeload_url.is_some()
        && let Some(cached) =
            aube_store::cached_checkout(&url, &resolved_sha, git.integrity.as_deref())
        && (cached.integrity.is_some() || cached.archived && bun_integrity.is_some())
    {
        let integrity = cached.integrity;
        let pkg_root = match &subpath {
            Some(sub) => cached.dir.join(sub),
            None => cached.dir,
        };
        let manifest = read_git_package_manifest(
            name,
            &pkg_root,
            "cached codeload extract",
            subpath.as_deref(),
        )?;
        return Ok((
            hosted_git_local_source(
                url,
                committish,
                resolved_sha,
                subpath,
                integrity.clone(),
                codeload_url.as_deref(),
            ),
            manifest,
            integrity,
        ));
    }

    // Try the codeload fast path when applicable.
    if let Some(url_to_fetch) = codeload_url.as_deref() {
        match client.fetch_commit_archive(url_to_fetch).await {
            Ok(bytes) => {
                // Extract into the commit-keyed cache and read the
                // (possibly subpath-scoped) `package.json` like the
                // clone path does.
                let bytes_vec = bytes.to_vec();
                if let Some(pinned) = &git.integrity {
                    aube_store::verify_integrity(&bytes_vec, pinned)
                        .map_err(|e| Error::Registry(name.to_string(), e.to_string()))?;
                }
                let integrity = git
                    .integrity
                    .clone()
                    .unwrap_or_else(|| aube_store::sha512_integrity(&bytes_vec));
                let url_for_extract = url.clone();
                let sha_for_extract = resolved_sha.clone();
                let integrity_for_extract = integrity.clone();
                let subpath_for_extract = subpath.clone();
                let name_for_extract = name.to_string();
                let extracted = tokio::task::spawn_blocking(move || -> Result<_, Error> {
                    let (clone_dir, resolved) = aube_store::extract_codeload_tarball(
                        &bytes_vec,
                        &url_for_extract,
                        &sha_for_extract,
                        Some(&integrity_for_extract),
                    )
                    .map_err(|e| Error::Registry(name_for_extract.clone(), e.to_string()))?;
                    let pkg_root = match &subpath_for_extract {
                        Some(sub) => clone_dir.join(sub),
                        None => clone_dir.clone(),
                    };
                    let manifest = read_git_package_manifest(
                        &name_for_extract,
                        &pkg_root,
                        "codeload extract",
                        subpath_for_extract.as_deref(),
                    )?;
                    Ok((resolved, manifest))
                })
                .await
                .map_err(|e| {
                    Error::Registry(name.to_string(), format!("codeload extract panicked: {e}"))
                })?;
                let integrity = aube_store::sha512_integrity(&bytes);
                match extracted {
                    Ok((resolved, manifest)) => {
                        return Ok((
                            hosted_git_local_source(
                                url,
                                committish,
                                resolved,
                                subpath,
                                Some(integrity.clone()),
                                Some(url_to_fetch),
                            ),
                            manifest,
                            Some(integrity),
                        ));
                    }
                    Err(e) => {
                        // Mirror the installer: a corrupt or
                        // unexpectedly-shaped tarball (CDN hiccup,
                        // unsafe-path rejection, Windows symlink) falls
                        // through to `git clone`, which inherits the
                        // user's git credential helper and can write
                        // symlinks via git's admin-aware path.
                        tracing::debug!(
                            name,
                            "codeload extract failed, falling back to git clone: {e}",
                        );
                    }
                }
            }
            Err(e) => {
                // Codeload 404s on private repos (it doesn't accept
                // npm-registry auth) — fall through to `git
                // clone`, which inherits the user's git credential
                // helper / ssh keys for private access.
                tracing::debug!(
                    name,
                    url = %aube_util::url::redact_url(url_to_fetch),
                    "codeload fetch failed, falling back to git clone: {e}",
                );
            }
        }
    }

    // Fallback: shallow git clone over the rewritten HTTPS URL, then SSH
    // (or the original URL for non-hosted hosts). Same `spawn_blocking`
    // dance the original implementation used.
    let resolved_sha_for_clone = resolved_sha.clone();
    let subpath_for_clone = subpath.clone();
    let name_for_clone = name.to_string();
    let declared_url = git.url.clone();
    let (local, manifest) = tokio::task::spawn_blocking(move || -> Result<_, Error> {
        let (clone_dir, head) =
            aube_store::git_shallow_clone(&remotes, &resolved_sha_for_clone, shallow, network)
                .map_err(|e| {
                    let (name, message) = (name_for_clone.clone(), e.to_string());
                    match e {
                        aube_store::Error::GitCommitMissing { .. } => {
                            Error::GitCommitMissing(name, message)
                        }
                        _ => Error::Registry(name, message),
                    }
                })?;
        let resolved = match tag_id {
            TagId::Own if resolved_sha_for_clone.len() == 40 => resolved_sha_for_clone,
            _ => head,
        };
        let pkg_root = match &subpath_for_clone {
            Some(sub) => clone_dir.join(sub),
            None => clone_dir.clone(),
        };
        let manifest = read_git_package_manifest(
            &name_for_clone,
            &pkg_root,
            "clone",
            subpath_for_clone.as_deref(),
        )?;
        // pnpm and Bun clone the recorded URL alone, so it has to work: SSH's
        // where HTTPS failed, or where the project asks for SSH and it answers.
        // A declared login stays, as it may be the only way in elsewhere, and so does
        // SSH offline, where nothing answers.
        let url = match hosted.filter(|hosted| hosted.login.is_empty()) {
            Some(hosted) if aube_util::engine_context().records_ssh_git_remote => {
                let ssh = [hosted.ssh_url()];
                let served = aube_store::git_clone_remote(&clone_dir);
                let asked = || {
                    declared_url.starts_with("ssh://")
                        && (network == NetworkMode::Offline
                            || aube_store::git_ls_first_remote(&ssh, network).is_ok())
                };
                if served.as_ref() == Some(&ssh[0]) || asked() {
                    ssh[0].clone()
                } else {
                    url
                }
            }
            _ => url,
        };
        Ok((
            LocalSource::Git(aube_lockfile::GitSource {
                url,
                committish,
                resolved,
                integrity: None,
                subpath: subpath_for_clone,
            }),
            manifest,
        ))
    })
    .await
    .map_err(|e| Error::Registry(name.to_string(), format!("git task panicked: {e}")))??;
    Ok((local, manifest, None))
}

/// Fetch a remote tarball URL, compute its sha512 integrity, and read
/// the enclosed `package.json`. Returns a fully-populated
/// `LocalSource::RemoteTarball` alongside the manifest the resolver's
/// local-dep branch acts on.
pub(crate) async fn resolve_remote_tarball(
    name: &str,
    tarball: &aube_lockfile::RemoteTarballSource,
    client: &RegistryClient,
) -> Result<(LocalSource, LocalManifest), Error> {
    let bytes = client
        .fetch_tarball_bytes(&tarball.url)
        .await
        .map_err(|e| {
            Error::Registry(
                name.to_string(),
                format!("fetch {}: {e}", aube_util::url::redact_url(&tarball.url)),
            )
        })?;
    let name_owned = name.to_string();
    let url = aube_util::url::redact_url(&tarball.url);
    let (integrity, manifest) = tokio::task::spawn_blocking(move || -> Result<_, Error> {
        let integrity = aube_store::sha512_integrity(&bytes);

        // Walk the tarball once to pull out the top-level
        // `package.json` (wrapper name varies, so the helper looks
        // at the first path component's basename, not a hardcoded
        // `package/package.json`).
        let manifest_bytes = read_tarball_package_json(&bytes)
            .map_err(|e| Error::Registry(name_owned.clone(), format!("tarball {url}: {e}")))?;
        let manifest = LocalManifest::parse(&manifest_bytes)
            .map_err(|e| Error::Registry(name_owned.clone(), e))?;
        Ok((integrity, manifest))
    })
    .await
    .map_err(|e| Error::Registry(name.to_string(), format!("tarball task panicked: {e}")))??;
    Ok((
        LocalSource::RemoteTarball(aube_lockfile::RemoteTarballSource {
            url: tarball.url.clone(),
            integrity,
            git_hosted: tarball.git_hosted,
        }),
        manifest,
    ))
}

/// A remote tarball the lockfile already pins, answered from the store:
/// the index the install saved under `(name, version, integrity)` plus
/// the `package.json` it points at. `None` on any miss, so the caller
/// downloads as before.
pub(crate) fn cached_remote_tarball(
    store: &aube_store::Store,
    locked: &aube_lockfile::LockedPackage,
    tarball: &aube_lockfile::RemoteTarballSource,
) -> Option<(LocalSource, LocalManifest)> {
    let index = store.peek_index(&locked.name, &locked.version, Some(&tarball.integrity))?;
    let content = aube_util::package_json::read(&index.get("package.json")?.store_path).ok()?;
    let manifest = LocalManifest::parse(content.as_bytes()).ok()?;
    Some((LocalSource::RemoteTarball(tarball.clone()), manifest))
}

/// Compressed bytes read from the head of a remote tarball when probing
/// for its manifest. npm-packed tarballs carry `package.json` as the
/// first entry, so this is generous; a tarball that puts it later just
/// misses the probe and gets fetched in full.
const REMOTE_MANIFEST_PROBE_BYTES: usize = 256 * 1024;

/// Read a remote tarball's `package.json` from the head of the body
/// without downloading the rest. `None` when the manifest is not inside
/// the probed prefix or the request fails — the caller falls back to
/// [`resolve_remote_tarball`].
pub(crate) async fn probe_remote_tarball_manifest(
    url: &str,
    client: &RegistryClient,
) -> Option<LocalManifest> {
    LocalManifest::parse(&probe_remote_package_json(url, client).await?).ok()
}

/// The `package.json` of a remote tarball, for a command that needs to know what
/// it installs before the install.
pub async fn fetch_tarball_package_json(
    url: &str,
    client: &RegistryClient,
) -> Result<Vec<u8>, Error> {
    if let Some(manifest) = probe_remote_package_json(url, client).await {
        return Ok(manifest);
    }
    let failed = |error: String| Error::Registry(aube_util::url::redact_url(url), error);
    let bytes = client
        .fetch_tarball_bytes(url)
        .await
        .map_err(|e| failed(e.to_string()))?;
    read_tarball_package_json(&bytes).map_err(failed)
}

async fn probe_remote_package_json(url: &str, client: &RegistryClient) -> Option<Vec<u8>> {
    let prefix = client
        .fetch_tarball_prefix(url, REMOTE_MANIFEST_PROBE_BYTES)
        .await
        .map_err(|e| {
            tracing::debug!(
                url = %aube_util::url::redact_url(url),
                "remote tarball manifest probe failed: {e}"
            );
        })
        .ok()?;
    read_tarball_package_json(&prefix).ok()
}

#[cfg(test)]
mod source_match_tests {
    use super::*;

    #[test]
    fn a_local_override_is_recorded_from_its_importer() {
        for (value, importer, recorded) in [
            ("file:./bare", ".", "file:bare"),
            ("link:./libs/x", "packages/a", "link:../../libs/x"),
            ("link:../x", "packages/a", "link:../../../x"),
            ("link:./packages/a", "packages/a", "link:."),
            ("workspace:./ui", "app", "workspace:../ui"),
            ("workspace:./app/ui", "app", "workspace:./ui"),
            ("file:~/x", "packages/a", "file:~/x"),
            ("^1.0.0", "packages/a", "^1.0.0"),
        ] {
            assert_eq!(importer_specifier(value, importer), recorded);
            assert!(
                aube_util::overrides::OverrideSelection::CURRENT.records(recorded, value, importer),
                "{value} from {importer}"
            );
        }
    }

    #[test]
    fn a_held_source_matches_only_the_declaration_it_came_from() {
        let parse = |spec: &str| LocalSource::parse(spec, Path::new("")).unwrap();
        let tarball = parse("https://example.com/a.tgz");
        assert!(source_matches_declaration(
            &tarball,
            "https://example.com/a.tgz"
        ));
        assert!(!source_matches_declaration(
            &tarball,
            "https://example.com/fork.tgz"
        ));
        assert!(!source_matches_declaration(&tarball, "^1.0.0"));
        assert!(source_matches_declaration(
            &parse("file:vendor/a"),
            "file:./vendor/a"
        ));
    }

    #[test]
    fn a_held_git_source_matches_by_repository_and_commit() {
        let sha = "98e8ff1da1a89f93d1397a24d7413ed15421c139";
        let git = |url: &str, subpath: Option<&str>| {
            LocalSource::Git(GitSource {
                url: url.to_string(),
                committish: None,
                resolved: sha.to_string(),
                integrity: None,
                subpath: subpath.map(str::to_string),
            })
        };
        let cloned = git("git+ssh://git@github.com/acme/child.git", None);
        // Yarn Berry's lockfile keeps an SCP-style path after `ssh://` verbatim.
        let berry = git("git+ssh://git@github.com:acme/child.git", None);
        let archived = LocalSource::parse(
            &format!("https://codeload.github.com/acme/child/tar.gz/{sha}"),
            Path::new(""),
        )
        .unwrap();
        for held in [&cloned, &berry, &archived] {
            for declared in [
                format!("github:acme/child#{sha}"),
                format!("acme/child#{sha}"),
                format!("git+ssh://git@github.com:acme/child.git#{sha}"),
                format!("git+ssh://git@github.com/acme/child.git#{sha}"),
                format!("git+https://github.com/acme/child.git#{}", &sha[..7]),
                format!("https://me:token@github.com/acme/child#{sha}"),
                format!("https://codeload.github.com/acme/child/tar.gz/{sha}"),
                "github:acme/child#main".to_string(),
                "github:acme/child".to_string(),
            ] {
                assert!(
                    source_matches_declaration(held, &declared),
                    "{held:?} is what {declared} asks for"
                );
            }
            for declared in [
                format!("github:acme/fork#{sha}"),
                "github:acme/child#0000000000000000000000000000000000000000".to_string(),
                "https://example.com/child.tgz".to_string(),
                "^1.0.0".to_string(),
            ] {
                assert!(
                    !source_matches_declaration(held, &declared),
                    "{held:?} is not what {declared} asks for"
                );
            }
        }

        let other_host = git("https://git.example.com/a.git", None);
        assert!(source_matches_declaration(
            &other_host,
            "git+https://git.example.com/a.git#main"
        ));
        assert!(!source_matches_declaration(
            &other_host,
            "git+https://git.example.com/fork.git"
        ));
        assert!(!source_matches_declaration(
            &git("https://git.example.com/a.git", Some("packages/a")),
            "git+https://git.example.com/a.git"
        ));
        assert!(source_matches_declaration(
            &git("git+ssh://git@git.example.com:group/a.git", None),
            "git+ssh://git@git.example.com:group/a.git#main"
        ));
    }
}

#[cfg(test)]
mod rebase_local_tests {
    use super::*;
    use std::path::{Path, PathBuf};

    #[test]
    fn workspace_file_climbs_out_of_importer_to_root_sibling() {
        // packages/app importer declares `file:../../vendor-dir`.
        // Expected result: `vendor-dir` (workspace-root relative),
        // collapsed down from the intermediate
        // `packages/app/../../vendor-dir` form.
        let local = LocalSource::Directory(PathBuf::from("../../vendor-dir"));
        let rebased = rebase_local(&local, Path::new("packages/app"), Path::new(""));
        match rebased {
            LocalSource::Directory(p) => assert_eq!(p, PathBuf::from("vendor-dir")),
            other => panic!("expected Directory, got {other:?}"),
        }
    }

    #[test]
    fn two_importers_referencing_same_target_collide_on_dep_path() {
        // Both importers end up pointing at the same on-disk path —
        // the encoded dep_path must match so they de-dupe in the
        // lockfile.
        let a = rebase_local(
            &LocalSource::Directory(PathBuf::from("../../vendor-dir")),
            Path::new("packages/app"),
            Path::new(""),
        );
        let b = rebase_local(
            &LocalSource::Directory(PathBuf::from("../vendor-dir")),
            Path::new("packages"),
            Path::new(""),
        );
        assert_eq!(a.dep_path("vendor-dir"), b.dep_path("vendor-dir"));
    }

    #[test]
    fn root_and_transitive_exec_paths_collide_on_dep_path() {
        let root = rebase_local(
            &LocalSource::Exec(PathBuf::from("./scripts/generate-exec.js")),
            Path::new(""),
            Path::new(""),
        );
        let transitive = rebase_local(
            &LocalSource::Exec(PathBuf::from("../../scripts/generate-exec.js")),
            Path::new("packages/portal"),
            Path::new(""),
        );
        assert_eq!(root.dep_path("exec-pkg"), transitive.dep_path("exec-pkg"));
    }

    #[test]
    fn normalize_preserves_unresolvable_leading_parent() {
        // `..` at the root of the project is still meaningful —
        // don't silently drop it.
        assert_eq!(
            normalize_lexical(Path::new("../vendor")),
            PathBuf::from("../vendor")
        );
    }

    #[test]
    fn dep_path_and_specifier_use_posix_separators() {
        // Backslash-separated input (as Windows would store) must
        // hash and render the same as a forward-slash equivalent so
        // a checked-in lockfile resolves identically on either OS.
        let win = LocalSource::Directory(PathBuf::from("vendor\\nested\\dir"));
        let unix = LocalSource::Directory(PathBuf::from("vendor/nested/dir"));
        assert_eq!(win.dep_path("foo"), unix.dep_path("foo"));
        assert_eq!(win.specifier(), "file:vendor/nested/dir");
        assert_eq!(unix.specifier(), "file:vendor/nested/dir");
    }

    #[test]
    fn exec_script_must_stay_inside_project_root() {
        let temp = tempfile::tempdir().unwrap();
        let project_root = temp.path().join("project");
        let outside = temp.path().join("outside.js");
        std::fs::create_dir(&project_root).unwrap();
        std::fs::write(&outside, "").unwrap();

        let local = LocalSource::Exec(PathBuf::from("../outside.js"));
        let err = resolve_exec_script_path(&local, &project_root).unwrap_err();
        assert!(err.contains("resolves outside project root"), "{err}");
    }

    #[test]
    fn exec_script_inside_project_root_is_allowed() {
        let temp = tempfile::tempdir().unwrap();
        let project_root = temp.path().join("project");
        let script_dir = project_root.join("scripts");
        let script = script_dir.join("generate.js");
        std::fs::create_dir_all(&script_dir).unwrap();
        std::fs::write(&script, "").unwrap();

        let local = LocalSource::Exec(PathBuf::from("scripts/generate.js"));
        let resolved = resolve_exec_script_path(&local, &project_root).unwrap();
        assert_eq!(resolved, script.canonicalize().unwrap());
    }
}

#[cfg(test)]
mod cve_audit_tarball_bomb {
    use super::*;
    use std::io::Write;

    fn build_zero_tarball(uncompressed_size: usize) -> Vec<u8> {
        let mut tar_buf: Vec<u8> = Vec::new();
        {
            let mut builder = tar::Builder::new(&mut tar_buf);
            let payload = vec![0u8; uncompressed_size];
            let mut header = tar::Header::new_gnu();
            header.set_path("pkg/package.json").unwrap();
            header.set_size(payload.len() as u64);
            header.set_mode(0o644);
            header.set_cksum();
            builder.append(&header, &payload[..]).unwrap();
            builder.finish().unwrap();
        }
        let mut gz = Vec::new();
        {
            let mut enc = flate2::write::GzEncoder::new(&mut gz, flate2::Compression::best());
            enc.write_all(&tar_buf).unwrap();
            enc.finish().unwrap();
        }
        gz
    }

    fn build_dummy_then_package_json(dummy_size: usize) -> Vec<u8> {
        let mut tar_buf: Vec<u8> = Vec::new();
        {
            let mut builder = tar::Builder::new(&mut tar_buf);
            let dummy = vec![0u8; dummy_size];
            let mut h1 = tar::Header::new_gnu();
            h1.set_path("pkg/dummy.bin").unwrap();
            h1.set_size(dummy.len() as u64);
            h1.set_mode(0o644);
            h1.set_cksum();
            builder.append(&h1, &dummy[..]).unwrap();
            let manifest = b"{\"name\":\"x\",\"version\":\"0.0.1\"}";
            let mut h2 = tar::Header::new_gnu();
            h2.set_path("pkg/package.json").unwrap();
            h2.set_size(manifest.len() as u64);
            h2.set_mode(0o644);
            h2.set_cksum();
            builder.append(&h2, &manifest[..]).unwrap();
            builder.finish().unwrap();
        }
        let mut gz = Vec::new();
        {
            let mut enc = flate2::write::GzEncoder::new(&mut gz, flate2::Compression::best());
            enc.write_all(&tar_buf).unwrap();
            enc.finish().unwrap();
        }
        gz
    }

    // The ceiling is exercised through the cap parameter at 64 MiB: the
    // production constant is 1 GiB, and materializing a tarball past it
    // in memory is what these tests exist to avoid.
    const TEST_CAP: u64 = 64 * 1024 * 1024;

    #[test]
    fn read_tarball_package_json_rejects_decompression_bomb() {
        let bomb = build_zero_tarball(200 * 1024 * 1024);
        assert!(
            bomb.len() < 400 * 1024,
            "compressed bomb too large to call this an amplification: {}",
            bomb.len()
        );
        let result = read_tarball_package_json_capped(&bomb, TEST_CAP);
        assert!(
            result.is_err(),
            "200 MiB decompressed payload must be rejected by the cap, got {:?}",
            result.as_ref().map(|b| b.len())
        );
    }

    #[test]
    fn read_tarball_package_json_rejects_dummy_entry_amplification() {
        let bomb = build_dummy_then_package_json(200 * 1024 * 1024);
        assert!(
            bomb.len() < 400 * 1024,
            "compressed multi-entry bomb too large: {}",
            bomb.len()
        );
        let result = read_tarball_package_json_capped(&bomb, TEST_CAP);
        assert!(
            result.is_err(),
            "decompressed dummy entry preceding package.json must hit the output cap"
        );
    }

    /// `next`'s registry tarball puts `package/package.json` after 80 MiB
    /// of other entries (186 MiB unpacked in total). The production cap
    /// must read past that, and the skip-through must keep counting
    /// against it, so the same shape is rejected the moment it exceeds
    /// the ceiling.
    #[test]
    fn production_cap_reads_past_next_sized_entries_before_package_json() {
        let next_shaped = build_dummy_then_package_json(80 * 1024 * 1024);
        let manifest = read_tarball_package_json(&next_shaped)
            .expect("80 MiB of entries before package.json is a real package, not a bomb");
        assert_eq!(manifest, b"{\"name\":\"x\",\"version\":\"0.0.1\"}");
        assert!(
            read_tarball_package_json_capped(&next_shaped, TEST_CAP).is_err(),
            "the same tarball must fail under a cap smaller than its skipped prefix"
        );
        const _: () = assert!(
            MAX_RESOLVE_TARBALL_DECOMPRESSED_BYTES >= 1 << 30,
            "resolver cap must not drop below aube-store's 1 GiB extraction cap"
        );
    }
}

#[cfg(test)]
mod hosted_git_local_source_tests {
    use super::*;

    const SHA: &str = "78e559baa908942097330f7967dfbf623ebc2529";

    #[test]
    fn hosted_sha_without_subpath_becomes_codeload_remote_tarball() {
        let codeload = format!("https://codeload.github.com/xmppo/node-expat/tar.gz/{SHA}");
        let src = hosted_git_local_source(
            "git+ssh://git@github.com/xmppo/node-expat.git".to_string(),
            Some(format!("v2.4.3#{SHA}")),
            SHA.to_string(),
            None,
            Some("sha512-deadbeef".to_string()),
            Some(codeload.as_str()),
        );
        match src {
            LocalSource::RemoteTarball(t) => {
                // pnpm keys the lockfile entry by this flat tarball URL.
                assert_eq!(t.url, codeload);
                assert_eq!(t.integrity, "sha512-deadbeef");
                assert!(t.git_hosted, "codeload archives must flag gitHosted");
                // The specifier the writer threads into snapshot deps and
                // the packages key is exactly the codeload URL.
                assert_eq!(
                    LocalSource::RemoteTarball(t).specifier(),
                    codeload,
                    "specifier must be the bare codeload URL pnpm records"
                );
            }
            other => panic!("expected RemoteTarball, got {other:?}"),
        }
    }

    #[test]
    fn subpath_selector_stays_git() {
        // A flat tarball can't address a repo subdirectory, so pnpm keeps
        // `&path:` deps as `type: git`. We must too.
        let codeload = format!("https://codeload.github.com/acme/mono/tar.gz/{SHA}");
        let src = hosted_git_local_source(
            "git+ssh://git@github.com/acme/mono.git".to_string(),
            Some(SHA.to_string()),
            SHA.to_string(),
            Some("packages/leaf".to_string()),
            Some("sha512-x".to_string()),
            Some(codeload.as_str()),
        );
        match src {
            LocalSource::Git(g) => {
                assert_eq!(g.resolved, SHA);
                assert_eq!(g.subpath.as_deref(), Some("packages/leaf"));
            }
            other => panic!("expected Git with subpath, got {other:?}"),
        }
    }

    #[test]
    fn no_codeload_url_stays_git() {
        // Non-hosted / ssh-only sources have no flat archive URL; pnpm
        // records those as `type: git` and so do we.
        let src = hosted_git_local_source(
            "git+ssh://git@example.com/internal/dep.git".to_string(),
            Some(SHA.to_string()),
            SHA.to_string(),
            None,
            Some("sha512-y".to_string()),
            None,
        );
        match src {
            LocalSource::Git(g) => {
                assert_eq!(g.url, "git+ssh://git@example.com/internal/dep.git");
                assert_eq!(g.integrity.as_deref(), Some("sha512-y"));
            }
            other => panic!("expected Git, got {other:?}"),
        }
    }
}

#[cfg(test)]
mod git_package_manifest_tests {
    use super::*;

    #[test]
    fn missing_git_package_json_defaults_to_empty_manifest() {
        let temp = tempfile::tempdir().unwrap();
        std::fs::write(temp.path().join("schema.json"), "{}").unwrap();

        let manifest = read_git_package_manifest("asset-only", temp.path(), "clone", None).unwrap();

        assert_eq!(manifest.version, "0.0.0");
        assert!(manifest.dependencies.is_empty());
    }

    #[test]
    fn invalid_git_package_json_still_errors() {
        let temp = tempfile::tempdir().unwrap();
        std::fs::write(temp.path().join("package.json"), "{").unwrap();

        let err = read_git_package_manifest("broken", temp.path(), "clone", None).unwrap_err();

        assert!(
            err.to_string().contains("parse package.json in clone"),
            "{err}"
        );
    }

    #[test]
    fn missing_git_subpath_still_errors() {
        let temp = tempfile::tempdir().unwrap();
        let missing = temp.path().join("packages/missing");

        let err = read_git_package_manifest(
            "missing-subpath",
            &missing,
            "clone",
            Some("packages/missing"),
        )
        .unwrap_err();

        assert!(
            err.to_string()
                .contains("stat git package root in clone at /packages/missing"),
            "{err}"
        );
    }
}

#[cfg(test)]
mod semver_tag_tests {
    use super::*;

    const REFS: &str = "\
1111111111111111111111111111111111111111\tHEAD
1111111111111111111111111111111111111111\trefs/heads/main
2222222222222222222222222222222222222222\trefs/tags/1.9.0
3333333333333333333333333333333333333333\trefs/tags/v2.0.0
4444444444444444444444444444444444444444\trefs/tags/v2.1.0
5555555555555555555555555555555555555555\trefs/tags/v2.1.0^{}
6666666666666666666666666666666666666666\trefs/tags/v2.2.0-beta.1
7777777777777777777777777777777777777777\trefs/tags/v3.0.0
8888888888888888888888888888888888888888\trefs/tags/release-2.9
";

    #[test]
    fn picks_the_highest_satisfying_tag_and_its_peeled_commit() {
        // v2.1.0 is annotated: the commit is its `^{}` line, not the tag object.
        assert_eq!(pick_semver_tag(REFS, "^2.0.0").unwrap(), "5".repeat(40));
        assert_eq!(pick_semver_tag(REFS, "~2.0.0").unwrap(), "3".repeat(40));
        assert_eq!(pick_semver_tag(REFS, "1.x").unwrap(), "2".repeat(40));
        // A prerelease only when the range names one on the same tuple.
        assert_eq!(
            pick_semver_tag(REFS, "^2.2.0-beta.0").unwrap(),
            "6".repeat(40)
        );
    }

    #[test]
    fn reports_the_tags_it_could_choose_from() {
        let err = pick_semver_tag(REFS, "^4.0.0").unwrap_err();
        assert!(err.contains("semver:^4.0.0"), "{err}");
        assert!(
            err.contains("1.9.0, v2.0.0, v2.1.0, v2.2.0-beta.1, v3.0.0"),
            "{err}"
        );
        assert!(!err.contains("release-2.9"), "{err}");
    }
}
