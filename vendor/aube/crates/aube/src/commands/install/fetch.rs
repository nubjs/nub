use super::critical_path::is_likely_native_build;
use super::default_trust::decide_package_build;
use super::git_prepare::{
    OuterInstall, ScratchDir, archive_has_path, checkout_build_allowed, checkout_needs_build,
    run_git_dep_prepare, scratch_copy_off_worker, scratch_from_index_off_worker,
};
#[cfg(test)]
use super::index_remap::remap_indices_to_contextualized;
use super::index_remap::strip_peer_context_suffix;
use super::lifecycle::run_import_on_blocking;
use super::settings::{
    default_lockfile_network_concurrency, resolve_network_concurrency,
    resolve_strict_store_integrity, resolve_strict_store_pkg_content_check,
    resolve_verify_store_integrity,
};
use super::unfetched::{FetchFailure, UnfetchedArchives};
use crate::commands::{
    LifecycleScripts, pack, packument_cache_dir, resolve_virtual_store_dir,
    resolve_virtual_store_dir_max_length,
};
use crate::diagnostic::IntoDiagnostic;
use crate::progress::InstallProgress;
use aube_lockfile::dep_path_filename::dep_path_to_filename;
use aube_lockfile::registry_in_key;
use aube_registry::RegistryPackage;
use aube_resolver::Unfetched;
use miette::{Context, miette};
use rayon::prelude::*;
use std::collections::{BTreeMap, HashMap};

/// `failed to fetch …` as a report, carrying the sandbox help when the
/// registry client classified the failure as a network deny — the one case
/// where the remedy is environmental and "check auth" would mislead an agent.
pub(crate) fn fetch_failure(e: &aube_registry::Error, message: String) -> miette::Report {
    let report = coded(e, message);
    let report = match e {
        aube_registry::Error::NetworkDenied(_) => {
            report.with_help(aube_util::agent_sandbox::network_denied_help())
        }
        _ => report,
    };
    FetchFailure::report(report, e.into())
}

/// `message` with the code of `error`, which decides the exit status.
pub(crate) fn coded(error: &dyn miette::Diagnostic, message: String) -> miette::MietteDiagnostic {
    let report = miette::MietteDiagnostic::new(message);
    match error.code() {
        Some(code) => report.with_code(code.to_string()),
        None => report,
    }
}

/// What to do where the repository of git dependency `name` may no longer have the
/// commit the lockfile holds.
fn lost_commit_help(name: &str) -> String {
    format!(
        "a force-push can remove a commit from a repository; `{} {name}` locks {name} to a \
         commit that is there now",
        aube_util::cmd("update")
    )
}

/// The checkout that git dependency `name` is installed from. The first of these that there
/// is, as in npm and pnpm:
///
/// 1. What an earlier call left in the cache, the resolver's or another install's.
/// 2. For a GitHub package of a `bun.lock`, or of a lockfile made from one, the archive
///    that has its hash `bun_integrity`.
/// 3. The archive that GitHub, GitLab or Bitbucket serves of a public repository. It takes
///    no `git` binary and no SSH key, and only the whole commit.
/// 4. A clone, over HTTPS and then SSH where the repository is on one of those hosts, so
///    that a `git+ssh://git@github.com/…` lockfile works without a key, and a private
///    repository with only a key. Any other is cloned from the URL that the lockfile has.
async fn git_checkout(
    client: &aube_registry::client::RegistryClient,
    git: &aube_lockfile::GitSource,
    bun_integrity: Option<&str>,
    git_shallow_hosts: &[String],
    name: &str,
    chain: &str,
) -> miette::Result<aube_store::CachedCheckout> {
    let resolved = git.resolved.clone();
    let source = aube_lockfile::LocalSource::Git(git.clone()).specifier();
    let spec = aube_util::url::redact_url(&source);
    let hosted = aube_lockfile::parse_hosted_git(&git.url);
    let remotes = aube_lockfile::git_remote_urls(&git.url);
    let url = remotes[0].clone();

    // The first digits and Bun's hash name no entry. A note leads from the digits to it.
    let pinned = git.integrity.as_deref().filter(|_| bun_integrity.is_none());
    if let Some(cached) = aube_store::cached_checkout(&url, &resolved, pinned) {
        return Ok(cached);
    }
    if let Some(integrity) = bun_integrity
        && let Some(archive) = aube_resolver::fetch_bun_archive(client, git, integrity)
            .await
            .map_err(|e| miette!("{spec}: {e}{chain}"))?
    {
        return Ok(archive);
    }
    if let Some(url_to_fetch) = hosted.and_then(|h| h.tarball_url(&resolved)) {
        match client.fetch_commit_archive(&url_to_fetch).await {
            Ok(bytes) => {
                let bytes_vec = bytes.to_vec();
                if let Some(pinned) = &git.integrity {
                    aube_store::verify_integrity(&bytes_vec, pinned)
                        .map_err(|e| miette!("{spec}: {e}{chain}"))?;
                }
                let integrity = git
                    .integrity
                    .clone()
                    .unwrap_or_else(|| aube_store::sha512_integrity(&bytes_vec));
                let integrity_for_extract = integrity.clone();
                let resolved_for_extract = resolved.clone();
                match tokio::task::spawn_blocking(move || {
                    aube_store::extract_codeload_tarball(
                        &bytes_vec,
                        &url,
                        &resolved_for_extract,
                        Some(&integrity_for_extract),
                    )
                })
                .await
                .map_err(|e| miette!("codeload extract task panicked: {e}"))?
                {
                    Ok((dir, commit)) => {
                        return Ok(aube_store::CachedCheckout {
                            dir,
                            commit,
                            integrity: Some(integrity),
                            archived: true,
                            tag: None,
                        });
                    }
                    Err(e) => {
                        tracing::debug!(
                            %spec,
                            "codeload extract failed, falling back to git clone: {e}",
                        );
                    }
                }
            }
            Err(e) => {
                tracing::debug!(
                    %spec,
                    url = %aube_util::url::redact_url(&url_to_fetch),
                    "codeload fetch failed, falling back to git clone: {e}",
                );
            }
        }
    }

    let shallow = aube_store::git_host_in_list(&remotes[0], git_shallow_hosts);
    let network = client.network_mode();
    let (dir, commit) = tokio::task::spawn_blocking(move || {
        aube_store::git_shallow_clone(&remotes, &resolved, shallow, network)
    })
    .await
    .map_err(|e| miette!("git clone task panicked: {e}{chain}"))?
    .map_err(|e| {
        let report = coded(&e, format!("failed to clone {spec}: {e}{chain}"));
        match e {
            aube_store::Error::Offline(_) => {
                coded(&e, format!("failed to fetch {name}: {e}{chain}"))
            }
            aube_store::Error::GitCommitMissing { .. } => report.with_help(lost_commit_help(name)),
            _ => report,
        }
    })?;
    Ok(aube_store::CachedCheckout {
        dir,
        commit,
        integrity: None,
        archived: false,
        tag: None,
    })
}

/// The whole commit of each of `packages` that has only the first digits of one, by its
/// key: `bun.lock` keeps seven of a GitHub commit, and an approval names the whole one.
/// It is that of the checkout which the package is then installed from. A package that
/// may build already is left as the lockfile has it.
///
/// An annotated tag has an id of its own there, which an archive doesn't tell. The
/// repository is asked for it if the package has something to approve.
pub(super) async fn whole_commits(
    packages: &BTreeMap<String, aube_lockfile::LockedPackage>,
    policy: &aube_scripts::BuildPolicy,
    make_client: impl Fn() -> aube_registry::client::RegistryClient,
    git_shallow_hosts: &[String],
) -> miette::Result<BTreeMap<String, String>> {
    let mut commits = BTreeMap::new();
    let mut client = None;
    for (key, pkg) in packages {
        let Some(aube_lockfile::LocalSource::Git(git)) = &pkg.local_source else {
            continue;
        };
        if !git.is_cut_short()
            || decide_package_build(policy, pkg) == aube_scripts::AllowDecision::Allow
        {
            continue;
        }
        let client = client.get_or_insert_with(&make_client);
        let chain = crate::dep_chain::format_chain_for(&pkg.name, &pkg.version);
        let bun_integrity = pkg.bun_archive_integrity();
        let checkout = git_checkout(
            client,
            git,
            bun_integrity,
            git_shallow_hosts,
            &pkg.name,
            &chain,
        )
        .await?;
        let of_a_tag = checkout.archived && !checkout.commit.starts_with(&git.resolved);
        if of_a_tag && !has_builds(&checkout.dir, git.subpath.as_deref()) {
            continue;
        }
        let (remotes, id) = (
            aube_lockfile::git_remote_urls(&git.url),
            git.resolved.clone(),
        );
        let network = client.network_mode();
        let whole = tokio::task::spawn_blocking(move || {
            aube_store::git_full_id(&remotes, &id, &checkout, network)
        })
        .await
        .into_diagnostic()?;
        commits.extend(whole.map(|commit| (key.clone(), commit)));
    }
    Ok(commits)
}

/// Give each git package of a lockfile that is being converted its whole commit, as every
/// lockfile but Bun's has it: pnpm refuses the seven digits that `bun.lock` keeps of a
/// GitHub commit. The install takes the same checkout then. A package that can't be fetched
/// now stays as it is, which Nub installs too.
pub(super) async fn complete_converted_commits(
    graph: &mut aube_lockfile::LockfileGraph,
    client: &aube_registry::client::RegistryClient,
    git_shallow_hosts: &[String],
) {
    for pkg in graph.packages.values_mut() {
        let bun_integrity = pkg.bun_archive_integrity().map(str::to_string);
        let Some(aube_lockfile::LocalSource::Git(git)) = &mut pkg.local_source else {
            continue;
        };
        if !git.is_cut_short() {
            continue;
        }
        let bun_integrity = bun_integrity.as_deref();
        match git_checkout(client, git, bun_integrity, git_shallow_hosts, &pkg.name, "").await {
            Ok(checkout) => {
                git.resolved = checkout.commit;
                // It is of the archive that Bun has for the digits.
                pkg.integrity = None;
            }
            Err(e) => tracing::debug!("{} keeps the digits of its commit: {e}", pkg.name),
        }
    }
}

/// Have the Git packages of `graph` fetched again. A checkout has no hashes that its files could
/// be compared with.
pub(super) fn forget_checkouts(graph: &aube_lockfile::LockfileGraph) {
    let sources = graph.packages.values().map(|pkg| pkg.local_source.as_ref());
    for git in sources.filter_map(|source| source?.git_prepared_source()) {
        let url = &aube_lockfile::git_remote_urls(&git.url)[0];
        aube_store::forget_checkout(url, &git.resolved, git.integrity.as_deref());
    }
}

/// Whether the package in `checkout` has scripts that an install asks an approval for.
fn has_builds(checkout: &std::path::Path, subpath: Option<&str>) -> bool {
    let dir = subpath.map_or(checkout.to_path_buf(), |sub| checkout.join(sub));
    aube_manifest::PackageJson::from_path(&dir.join("package.json")).is_ok_and(|manifest| {
        checkout_needs_build(&manifest, |path| dir.join(path).exists())
            || aube_scripts::has_dep_lifecycle_work(&dir, &manifest)
    })
}

/// Import a `file:` directory or an unbuilt git checkout as pnpm installs both: the files npm
/// would pack (`files`, `.npmignore` / `.gitignore`, the always-included names), or every file
/// when `all` (`deployAllFiles`, a portal or `exec:`) is set. Both come with what the package
/// bundles. A built git checkout already goes through `pack::build_archive`, so all three paths
/// install the same selection.
async fn import_package_directory(
    store: &std::sync::Arc<aube_store::Store>,
    dir: &std::path::Path,
    all: bool,
) -> Result<aube_store::PackageIndex, String> {
    let (store, dir) = (store.clone(), dir.to_path_buf());
    tokio::task::spawn_blocking(move || {
        let manifest = pack::manifest_or_default(&dir).map_err(|e| e.to_string())?;
        if !all {
            let packed = pack::collect_package_files(&dir, &manifest).map_err(|e| e.to_string())?;
            return store.import_files(&packed).map_err(|e| e.to_string());
        }
        let mut index = store.import_directory(&dir).map_err(|e| e.to_string())?;
        let bundled = pack::bundled_files(&dir, &manifest).map_err(|e| e.to_string())?;
        index.extend(store.import_files(&bundled).map_err(|e| e.to_string())?);
        Ok(index)
    })
    .await
    .map_err(|e| format!("import task panicked: {e}"))?
}

/// The copies of a package that comes from an address or a folder. It is imported every time
/// and mostly without an index, so nothing says that the store had lost it. Its copies are
/// replaced when the import ends, if any package's files were found damaged by then.
struct CopiesOfSource<'a> {
    store: &'a aube_store::Store,
    key: String,
}

impl<'a> CopiesOfSource<'a> {
    fn new(store: &'a aube_store::Store, source: &aube_lockfile::LocalSource, name: &str) -> Self {
        Self {
            store,
            key: source.dep_path(name),
        }
    }

    fn replace(&self) {
        self.store.replace_copies(&self.key);
    }
}

impl Drop for CopiesOfSource<'_> {
    fn drop(&mut self) {
        if self.store.was_damaged() {
            self.replace();
        }
    }
}

/// Materialize a local-source package into the store.
///
/// `Directory` walks the target and hash-imports every file; `Tarball`
/// opens the `.tgz` and reuses the normal tarball importer. `Link`
/// returns `None` because link deps never have a store-backed index —
/// the linker symlinks directly to the target in step 2. `Portal`
/// imports the target package like a directory so its dependency graph
/// is linked, and `Exec` runs the generator into a temp build dir.
#[allow(clippy::too_many_arguments)]
pub(super) async fn import_local_source(
    store: &std::sync::Arc<aube_store::Store>,
    project_root: &std::path::Path,
    local: &aube_lockfile::LocalSource,
    client: Option<&std::sync::Arc<aube_registry::client::RegistryClient>>,
    scripts: LifecycleScripts,
    git_prepare_depth: u32,
    inherited_build_policy: Option<std::sync::Arc<aube_scripts::BuildPolicy>>,
    git_shallow_hosts: &[String],
    deploy_all_files: bool,
    pkg_name: &str,
    pkg_version: &str,
    bun_archive_integrity: Option<&str>,
) -> miette::Result<Option<aube_store::PackageIndex>> {
    // `chain` is appended to per-error messages below so users see
    // *why* a `file:` / `link:` / git / remote-tarball dep was pulled
    // in. Empty when the package isn't in the resolved chain index
    // (e.g. when the install pipeline hasn't seeded one yet for an
    // out-of-band caller).
    let chain = crate::dep_chain::format_chain_for(pkg_name, pkg_version);
    use aube_lockfile::LocalSource;
    let copies = CopiesOfSource::new(store, local, pkg_name);
    match local {
        LocalSource::Link(_) => Ok(None),
        LocalSource::Directory(rel) | LocalSource::Portal(rel) => {
            let abs = project_root.join(rel);
            if !abs.is_dir() {
                // The project's own scripts can still build it, and fill the copy then.
                if super::project_published_from(&abs).is_some() {
                    return Ok(Some(Default::default()));
                }
                return Err(miette!(
                    "local dependency {}: {} is not a directory{chain}",
                    local.specifier(),
                    abs.display()
                ));
            }
            // A portal is a link that also carries its dependencies, so it keeps every file.
            let all = deploy_all_files || matches!(local, LocalSource::Portal(_));
            let index = import_package_directory(store, &abs, all)
                .await
                .map_err(|e| miette!("failed to import {}: {e}{chain}", local.specifier()))?;
            Ok(Some(index))
        }
        LocalSource::Exec(_) => {
            if scripts.ignored() {
                return Err(miette!(
                    "{} requires executing its generator, but scripts are disabled{chain}",
                    local.specifier()
                ));
            }
            let script = aube_resolver::resolve_exec_script_path(local, project_root)
                .map_err(|e| miette!("exec dependency {}: {e}{chain}", local.specifier()))?;
            let temp = tempfile::Builder::new()
                .prefix(&format!("{}-exec-", aube_util::prog()))
                .tempdir()
                .into_diagnostic()
                .wrap_err_with(|| format!("create temp dir for {}{chain}", local.specifier()))?;
            let build_dir = temp.path().join("build");
            let temp_dir = temp.path().join("temp");
            std::fs::create_dir_all(&build_dir)
                .into_diagnostic()
                .wrap_err_with(|| {
                    format!("create exec build dir for {}{chain}", local.specifier())
                })?;
            std::fs::create_dir_all(&temp_dir)
                .into_diagnostic()
                .wrap_err_with(|| {
                    format!("create exec temp dir for {}{chain}", local.specifier())
                })?;
            let env = serde_json::json!({
                "tempDir": temp_dir,
                "buildDir": build_dir,
                "locator": format!("{pkg_name}@{}", local.specifier()),
            });
            let status = tokio::process::Command::new(crate::runtime::internal_node_program())
                .arg("-e")
                .arg(aube_resolver::YARN_EXEC_WRAPPER)
                .arg(&script)
                .env("AUBE_YARN_EXEC_ENV", env.to_string())
                .current_dir(project_root)
                .status()
                .await
                .map_err(|e| {
                    miette!(
                        "execute {} with Node.js from PATH: {e}{chain}",
                        local.specifier()
                    )
                })?;
            if !status.success() {
                return Err(miette!(
                    "exec dependency {} failed with status {status}{chain}",
                    local.specifier()
                ));
            }
            let index = import_package_directory(store, &build_dir, true)
                .await
                .map_err(|e| {
                    miette!(
                        "failed to import generated {}: {e}{chain}",
                        local.specifier()
                    )
                })?;
            Ok(Some(index))
        }
        LocalSource::Tarball(rel) => {
            let abs = project_root.join(rel);
            let bytes = std::fs::read(&abs)
                .into_diagnostic()
                .wrap_err_with(|| format!("read {}{chain}", abs.display()))?;
            let index = store
                .import_tarball(&bytes)
                .map_err(|e| miette!("failed to import {}: {e}{chain}", local.specifier()))?;
            Ok(Some(index))
        }
        LocalSource::Git(g) => {
            let client = source_client(client, local, &chain)?;
            let spec = aube_util::url::redact_url(&local.specifier());
            let checkout = git_checkout(
                client,
                g,
                bun_archive_integrity,
                git_shallow_hosts,
                pkg_name,
                &chain,
            );
            let clone_dir = checkout.await?.dir;

            // `&path:/<sub>` narrows the package root to a
            // subdirectory of the cloned repo (pnpm-compatible).
            // Everything below this line — manifest read, prepare
            // scratch copy, archive build, plain directory import —
            // operates on the subdir rather than the whole clone.
            //
            // Defense in depth against a `..`-laden subpath: the
            // parser already rejects them, but we also canonicalize
            // and assert the result stays under `clone_dir` so a
            // future code path that fills `subpath` from a different
            // source can't bypass the check.
            let pkg_root = match &g.subpath {
                Some(sub) => clone_dir.join(sub),
                None => clone_dir.clone(),
            };
            if !pkg_root.is_dir() {
                return Err(miette!(
                    "git dep {spec}: subpath {} not found in clone{chain}",
                    pkg_root.display()
                ));
            }
            if g.subpath.is_some() {
                let canonical_clone = clone_dir
                    .canonicalize()
                    .into_diagnostic()
                    .wrap_err_with(|| format!("canonicalize clone dir for {spec}{chain}"))?;
                let canonical_pkg = pkg_root
                    .canonicalize()
                    .into_diagnostic()
                    .wrap_err_with(|| format!("canonicalize subpath for {spec}{chain}"))?;
                if !canonical_pkg.starts_with(&canonical_clone) {
                    return Err(miette!(
                        "git dep {spec}: subpath {} escapes clone root {}{chain}",
                        canonical_pkg.display(),
                        canonical_clone.display()
                    ));
                }
            }

            let manifest = aube_manifest::PackageJson::from_path(&pkg_root.join("package.json"));
            let build = match &manifest {
                Ok(manifest)
                    if !scripts.ignored()
                        && checkout_needs_build(manifest, |p| pkg_root.join(p).exists()) =>
                {
                    checkout_build_allowed(
                        inherited_build_policy.as_deref(),
                        local,
                        pkg_name,
                        manifest,
                    )?
                }
                _ => false,
            };
            if build {
                let index = prepare_git_checkout(
                    store,
                    &pkg_root,
                    &spec,
                    OuterInstall {
                        scripts,
                        network_mode: client.network_mode(),
                        git_prepare_depth,
                        build_policy: inherited_build_policy,
                    },
                    &chain,
                )
                .await?;
                return Ok(Some(index));
            }

            let index = import_package_directory(store, &pkg_root, deploy_all_files)
                .await
                .map_err(|e| miette!("failed to import {spec}: {e}{chain}"))?;
            Ok(Some(index))
        }
        LocalSource::RemoteTarball(t) => {
            // Remote tarball URL: cached in the store index under
            // `(name, version, integrity)`, the key a registry package
            // uses, so a warm install links it without the network and
            // `--offline` works. The integrity is part of the key, so a
            // registry package with the same name and version but other
            // bytes never answers for it. No integrity, no cache: every
            // install downloads and imports the bytes as before. Only a
            // commit's archive, which pnpm 10 records without one, is
            // found by its commit then.
            let git = local
                .git_prepared_source()
                .map(std::borrow::Cow::into_owned);
            let mut integrity = match &git {
                Some(g) if t.integrity.is_empty() => {
                    aube_store::cached_checkout(&g.url, &g.resolved, None)
                        .and_then(|cached| cached.integrity)
                }
                _ => (!t.integrity.is_empty()).then(|| t.integrity.clone()),
            };
            let cached = integrity
                .as_deref()
                .and_then(|i| super::warm_load_index(store, pkg_name, pkg_version, Some(i)));
            // The files may be there without the index: an install from npm's or
            // Bun's lockfile, which names the repository, leaves a checkout only.
            let checkout = git.as_ref().filter(|_| cached.is_none()).and_then(|g| {
                aube_store::cached_checkout(&g.url, &g.resolved, integrity.as_deref())
            });
            let (index, archive) = match (cached, checkout) {
                (Some(index), _) => {
                    let archive = integrity
                        .as_deref()
                        .filter(|_| git.is_some())
                        .and_then(|i| store.load_checkout_archive(pkg_name, pkg_version, i));
                    (index, archive.map(bytes::Bytes::from))
                }
                (None, Some(checkout)) => {
                    let index = store.import_directory(&checkout.dir).map_err(|e| {
                        miette!("failed to import {}: {e}{chain}", local.specifier())
                    })?;
                    (index, None)
                }
                (None, None) => {
                    let bytes = fetch_remote_tarball(client, t, local, pkg_name, &chain).await?;
                    let index = store.import_tarball(&bytes).map_err(|e| {
                        miette!("failed to import {}: {e}{chain}", local.specifier())
                    })?;
                    if git.is_some() && t.integrity.is_empty() {
                        integrity = Some(aube_store::sha512_integrity(&bytes));
                    }
                    // Bun's lockfile holds the URL in the version's place.
                    let own_version = index_manifest(&index).and_then(|manifest| manifest.version);
                    let version = match own_version.as_deref() {
                        Some(own) if pkg_version == t.url => own,
                        _ => pkg_version,
                    };
                    // One that nothing is kept of is fetched every time, which says nothing.
                    if integrity.is_some() {
                        copies.replace();
                    }
                    let saved = match integrity.as_deref() {
                        Some(i) if git.is_some() => {
                            store.save_checkout_index(pkg_name, version, i, &index, &bytes)
                        }
                        Some(i) => store.save_index(pkg_name, version, Some(i), &index),
                        None => Ok(()),
                    };
                    if let Err(e) = saved {
                        tracing::debug!("failed to cache index for {pkg_name}@{pkg_version}: {e}");
                    }
                    (index, Some(bytes))
                }
            };

            // A hosted git dep pinned to a commit is recorded as its
            // codeload archive (`hosted_git_local_source` in the
            // resolver), so it arrives here rather than in the `Git`
            // arm. It is still a source checkout: it gets the same
            // build under the same gate, and unbuilt it installs the
            // files `pack` would publish, as the `Git` arm and pnpm's
            // git-hosted tarball fetcher do. The cached index stays the
            // raw archive, which a later build needs.
            let Some(g) = git else {
                return Ok(Some(index));
            };
            let manifest = if scripts.ignored() {
                None
            } else {
                index_manifest(&index)
            };
            let build = match &manifest {
                Some(manifest)
                    if checkout_needs_build(manifest, |p| archive_has_path(&index, p)) =>
                {
                    checkout_build_allowed(
                        inherited_build_policy.as_deref(),
                        local,
                        pkg_name,
                        manifest,
                    )?
                }
                _ => false,
            };
            let spec = format!("{}#{}", g.url, g.resolved);
            let checkout = codeload_checkout(
                client, t, local, &g, integrity, archive, &index, &spec, pkg_name, &chain,
            )
            .await?;
            if !build {
                let index =
                    import_package_directory(store, checkout.path(), deploy_all_files).await;
                if let CodeloadCheckout::Scratch(scratch) = checkout {
                    scratch.remove().await;
                }
                let index = index
                    .map_err(|e| miette!("failed to import {}: {e}{chain}", local.specifier()))?;
                return Ok(Some(index));
            }
            let scratch = match checkout {
                CodeloadCheckout::Cached(dir) => scratch_copy_off_worker(dir, spec.clone()).await?,
                CodeloadCheckout::Scratch(scratch) => scratch,
            };
            let index = build_git_scratch(
                store,
                scratch,
                &spec,
                OuterInstall {
                    scripts,
                    network_mode: source_client(client, local, &chain)?.network_mode(),
                    git_prepare_depth,
                    build_policy: inherited_build_policy,
                },
                &chain,
            )
            .await?;
            Ok(Some(index))
        }
    }
}

/// The client that downloads `local` and says whether it may.
fn source_client<'a>(
    client: Option<&'a std::sync::Arc<aube_registry::client::RegistryClient>>,
    local: &aube_lockfile::LocalSource,
    chain: &str,
) -> miette::Result<&'a std::sync::Arc<aube_registry::client::RegistryClient>> {
    client.ok_or_else(|| {
        miette!(
            "internal: import_local_source called without a registry client for {}{chain}",
            local.specifier()
        )
    })
}

/// Download a remote tarball and check it against the lockfile's
/// integrity, warning when the entry has none.
async fn fetch_remote_tarball(
    client: Option<&std::sync::Arc<aube_registry::client::RegistryClient>>,
    t: &aube_lockfile::RemoteTarballSource,
    local: &aube_lockfile::LocalSource,
    pkg_name: &str,
    chain: &str,
) -> miette::Result<bytes::Bytes> {
    let client = source_client(client, local, chain)?;
    let bytes = client.fetch_tarball_bytes(&t.url).await.map_err(|e| {
        let url = aube_util::url::redact_url(&t.url);
        let message = format!("failed to fetch {url}: {e}{chain}");
        match &e {
            aube_registry::Error::Http(http)
                if t.as_hosted_git_source().is_some()
                    && http.status().is_some_and(|status| status == 404) =>
            {
                miette!(
                    code = aube_codes::errors::ERR_AUBE_GIT_ERROR,
                    help = lost_commit_help(pkg_name),
                    "{message}"
                )
            }
            aube_registry::Error::Offline(_) => {
                fetch_failure(&e, format!("failed to fetch {pkg_name}: {e}{chain}"))
            }
            _ => fetch_failure(&e, message),
        }
    })?;
    if t.integrity.is_empty() {
        tracing::warn!(
            code = aube_codes::warnings::WARN_AUBE_MISSING_INTEGRITY,
            url = %aube_util::url::redact_url(&t.url),
            "remote tarball lockfile entry has no integrity field; importing fetched bytes without verification (run `{} --no-frozen-lockfile` to refresh the lockfile)",
            aube_util::cmd("install"),
        );
    } else {
        aube_store::verify_integrity(&bytes, &t.integrity)
            .map_err(|e| miette!("{}: {e}{chain}", aube_util::url::redact_url(&t.url)))?;
    }
    Ok(bytes)
}

fn index_manifest(index: &aube_store::PackageIndex) -> Option<aube_manifest::PackageJson> {
    index
        .get("package.json")
        .and_then(|stored| aube_manifest::PackageJson::from_path(&stored.store_path).ok())
}

/// Build a git dep's source checkout and import what it would publish.
///
/// A TypeScript repo installed from git has devDependencies plus a
/// `prepare` that compiles `src/` into `dist/`, and consumers expect
/// the built output (npm and pnpm both build it). A nested install
/// inside the checkout links its deps and runs its own root lifecycle,
/// `prepare` included; then `pack`'s file selection snapshots exactly
/// what would be published (honors `files` and `.npmignore`, skips
/// `node_modules`). Callers gate this as pnpm does: with
/// `--ignore-scripts`, or a build the allowlist denies, they import the
/// checkout as-is, and one it does not mention fails the install
/// (`checkout_build_allowed`).
///
/// The build runs on a private copy, never on `checkout` itself, which
/// is the shared `(url, commit)` git or codeload cache. Building in
/// place would leave `node_modules/`, a lockfile and `dist/` behind, so
/// a later `--ignore-scripts` install, which imports the cache
/// directory directly, would silently pick up those build artifacts.
/// The copy also keeps concurrent installs of the same dep from
/// clobbering each other's build, and `ScratchDir` removes it on drop,
/// error path included.
async fn prepare_git_checkout(
    store: &std::sync::Arc<aube_store::Store>,
    checkout: &std::path::Path,
    spec: &str,
    outer: OuterInstall,
    chain: &str,
) -> miette::Result<aube_store::PackageIndex> {
    let scratch = scratch_copy_off_worker(checkout.to_path_buf(), spec.to_string()).await?;
    build_git_scratch(store, scratch, spec, outer, chain).await
}

/// A hosted git dep's codeload archive on disk: the shared extracted
/// checkout, which nothing may write to, or a private scratch tree.
enum CodeloadCheckout {
    Cached(std::path::PathBuf),
    Scratch(ScratchDir),
}

impl CodeloadCheckout {
    fn path(&self) -> &std::path::Path {
        match self {
            CodeloadCheckout::Cached(dir) => dir,
            CodeloadCheckout::Scratch(scratch) => scratch.path(),
        }
    }
}

/// The archive's files on disk: the extracted checkout if it is still
/// cached, else `archive` extracted into that cache, where it was just
/// downloaded or the store kept it for its links, else the store's copy of
/// the files, so a restored store alone still installs offline, else a
/// fresh download.
#[allow(clippy::too_many_arguments)]
async fn codeload_checkout(
    client: Option<&std::sync::Arc<aube_registry::client::RegistryClient>>,
    t: &aube_lockfile::RemoteTarballSource,
    local: &aube_lockfile::LocalSource,
    g: &aube_lockfile::GitSource,
    integrity: Option<String>,
    archive: Option<bytes::Bytes>,
    index: &aube_store::PackageIndex,
    spec: &str,
    pkg_name: &str,
    chain: &str,
) -> miette::Result<CodeloadCheckout> {
    if let Some(cached) = aube_store::cached_checkout(&g.url, &g.resolved, integrity.as_deref()) {
        return Ok(CodeloadCheckout::Cached(cached.dir));
    }
    let bytes = match archive {
        Some(bytes) => bytes,
        None => match scratch_from_index_off_worker(index.clone(), spec.to_string()).await {
            Ok(scratch) => return Ok(CodeloadCheckout::Scratch(scratch)),
            // A store missing some of the archive's files is a miss, not
            // a failure: download it as before.
            Err(e) => {
                tracing::debug!("{spec}: store copy incomplete, downloading: {e}");
                fetch_remote_tarball(client, t, local, pkg_name, chain).await?
            }
        },
    };
    let (url, resolved) = (g.url.clone(), g.resolved.clone());
    let (dir, _) = tokio::task::spawn_blocking(move || {
        aube_store::extract_codeload_tarball(&bytes, &url, &resolved, integrity.as_deref())
    })
    .await
    .map_err(|e| miette!("codeload extract task panicked: {e}"))?
    .map_err(|e| miette!("git dep {spec}: extract codeload archive: {e}{chain}"))?;
    Ok(CodeloadCheckout::Cached(dir))
}

async fn build_git_scratch(
    store: &std::sync::Arc<aube_store::Store>,
    scratch: ScratchDir,
    spec: &str,
    outer: OuterInstall,
    chain: &str,
) -> miette::Result<aube_store::PackageIndex> {
    let tarball = run_git_dep_prepare(scratch.path(), spec, outer).await?;
    // Importing the tarball and removing the scratch tree are std I/O over the
    // whole checkout, so they run on a blocking thread.
    let (store, spec, chain) = (store.clone(), spec.to_string(), chain.to_string());
    tokio::task::spawn_blocking(move || {
        let _scratch = scratch;
        std::fs::read(&tarball)
            .map_err(|e| aube_store::Error::Io(tarball.to_path_buf(), e))
            .and_then(|tarball| store.import_tarball(&tarball))
            .map_err(|e| miette!("failed to import prepared {spec}: {e}{chain}"))
    })
    .await
    .map_err(|e| miette!("git dep import task panicked: {e}"))?
}

/// The warm-classifier index read key for `pkg`: its lockfile SRI when
/// present, else this project's computed-sha512 binding for the
/// coordinate (a no-integrity package). `None` means a no-integrity
/// package with no binding yet — the caller must re-fetch rather than
/// fall back to the content-free `None` selector.
fn warm_read_key<'a>(
    pkg: &'a aube_lockfile::LockedPackage,
    no_integrity_index: &'a BTreeMap<String, String>,
) -> Option<&'a str> {
    pkg.integrity.as_deref().or_else(|| {
        no_integrity_index
            .get(&pkg.registry_key())
            .map(String::as_str)
    })
}

/// Fetch tarballs for resolved packages, checking the index cache first.
/// Used by the lockfile path where all packages are known upfront.
/// Exposed to sibling commands so `aube fetch` can reuse the same
/// parallel-download + integrity-check + index-cache pipeline.
pub(in crate::commands) async fn fetch_packages(
    packages: &BTreeMap<String, aube_lockfile::LockedPackage>,
    store: &std::sync::Arc<aube_store::Store>,
    client: std::sync::Arc<aube_registry::client::RegistryClient>,
    progress: Option<&InstallProgress>,
    scripts: LifecycleScripts,
    git_prepare_depth: u32,
    git_shallow_hosts: Vec<String>,
) -> miette::Result<(BTreeMap<String, aube_store::PackageIndex>, usize, usize)> {
    // Eager-client caller (`aube fetch`): the command only exists to
    // download tarballs, so there's no point deferring construction.
    // No already-linked shortcut because `aube fetch`'s entire job is
    // to verify/populate the global store — it must not be
    // short-circuited by a stale `node_modules/.aube/<dep>` from a
    // prior install, which could leave the store empty on a setup
    // that wipes the global aube store but not `node_modules/` (e.g.
    // Docker layer caching, where the store lives in one cached
    // layer and `node_modules` in another).
    let cwd = crate::dirs::project_root_or_cwd()?;
    // `aube fetch` is a thin wrapper whose only job is populating
    // the store, so resolve `networkConcurrency` and
    // `verifyStoreIntegrity` from the project context here and hand
    // them down. Doing the resolve in the wrapper (instead of in
    // `aube fetch`'s own entry point) keeps the two call paths
    // honest: the lockfile install path and the standalone fetch
    // path share the same hardcoded fallback behavior when no
    // setting is configured.
    let files = crate::commands::FileSources::load(&cwd);
    let raw_workspace = crate::commands::workspace_yaml_settings(&cwd);
    let env = aube_settings::values::process_env();
    let ctx = files.ctx(&raw_workspace, env, &[]);
    let network_concurrency = resolve_network_concurrency(&ctx);
    let verify_integrity = resolve_verify_store_integrity(&ctx);
    let strict_integrity = resolve_strict_store_integrity(&ctx);
    let strict_pkg_content_check = resolve_strict_store_pkg_content_check(&ctx);
    let virtual_store_dir_max_length = resolve_virtual_store_dir_max_length(&ctx);
    let aube_dir = resolve_virtual_store_dir(&ctx, &cwd);
    let deploy_all_files = aube_settings::resolved::deploy_all_files(&ctx);
    let (indices, cached, fetched, _) = fetch_packages_with_root(
        packages,
        store,
        || client,
        progress,
        &cwd,
        &aube_dir,
        &packument_cache_dir(),
        /*materialize_tx=*/ None,
        /*already_linked_shortcut=*/ None,
        /*force_index_dep_paths=*/ &std::collections::BTreeSet::new(),
        virtual_store_dir_max_length,
        scripts,
        network_concurrency,
        verify_integrity,
        strict_integrity,
        strict_pkg_content_check,
        git_prepare_depth,
        None,
        git_shallow_hosts,
        deploy_all_files,
        &mut UnfetchedArchives::default(),
    )
    .await?;
    Ok((indices, cached, fetched))
}

// `network_concurrency`: override for the tarball-fetch semaphore.
//   `None` uses the built-in default (128). Surfaced so the
//   `networkConcurrency` setting, resolved once at the install-run
//   entry point, can cap parallel downloads.
// `verify_integrity`: whether to verify each tarball's SHA-512 against
//   its lockfile integrity before importing into the store. `false`
//   skips the check entirely; corresponds to `verifyStoreIntegrity=false`.
// `strict_pkg_content_check`: whether to validate that the imported
//   tarball's `package.json` advertises the same (name, version) the
//   resolver requested. `true` (pnpm default) rejects mismatches before
//   linking; corresponds to `strictStorePkgContentCheck=true`.
#[allow(clippy::too_many_arguments)]
pub(super) async fn fetch_packages_with_root<F>(
    packages: &BTreeMap<String, aube_lockfile::LockedPackage>,
    store: &std::sync::Arc<aube_store::Store>,
    client: F,
    progress: Option<&InstallProgress>,
    project_root: &std::path::Path,
    aube_dir: &std::path::Path,
    packument_cache_dir: &std::path::Path,
    // Some streams every successful (dep_path, index) so a concurrent
    // GVS-prewarm materializer can start reflinks before the full
    // batch finishes. None keeps batch-then-return for `aube fetch`.
    // Sender drops on function exit so consumer sees channel close.
    materialize_tx: Option<tokio::sync::mpsc::Sender<(String, aube_store::PackageIndex)>>,
    // The virtual-store layout the linker will produce, when the
    // already-linked shortcut is in play. `Some` lets a package whose
    // `.aube/<dep>` entry already matches what the linker expects skip
    // the store index entirely; `None` disables the shortcut, so every
    // package classifies as `Cached` or `NeedsFetch` through
    // `store.load_index_verified` regardless of what is on disk.
    //
    // Callers pass `None` when either:
    //
    //   - the shortcut has not been turned on for that install shape
    //     yet. Workspaces are the live case: `link_workspace`'s step 1b
    //     mirrors `link_all`'s state machine exactly, so the
    //     classification below is as sound there as it is here, but
    //     switching monorepos over is a perf change that wants its own
    //     measurement rather than a ride on a correctness fix; or
    //   - the caller needs the verified index load to actually run as
    //     its store verification step (`aube fetch`, which treats the
    //     act of walking the store-file existence check as the
    //     operation's primary side effect).
    already_linked_shortcut: Option<&super::materialize::VirtualStorePlan>,
    // Packages selected for project-local compatibility materialization
    // need an index even when their prior GVS entry still exists.
    force_index_dep_paths: &std::collections::BTreeSet<String>,
    virtual_store_dir_max_length: usize,
    scripts: LifecycleScripts,
    network_concurrency: Option<usize>,
    verify_integrity: bool,
    strict_integrity: bool,
    strict_pkg_content_check: bool,
    git_prepare_depth: u32,
    inherited_build_policy: Option<std::sync::Arc<aube_scripts::BuildPolicy>>,
    git_shallow_hosts: Vec<String>,
    deploy_all_files: bool,
    unfetched: &mut UnfetchedArchives,
) -> miette::Result<(
    BTreeMap<String, aube_store::PackageIndex>,
    usize,
    usize,
    BTreeMap<String, String>,
)>
where
    F: FnOnce() -> std::sync::Arc<aube_registry::client::RegistryClient>,
{
    let packument_cache_dir = packument_cache_dir.to_path_buf();
    // No-op fast path: for every package whose per-project
    // `node_modules/.aube/<dep_path>` entry is already the one the
    // linker will accept, skip the package-index load entirely. The
    // linker's only consumer of a `PackageIndex` is
    // `materialize_into` — if the package is already materialized
    // (either as a real directory here in per-project mode, or as a
    // symlink into the global virtual store that itself exists),
    // there's nothing to materialize and the 13–15 KB JSON on disk at
    // `<store>/v1/index/<name>@<ver>.json` would be read for
    // nothing. A fresh no-op install against the 1.4k-package medium
    // fixture drops from ~38 ms of parallel index reads to a handful
    // of `stat(2)`s.
    //
    // "The one the linker will accept" is what
    // `VirtualStorePlan::entry_is_current` decides, and it is stricter
    // than mere resolvability. Under the global virtual store the
    // local `.aube/<dep_path>` name is keyed by dep_path alone while
    // the shared subdir folds in graph hashes (`aube_dir_entry_name`
    // vs `virtual_store_subdir`), so a build-state change moves the
    // expected target while the entry keeps resolving to the old one.
    // A shortcut keyed on resolvability alone would classify that
    // package `AlreadyLinked`; `classify_entry_state` would then report
    // `Stale`, the linker would need an index it was never handed, and
    // its fallback is the *unverified* `store.load_index` — which
    // happily returns a stale index whose CAS shards are gone, failing
    // the link instead of re-fetching. Comparing against the expected
    // subdir keeps that case self-healing: it misses the shortcut,
    // takes the verified index load below, and a stale index drops to
    // `NeedsFetch` so the tarball is re-downloaded while the network is
    // still available. The linker has no such option — only fetch can
    // re-download, which is why the check belongs here.
    //
    // The linker re-derives the entry name through
    // `aube_dir_entry_name(dep_path)`, which is just
    // `dep_path_to_filename(dep_path, max_length)` — we take the max
    // length as a parameter (instead of reaching for
    // `DEFAULT_VIRTUAL_STORE_DIR_MAX_LENGTH`) so the fast path checks
    // the exact same filename the linker will write. The install
    // driver (and the `aube fetch` wrapper) both resolve this through
    // `super::resolve_virtual_store_dir_max_length(&ctx)` so user
    // overrides of `virtualStoreDirMaxLength` flow to both sites and
    // we can't produce "the fast path saw `.aube/<X>` but the linker
    // expected `.aube/<Y>`" bugs on dep_paths long enough to trigger
    // the truncate-and-hash fallback inside `dep_path_to_filename`.
    // `aube_dir` is threaded in from
    // `commands::resolve_virtual_store_dir` so custom `virtualStoreDir`
    // values land on the same path the linker will write to.

    enum CheckResult {
        /// Already linked into `node_modules/.aube/<dep_path>`. The
        /// linker won't need the package index for this dep at all.
        AlreadyLinked,
        /// Store has the index; linker will reuse it to (re)create any
        /// missing symlinks.
        Cached(aube_store::PackageIndex),
        /// Missing from the store — falls through to the tarball fetch.
        NeedsFetch,
    }

    // URL-keyed content-address bindings for no-integrity packages,
    // projected to the `name@version` lookup the warm classifier uses
    // (see `state::read_no_integrity_index_for`). The read keys each
    // no-integrity coordinate by the sha512 bound for the registry URL it
    // resolves to, never a content-free shared-store selector.
    let no_integrity_index =
        crate::state::read_no_integrity_index_for(project_root, packages.values());

    // Verify each distinct store entry once, before the per-dep_path
    // check. Peer placements re-enter the same (registry name, version,
    // read key) once per dep_path, and every verified load stats one
    // file per index entry (or the first file under fast-trust);
    // grouping the loads means the verification runs a single time no
    // matter how many placements share the package. Packages that will
    // take the already-linked shortcut never needed a load, so they
    // are excluded here to keep the shortcut's zero-read behavior. The
    // shortcut test is a `read_link` + `exists` per package, so it stays
    // on rayon like the per-dep_path check it was hoisted out of.
    let packages_refs: Vec<(&String, &aube_lockfile::LockedPackage)> = packages.iter().collect();
    let needs_check: Vec<bool> = packages_refs
        .par_iter()
        .map(|&(dep_path, pkg)| {
            if pkg.local_source.is_some() {
                return false;
            }
            match already_linked_shortcut {
                _ if store.is_suspect(pkg.registry_name()) => true,
                // `force_index_dep_paths` is the project-local closure the
                // linker materializes as real directories rather than
                // shared-store symlinks, so its freshness test is a
                // different one; those always take the verified path.
                Some(plan) if !force_index_dep_paths.contains(dep_path) => {
                    let entry_name = dep_path_to_filename(dep_path, virtual_store_dir_max_length);
                    let entry = aube_dir.join(&entry_name);
                    !plan.entry_is_current(&entry, dep_path, virtual_store_dir_max_length)
                }
                _ => true,
            }
        })
        .collect();
    let mut store_keys: Vec<(&str, &str, Option<&str>)> = Vec::new();
    let mut seen_keys: std::collections::HashSet<(&str, &str, Option<&str>)> =
        std::collections::HashSet::new();
    for (&(_, pkg), &needs) in packages_refs.iter().zip(&needs_check) {
        if !needs {
            continue;
        }
        let read_key = warm_read_key(pkg, &no_integrity_index);
        // `None` must re-fetch (see `warm_read_key`), never a load.
        if read_key.is_none() {
            continue;
        }
        let key = (pkg.registry_name(), pkg.version.as_str(), read_key);
        if seen_keys.insert(key) {
            store_keys.push(key);
        }
    }
    let verified: HashMap<(&str, &str, Option<&str>), Option<aube_store::PackageIndex>> =
        store_keys
            .par_iter()
            .map(|key| (*key, super::warm_load_index(store, key.0, key.1, key.2)))
            .collect();

    // Parallel index check (rayon)
    let check_results: Vec<_> = packages_refs
        .par_iter()
        .enumerate()
        .filter(|(_, (_, pkg))| pkg.local_source.is_none())
        .map(|(i, (dep_path, pkg))| {
            if !needs_check[i] {
                return (dep_path.to_string(), pkg, CheckResult::AlreadyLinked);
            }
            // Keyed by registry name so two npm-aliases of the same
            // real package share one store index entry instead of
            // wastefully double-fetching under the alias. Integrity
            // is part of the cache key so a different tarball served
            // under the same (name, version) — e.g. a github codeload
            // archive vs. the npm-published bytes — can't return the
            // wrong file list.
            //
            // Stat depth follows the warm-store-verify seam. By default
            // (upstream) this is a full per-file verify: the index cache
            // and the CAS shards live in separate paths until the
            // v1/index/ migration completes on disk, and external systems
            // can drift them apart even after (Docker BuildKit cache
            // mounts that only cover one path, foreign sync tools, partial
            // wipes mid-install). Under an embedder that opted into
            // fast-trust via `warm_store_verify = false` on the embedder profile, only the
            // first file per package is stat'd — enough to catch the
            // common wiped-CAS-shard crash residue. Either way a stale
            // index drops here and falls through to `NeedsFetch`, which
            // re-fetches the tarball cleanly — the alternative is the
            // materializer dying mid-link with
            // `ERR_AUBE_MISSING_STORE_FILE`, forcing a whole-install
            // retry. Independent of import-time SRI / `verifyStoreIntegrity`,
            // which is enforced on fetch regardless of this flag.
            // Content-address the lookup: a no-integrity package keys by
            // the sha512 this project bound for the coordinate, not the
            // bare `None` selector. No binding yet (first install, or a
            // store predating this index) → re-fetch rather than read the
            // content-free selector that, in a shared store, could return
            // a different project's bytes for the same name@version.
            // The grouped verification above keeps the staleness window
            // the same size as a single pass: every dep_path of one
            // store entry now sees the same verified snapshot.
            let read_key = warm_read_key(pkg, &no_integrity_index);
            let key = (pkg.registry_name(), pkg.version.as_str(), read_key);
            match verified.get(&key).cloned().flatten() {
                Some(index) => (dep_path.to_string(), pkg, CheckResult::Cached(index)),
                None => (dep_path.to_string(), pkg, CheckResult::NeedsFetch),
            }
        })
        .collect();

    let mut indices: BTreeMap<String, aube_store::PackageIndex> = BTreeMap::new();

    // `import_local_source` downloads remote tarballs and git deps with
    // a registry client, which also says whether it may. Build it
    // eagerly when any package has such a source so the local-import
    // loop can share a single reqwest client with the fetch branch
    // below. Projects without one still get the lazy construction path
    // in the `to_fetch` branch.
    let has_remote_source = packages.values().any(|p| {
        matches!(
            p.local_source,
            Some(aube_lockfile::LocalSource::RemoteTarball(_) | aube_lockfile::LocalSource::Git(_))
        )
    });
    let mut client_slot: Option<std::sync::Arc<aube_registry::client::RegistryClient>> = None;
    let mut client_builder = Some(client);
    if has_remote_source {
        client_slot = Some((client_builder.take().unwrap())());
    }

    // Local (`file:` / `link:`) packages: import directories or
    // tarballs straight into the store so the linker has a
    // PackageIndex to walk. Link-only deps don't get an index.
    for (dep_path, pkg) in packages {
        let Some(ref local) = pkg.local_source else {
            continue;
        };
        // Credit every local dep against the overall progress total —
        // the total was seeded with `graph.packages.len()`, which
        // includes `link:` packages even though they have no
        // store-backed index. Skipping the `inc` for `None` would
        // stall the bar below 100% for any project with a link dep.
        if let Some(index) = import_local_source(
            store,
            project_root,
            local,
            client_slot.as_ref(),
            scripts,
            git_prepare_depth,
            inherited_build_policy.clone(),
            &git_shallow_hosts,
            deploy_all_files,
            &pkg.name,
            &pkg.version,
            pkg.bun_archive_integrity(),
        )
        .await?
        {
            indices.insert(dep_path.clone(), index);
        }
        if let Some(p) = progress {
            p.inc_reused(1);
        }
    }

    // Cap by check_results upper bound. Worst case fits in one alloc.
    let mut to_fetch = Vec::with_capacity(check_results.len());
    let mut cached_count = 0usize;

    for (dep_path, pkg, result) in check_results {
        match result {
            CheckResult::AlreadyLinked => {
                // No `indices` entry: the linker takes the
                // already-materialized fast path and never touches the
                // index map for this dep_path.
                cached_count += 1;
            }
            CheckResult::Cached(index) => {
                // Don't stream Cached items through the materializer.
                // The link phase fast-paths them via pkg_nm_dir.exists()
                // anyway, so the per-pkg spawn pair was pure overhead
                // on warm-cache installs (1400-pkg fixture saw +66%
                // wall time before the skip).
                indices.insert(dep_path, index);
                cached_count += 1;
            }
            CheckResult::NeedsFetch => {
                // `registry_name` is the real package name on the
                // registry — equal to `name` for the common case, and
                // the aliased-real-name for npm-alias entries. The
                // tarball URL override is only present for aliased
                // entries where `client.tarball_url(&package, ...)` would
                // 404 the alias-qualified name; the lockfile reader
                // populated it from `resolved:` at parse time.
                to_fetch.push((
                    dep_path,
                    pkg.name.clone(),
                    pkg.registry_name().to_string(),
                    pkg.version.clone(),
                    pkg.tarball_url.clone(),
                    pkg.yarn_archive_url.is_some(),
                    pkg.integrity.clone(),
                ));
            }
        }
    }

    // Credit cached packages against the overall counter immediately — only
    // the to_fetch set produces visible child rows.
    if let Some(p) = progress {
        p.inc_reused(cached_count);
    }
    let mut computed_integrities: BTreeMap<String, String> = BTreeMap::new();

    // Critical-path fetch order: float likely-native-build packages
    // (sharp, esbuild, @swc/*, sqlite3, lmdb, bcrypt, etc) to the
    // front of the queue. These packages run prebuild/node-gyp at
    // install time, and starting their fetch first lets the build
    // step pipeline with subsequent fetches instead of blocking on
    // the tail. `sort_by_key` is stable so non-native packages keep
    // their lockfile-discovery order; only the natives jump ahead.
    // `AUBE_DISABLE_CRITICAL_PATH=1` reverts to the previous order
    // for byte-identity comparison runs.
    if aube_util::env::embedder_env("DISABLE_CRITICAL_PATH").is_none() {
        to_fetch.sort_by_key(|(_, _, registry_name, ..)| !is_likely_native_build(registry_name));
    }
    let mut fetch_count = to_fetch.len();

    let mut lockfile_persist_handle: Option<(
        std::sync::Arc<aube_util::adaptive::PersistentState>,
        std::sync::Arc<aube_util::adaptive::AdaptiveLimit>,
    )> = None;

    if !to_fetch.is_empty() {
        // Only build the reqwest+TLS client now that we know we
        // actually need to fetch tarballs. On a warm no-op install
        // everything classifies as `AlreadyLinked` / `Cached` and this
        // closure is never called — the previous eager construction
        // cost ~22 ms on Linux just to create a client that never
        // sent a single request.
        let client = match client_slot.take() {
            Some(c) => c,
            None => (client_builder.take().unwrap())(),
        };
        /*
         * Adaptive concurrency on the lockfile driven fetch path
         * (frozen / fetch / ci / matched lockfile). Same gradient
         * controller as the streaming resolver fetch path.
         * `networkConcurrency` setting acts as the seed when set.
         * Cross run persisted under `tarball:default` so this path
         * shares its converged operating point with the streaming
         * tarball path.
         */
        let sem_seed = network_concurrency.unwrap_or_else(default_lockfile_network_concurrency);
        let lockfile_persistent = aube_util::adaptive::global_persistent_state();
        let semaphore = match lockfile_persistent.as_ref() {
            Some(state) => aube_util::adaptive::AdaptiveLimit::from_persistent(
                state,
                "tarball:default",
                sem_seed.clamp(64, 128),
                4,
                256,
            ),
            None => aube_util::adaptive::AdaptiveLimit::new(sem_seed.clamp(64, 128), 4, 256),
        };
        if let Some(state) = lockfile_persistent.clone() {
            lockfile_persist_handle = Some((state, std::sync::Arc::clone(&semaphore)));
        }
        // Hoist env-driven flags out of the per-tarball closure so
        // the libc lock fires once instead of N times on a 1000-pkg
        // install.
        let streaming_sha512_enabled =
            aube_util::env::embedder_env("DISABLE_STREAMING_SHA512").is_none();
        let tarball_stream_enabled =
            aube_util::env::embedder_env("DISABLE_TARBALL_STREAM").is_none();
        // JoinSet so a first-error path aborts the sibling fetches
        // instead of detaching them into the background. Detached
        // tasks keep writing to the CAS after the install command
        // has already errored out.
        let mut handles: tokio::task::JoinSet<
            miette::Result<(String, aube_store::PackageIndex, Option<String>)>,
        > = tokio::task::JoinSet::new();
        let mut fetching: HashMap<tokio::task::Id, String> = HashMap::new();

        for (
            dep_path,
            display_name,
            registry_name,
            version,
            tarball_url_override,
            unusual_address,
            integrity,
        ) in to_fetch
        {
            let sem = semaphore.clone();
            let store = store.clone();
            let client = client.clone();
            let packument_cache_dir = packument_cache_dir.clone();
            let row = progress.map(|p| p.start_fetch(&display_name, &version));
            let bytes_progress = progress.cloned();
            let key = dep_path.clone();

            let task = handles.spawn(crate::dep_chain::scope_current(async move {
                let _row = row;
                let task_start = std::time::Instant::now();
                let permit = sem.acquire().await;
                let wait_time = task_start.elapsed();
                // Aliased entries (`"h3-v2": "npm:h3@..."`) carry the
                // resolved tarball URL verbatim from the lockfile so
                // we skip re-deriving it from `registry_name` — the
                // lockfile captured the exact URL at write time
                // against whatever registry was active then.
                let package = client
                    .package(&registry_name, registry_in_key(&display_name, &dep_path))?;
                let url = match &tarball_url_override {
                    Some(url) => client.locked_tarball_url(url).into_owned(),
                    None if unusual_address => {
                        registry_tarball_url(&client, &package, &version, &packument_cache_dir)
                            .await?
                    }
                    None => client.tarball_url(&package, &version),
                };
                if let Some(lockfile_url) = tarball_url_override.as_deref() {
                    // The recheck re-fetches the packument, which costs a request.
                    // Skip it when the locked host isn't the configured registry's,
                    // as for every package of a pnpm `namedRegistries` entry; the
                    // tarball is still fetched directly from the persisted URL with
                    // URL-keyed auth, and the SHA-512 integrity check validates
                    // the CONTENT, so dropping the URL-consistency recheck is safe.
                    //
                    // The same goes for an address that the configured registry
                    // took the place of: npm asks a mirror for it unchecked.
                    let host_matches = !client
                        .is_pinned_elsewhere(&registry_name, Some(lockfile_url))
                        && (url == lockfile_url || integrity.is_none());
                    // The reader takes the address of a package from a named registry out
                    // of its key, so there is nothing recorded to check.
                    let is_from_its_key = package.registry().is_some_and(|it| {
                        it.address_of(package.name(), &version) == lockfile_url
                    });
                    match locked_tarball_url_action(host_matches, integrity.is_some()) {
                        LockedTarballUrlAction::Verify if is_from_its_key => {}
                        LockedTarballUrlAction::Verify => {
                            verify_lockfile_tarball_url(
                                &client,
                                &package,
                                &version,
                                &url,
                                &packument_cache_dir,
                            )
                            .await?;
                        }
                        LockedTarballUrlAction::Skip => {}
                        LockedTarballUrlAction::Refuse => {
                            return Err(miette!(
                                code = aube_codes::errors::ERR_AUBE_TARBALL_URL_MISMATCH,
                                "{}@{}: lockfile pins tarball {} on a host that differs from its configured registry but records no integrity hash; refusing to fetch an unverifiable tarball (run `{} --no-frozen-lockfile` to refresh the lockfile)",
                                registry_name,
                                version,
                                aube_util::url::redact_url(lockfile_url),
                                aube_util::cmd("install"),
                            ));
                        }
                    }
                }

                let dl_start = std::time::Instant::now();

                // Stream when env enabled and SRI is SHA-512 (or
                // absent). Streaming verify can't re-hash with
                // another algo, so non-SHA-512 takes the buffered
                // path below.
                let stream_eligible = tarball_stream_enabled
                    && integrity
                        .as_deref()
                        .is_none_or(|s| s.starts_with("sha512-"));
                if stream_eligible {
                    let streamed = crate::commands::install::lifecycle::fetch_and_import_tarball_streaming(
                        &client,
                        &store,
                        &url,
                        &display_name,
                        &registry_name,
                        &version,
                        integrity.as_deref(),
                        crate::commands::install::lifecycle::IntegritySource::Lockfile,
                        verify_integrity,
                        strict_integrity,
                        strict_pkg_content_check,
                    )
                    .await;
                    match streamed {
                        Ok((index, bytes_len, computed_integrity)) => {
                            permit.record_success();
                            let dl_time = dl_start.elapsed();
                            if let Some(p) = bytes_progress.as_ref() {
                                p.inc_downloaded_bytes(bytes_len);
                            }
                            tracing::trace!(
                                "fetch (stream) {display_name}@{version}: wait={:.0?} total={:.0?} ({} bytes)",
                                wait_time,
                                dl_time,
                                bytes_len
                            );
                            return Ok::<_, miette::Report>((dep_path, index, computed_integrity));
                        }
                        // Falls through to the buffered fetch below, which
                        // downloads the whole body again and records the permit.
                        Err(e) if e.retry_buffered => {
                            tracing::warn!(
                                error = %e.report,
                                code = aube_codes::warnings::WARN_AUBE_HTTP_RETRY_TRANSPORT,
                                "retrying HTTP request after transport error",
                            );
                        }
                        Err(e) => {
                            if e.is_throttle {
                                permit.record_throttle();
                            } else {
                                permit.record_cancelled();
                            }
                            return Err(e.into());
                        }
                    }
                }

                // Buffered SHA-512 path. Streaming SHA-512 hashes
                // chunks during the read loop, so import_verified
                // skips its hash pass and compares directly.
                // AUBE_DISABLE_STREAMING_SHA512=1 reverts to the
                // buffered-then-hash path.
                let fetch_outcome = if streaming_sha512_enabled {
                    client
                        .fetch_tarball_bytes_streaming_sha512(&url)
                        .await
                        .map(|(b, d)| (b, Some(d)))
                        .map_err(|e| {
                            let throttled = e.is_throttle();
                            (
                                fetch_failure(
                                    &e,
                                    format!(
                                        "failed to fetch {display_name}@{version}: {e}{}",
                                        crate::dep_chain::format_chain_for(&display_name, &version)
                                    ),
                                ),
                                throttled,
                            )
                        })
                } else {
                    client.fetch_tarball_bytes(&url).await.map(|b| (b, None)).map_err(|e| {
                        let throttled = e.is_throttle();
                        (
                            fetch_failure(
                                &e,
                                format!(
                                    "failed to fetch {display_name}@{version}: {e}{}",
                                    crate::dep_chain::format_chain_for(&display_name, &version)
                                ),
                            ),
                            throttled,
                        )
                    })
                };
                let (bytes, streamed_digest) = match fetch_outcome {
                    Ok(v) => {
                        permit.record_success();
                        v
                    }
                    Err((report, throttled)) => {
                        if throttled {
                            permit.record_throttle();
                        } else {
                            permit.record_cancelled();
                        }
                        return Err(report);
                    }
                };
                let dl_time = dl_start.elapsed();

                if let Some(p) = bytes_progress.as_ref() {
                    p.inc_downloaded_bytes(bytes.len() as u64);
                }
                let computed_integrity = integrity
                    .is_none()
                    .then(|| match streamed_digest.as_ref() {
                        Some(digest) => aube_store::sha512_integrity_from_digest(digest),
                        None => aube_store::sha512_integrity(&bytes),
                    });

                // Keep the semaphore permit through import, not just
                // download. `import_tarball` fans out into gzip/tar
                // decode, SHA-512, CAS writes, and index writes; on
                // macOS/APFS, letting hundreds of completed downloads
                // pile into Tokio's large blocking pool turns the
                // cold-cache path into metadata contention. The
                // semaphore is therefore the install-wide "download +
                // import" pressure valve: enough concurrency to keep
                // the network busy, but not enough to swamp the
                // filesystem.
                //
                // Move CPU/blocking work (SHA-512 verify, tar extract,
                // file writes, index cache write) onto the blocking
                // thread pool so it doesn't starve the async runtime
                // workers used for concurrent network I/O.
                let bytes_len = bytes.len();
                let (index, import_time) = run_import_on_blocking(
                    store.clone(),
                    bytes,
                    streamed_digest,
                    display_name.clone(),
                    registry_name.clone(),
                    version.clone(),
                    integrity.clone(),
                    crate::commands::install::lifecycle::IntegritySource::Lockfile,
                    verify_integrity,
                    strict_integrity,
                    strict_pkg_content_check,
                )
                .await?;
                if let Some(integrity) = computed_integrity.as_deref()
                    && let Err(e) =
                        store.save_index(&registry_name, &version, Some(integrity), &index)
                {
                    tracing::warn!(
                        code = aube_codes::warnings::WARN_AUBE_CACHE_WRITE_FAILED,
                        "Failed to cache index for {display_name}@{version} with computed integrity: {e}"
                    );
                }

                tracing::trace!(
                    "fetch {display_name}@{version}: wait={:.0?} dl={:.0?} ({} bytes) import={:.0?}",
                    wait_time,
                    dl_time,
                    bytes_len,
                    import_time
                );

                Ok::<_, miette::Report>((dep_path, index, computed_integrity))
            }));
            fetching.insert(task.id(), key);
        }

        while let Some(joined) = handles.join_next_with_id().await {
            let (task, result) = joined.into_diagnostic()?;
            let (dep_path, index, computed_integrity) = match result {
                Ok(fetched) => fetched,
                Err(error) => {
                    unfetched.go_without(&fetching[&task], error)?;
                    fetch_count -= 1;
                    continue;
                }
            };
            if let Some(tx) = materialize_tx.as_ref() {
                // Time channel send so back-pressure events show up in
                // the trace. The materialize channel is bounded; if the
                // consumer falls behind, `send().await` blocks until a
                // permit frees, which is otherwise invisible in
                // `fetch.tarball` totals.
                let send_t0 = aube_util::diag::enabled().then(std::time::Instant::now);
                tx.send((dep_path.clone(), index.clone()))
                    .await
                    .map_err(|_| {
                        miette!("materializer task exited before fetch_packages finished")
                    })?;
                if let Some(t0) = send_t0 {
                    let elapsed = t0.elapsed();
                    if elapsed.as_millis() >= 1 {
                        aube_util::diag::event(
                            aube_util::diag::Category::Channel,
                            "materialize_send_wait",
                            elapsed,
                            None,
                        );
                    }
                }
            }
            if let Some(integrity) = computed_integrity {
                computed_integrities
                    .insert(strip_peer_context_suffix(&dep_path).to_owned(), integrity);
            }
            indices.insert(dep_path, index);
        }
    }

    // Without explicit drop, consumer's rx.recv() loop hangs.
    drop(materialize_tx);

    if let Some((state, sem)) = lockfile_persist_handle {
        sem.persist(&state, "tarball:default");
    }

    // Bind every no-integrity package we imported this run to the sha512
    // we computed, keyed in the GLOBAL store by the registry tarball URL it
    // resolves to (derived from this project's `.npmrc` registry config),
    // so the next frozen warm install — including one whose `node_modules`
    // was wiped, and any other project on the same registry — content-
    // addresses the store lookup instead of re-fetching, without ever
    // relying on a content-free shared-store selector. Keying by the
    // configured-registry URL is the #212/#220 closure: a different
    // registry yields a different key. Only no-integrity entries need it;
    // `computed_integrities` already holds exactly those (populated only
    // when the lockfile carried no SRI). The client closure may already be
    // consumed by the fetches above, so derive URLs from a fresh sync
    // client; this only runs when there are no-integrity packages to bind.
    if !computed_integrities.is_empty() {
        let url_client = crate::commands::make_client(project_root);
        let bindings: BTreeMap<String, String> = packages
            .iter()
            .filter(|(_, pkg)| pkg.integrity.is_none() && pkg.local_source.is_none())
            .filter_map(|(dep_path, pkg)| {
                let sri = computed_integrities.get(strip_peer_context_suffix(dep_path))?;
                let url = crate::state::no_integrity_binding_key(
                    &url_client,
                    &crate::commands::locked_package(&url_client, pkg).ok()?,
                    &pkg.version,
                    pkg.tarball_url.as_deref(),
                )?;
                Some((url, sri.clone()))
            })
            .collect();
        if let Err(e) = crate::state::write_no_integrity_bindings(
            &crate::state::no_integrity_dir(project_root),
            &bindings,
        ) {
            tracing::debug!("failed to persist no-integrity content-address index: {e}");
        }
    }

    // Packages the store already had count as well, so that a lockfile written from
    // the result doesn't depend on the store.
    for pkg in packages.values().filter(|pkg| pkg.integrity.is_none()) {
        if let Some(known) = warm_read_key(pkg, &no_integrity_index) {
            computed_integrities
                .entry(strip_peer_context_suffix(&pkg.dep_path).to_owned())
                .or_insert_with(|| known.to_owned());
        }
    }

    Ok((indices, cached_count, fetch_count, computed_integrities))
}

/// What the registry says about `package`, for the address of its locked `version`. Where the
/// request fails, nothing is known about that address, so the error is the request's own.
async fn locked_metadata(
    client: &aube_registry::client::RegistryClient,
    package: &RegistryPackage,
    version: &str,
    packument_cache_dir: &std::path::Path,
) -> miette::Result<aube_registry::Packument> {
    let packument = client.fetch_packument_cached(package, packument_cache_dir);
    packument.await.map_err(|e| {
        let name = package.name();
        let chain = crate::dep_chain::format_chain_for(name, version);
        fetch_failure(&e, format!("failed to fetch {name}@{version}: {e}{chain}"))
    })
}

/// Where the registry says that the archive of `package` at `version` is.
async fn registry_tarball_url(
    client: &aube_registry::client::RegistryClient,
    package: &RegistryPackage,
    version: &str,
    packument_cache_dir: &std::path::Path,
) -> miette::Result<String> {
    let packument = locked_metadata(client, package, version, packument_cache_dir).await?;
    let dist = packument
        .versions
        .get(version)
        .and_then(|it| it.dist.as_ref());
    Ok(dist.map_or_else(
        || client.tarball_url(package, version),
        |dist| client.locked_tarball_url(&dist.tarball).into_owned(),
    ))
}

async fn verify_lockfile_tarball_url(
    client: &aube_registry::client::RegistryClient,
    package: &RegistryPackage,
    version: &str,
    lockfile_url: &str,
    packument_cache_dir: &std::path::Path,
) -> miette::Result<()> {
    let registry_name = package.name();
    let packument = locked_metadata(client, package, version, packument_cache_dir).await?;
    let Some(meta) = packument.versions.get(version) else {
        let message = format!(
            "{registry_name}@{version}: registry metadata did not include this version while \
             lockfile pinned {}",
            aube_util::url::redact_url(lockfile_url)
        );
        let code = aube_codes::errors::ERR_AUBE_TARBALL_URL_MISMATCH;
        let why = format!("the registry has no version {version} of it any more");
        return Err(FetchFailure::report(
            miette::MietteDiagnostic::new(message).with_code(code),
            Unfetched::unpublished(why),
        ));
    };
    let Some(expected_url) = meta.dist.as_ref().map(|dist| dist.tarball.as_str()) else {
        return Err(miette!(
            code = aube_codes::errors::ERR_AUBE_TARBALL_URL_MISMATCH,
            "{}@{}: registry metadata did not include dist.tarball while lockfile pinned {}",
            registry_name,
            version,
            aube_util::url::redact_url(lockfile_url)
        ));
    };
    let expected_url = &client.locked_tarball_url(expected_url);
    if !lockfile_tarball_url_matches_metadata(lockfile_url, expected_url) {
        return Err(miette!(
            code = aube_codes::errors::ERR_AUBE_TARBALL_URL_MISMATCH,
            "{}@{}: lockfile tarball URL {} does not match registry metadata {}",
            registry_name,
            version,
            aube_util::url::redact_url(lockfile_url),
            aube_util::url::redact_url(expected_url)
        ));
    }
    Ok(())
}

/// What to do with a lockfile-pinned tarball URL before fetching it.
#[derive(Debug, PartialEq, Eq)]
enum LockedTarballUrlAction {
    /// Host matches the config-derived registry: re-verify the URL against
    /// that registry's metadata.
    Verify,
    /// Host differs but a content hash still guards the bytes: skip the URL
    /// recheck and fetch straight from the persisted URL (the frozen-install
    /// path for a pnpm `namedRegistries` package).
    Skip,
    /// Host differs AND no integrity hash: skipping the recheck would leave
    /// the bytes — and their lifecycle scripts — fully unverified. Refuse.
    Refuse,
}

/// Decide how to treat a lockfile-pinned tarball URL. The verify-SKIP that a
/// host mismatch enables is safe ONLY while the SHA-512 content hash still
/// guards the bytes; without integrity a host-mismatched entry would bypass
/// both the URL recheck and the content check, so it is refused.
fn locked_tarball_url_action(host_matches: bool, has_integrity: bool) -> LockedTarballUrlAction {
    match (host_matches, has_integrity) {
        (true, _) => LockedTarballUrlAction::Verify,
        (false, true) => LockedTarballUrlAction::Skip,
        (false, false) => LockedTarballUrlAction::Refuse,
    }
}

/// Whether both addresses lead to the same archive. A login in one says how to reach it.
fn lockfile_tarball_url_matches_metadata(lockfile_url: &str, expected_url: &str) -> bool {
    let lockfile_url = &*aube_util::url::without_login(lockfile_url);
    let expected_url = &*aube_util::url::without_login(expected_url);
    lockfile_url == expected_url
        || (is_public_npm_registry_tarball(lockfile_url)
            && tarball_url_path(lockfile_url)
                .zip(tarball_url_path(expected_url))
                .is_some_and(|(lockfile_path, expected_path)| lockfile_path == expected_path))
}

fn is_public_npm_registry_tarball(url: &str) -> bool {
    reqwest::Url::parse(url)
        .ok()
        .and_then(|url| url.host_str().map(str::to_ascii_lowercase))
        .as_deref()
        == Some("registry.npmjs.org")
}

fn tarball_url_path(url: &str) -> Option<String> {
    let url = reqwest::Url::parse(url).ok()?;
    let path = url.path();
    path.contains("/-/")
        .then_some(path.trim_start_matches('/').to_string())
}

/// Pull the canonical version off a dep_path for display purposes. The
/// dep_path looks like `name@1.2.3(peer@x)` — we strip the `name@` prefix
/// and any peer suffix so the warning shows `1.2.3` not `1.2.3(peer@x)`.
pub(super) fn version_from_dep_path(dep_path: &str, name: &str) -> String {
    let tail = dep_path
        .strip_prefix(&format!("{name}@"))
        .unwrap_or(dep_path);
    tail.split('(').next().unwrap_or(tail).to_string()
}

#[cfg(test)]
mod tests {
    use super::lockfile_tarball_url_matches_metadata;
    use super::{LockedTarballUrlAction, locked_tarball_url_action};

    #[test]
    fn locked_tarball_url_refuses_host_mismatch_without_integrity() {
        // Host matches → always re-verify, integrity irrelevant.
        assert_eq!(
            locked_tarball_url_action(true, false),
            LockedTarballUrlAction::Verify
        );
        assert_eq!(
            locked_tarball_url_action(true, true),
            LockedTarballUrlAction::Verify
        );
        // Host differs with a content hash → skip the URL recheck safely.
        assert_eq!(
            locked_tarball_url_action(false, true),
            LockedTarballUrlAction::Skip
        );
        // Host differs AND no content hash → refuse; the bytes would run
        // unverified.
        assert_eq!(
            locked_tarball_url_action(false, false),
            LockedTarballUrlAction::Refuse
        );
    }

    #[test]
    fn tarball_url_match_accepts_exact_url() {
        let url = "https://private.example.com/is-odd/-/is-odd-3.0.1.tgz";

        assert!(lockfile_tarball_url_matches_metadata(url, url));
    }

    #[test]
    fn tarball_url_match_leaves_out_the_login() {
        let bare = "https://private.example.com/is-odd/-/is-odd-3.0.1.tgz";
        let with_login = "https://user:secret@private.example.com/is-odd/-/is-odd-3.0.1.tgz";
        let other = "https://user:secret@private.example.com/is-even/-/is-even-1.0.0.tgz";

        assert!(lockfile_tarball_url_matches_metadata(with_login, bare));
        assert!(lockfile_tarball_url_matches_metadata(bare, with_login));
        assert!(!lockfile_tarball_url_matches_metadata(other, bare));
    }

    #[test]
    fn tarball_url_match_accepts_public_npm_lockfile_against_mirror() {
        assert!(lockfile_tarball_url_matches_metadata(
            "https://registry.npmjs.org/is-odd/-/is-odd-3.0.1.tgz",
            "http://localhost:4873/is-odd/-/is-odd-3.0.1.tgz",
        ));
    }

    #[test]
    fn tarball_url_match_accepts_scoped_public_npm_lockfile_against_mirror() {
        assert!(lockfile_tarball_url_matches_metadata(
            "https://registry.npmjs.org/@isaacs/fs-minipass/-/fs-minipass-4.0.1.tgz",
            "http://localhost:4873/@isaacs/fs-minipass/-/fs-minipass-4.0.1.tgz",
        ));
    }

    #[test]
    fn tarball_url_match_rejects_tampered_path() {
        assert!(!lockfile_tarball_url_matches_metadata(
            "https://registry.npmjs.org/not-is-odd/-/not-is-odd-3.0.1.tgz",
            "http://localhost:4873/is-odd/-/is-odd-3.0.1.tgz",
        ));
    }

    #[test]
    fn tarball_url_match_rejects_mirror_match_from_arbitrary_host() {
        assert!(!lockfile_tarball_url_matches_metadata(
            "https://example.com/is-odd/-/is-odd-3.0.1.tgz",
            "http://localhost:4873/is-odd/-/is-odd-3.0.1.tgz",
        ));
    }

    #[test]
    fn strip_peer_context_suffix_recovers_canonical_base() {
        use super::strip_peer_context_suffix;
        // Plain parenthesized peer suffix.
        assert_eq!(
            strip_peer_context_suffix("a@git+abc1234567890123(react@18.0.0)"),
            "a@git+abc1234567890123"
        );
        // Multiple / nested peer segments.
        assert_eq!(
            strip_peer_context_suffix("a@git+abc1234567890123(b@1.0.0)(c@2.0.0)"),
            "a@git+abc1234567890123"
        );
        // Hashed suffix `(<short-hash>)` emitted past the length cap.
        assert_eq!(
            strip_peer_context_suffix("a@git+abc1234567890123(0123456789abcdef0123456789abcdef)"),
            "a@git+abc1234567890123"
        );
        // Scoped name keeps its leading `@scope/` intact.
        assert_eq!(
            strip_peer_context_suffix("@scope/a@git+abc1234567890123(b@1)"),
            "@scope/a@git+abc1234567890123"
        );
        // No suffix → unchanged.
        assert_eq!(strip_peer_context_suffix("a@1.0.0"), "a@1.0.0");
        // A bare `_<hex>` tail belongs to the source coordinate, not a
        // peer marker — only parenthesized suffixes are stripped, so it
        // is preserved (the old bare-marker stripper would have wrongly
        // truncated it).
        assert_eq!(
            strip_peer_context_suffix("a@git+abc1234567890123_0123456789"),
            "a@git+abc1234567890123_0123456789"
        );
    }

    // A URL tarball the lockfile pins with an integrity links from the
    // store: no client is handed in, so any download would fail
    // (nubjs/nub#1192).
    #[tokio::test]
    async fn locked_remote_tarball_imports_from_the_store_without_a_download() {
        let dir = tempfile::tempdir().unwrap();
        let pkg = dir.path().join("pkg");
        std::fs::create_dir_all(&pkg).unwrap();
        std::fs::write(
            pkg.join("package.json"),
            r#"{"name":"dep","version":"1.0.0"}"#,
        )
        .unwrap();
        let store = std::sync::Arc::new(aube_store::Store::at(dir.path().join("store")));
        store.prepare_for_write().unwrap();
        let index = store.import_directory(&pkg).unwrap();
        let integrity = aube_store::sha512_integrity(b"dep-1.0.0.tgz");
        let local = aube_lockfile::LocalSource::RemoteTarball(aube_lockfile::RemoteTarballSource {
            url: "http://127.0.0.1:9/dep.tgz".to_string(),
            integrity: integrity.clone(),
            git_hosted: false,
        });
        let import = |version: &'static str| {
            super::import_local_source(
                &store,
                dir.path(),
                &local,
                None,
                crate::commands::LifecycleScripts::OFF,
                0,
                None,
                &[],
                false,
                "dep",
                version,
                None,
            )
        };

        // Bun's lockfile records the URL for the version.
        for version in ["1.0.0", "http://127.0.0.1:9/dep.tgz"] {
            assert!(import(version).await.is_err(), "a store miss downloads");
        }
        store
            .save_index("dep", "1.0.0", Some(&integrity), &index)
            .unwrap();
        for version in ["1.0.0", "http://127.0.0.1:9/dep.tgz"] {
            let imported = import(version).await.unwrap().expect("an index");
            assert!(imported.contains_key("package.json"), "{version}");
        }
        let other = store.load_index("other", "http://127.0.0.1:9/dep.tgz", Some(&integrity));
        assert!(other.is_none(), "another package has other bytes");
    }

    // pnpm installs a `file:` directory as `pack` would publish it: the `files` field and
    // `.npmignore` decide, and `deployAllFiles` brings every file back. None of them brings
    // what an install is writing there.
    #[tokio::test]
    async fn a_file_directory_installs_the_files_pack_would_publish() {
        let dir = tempfile::tempdir().unwrap();
        for (rel, body) in [
            (
                "pkg/package.json",
                r#"{"name":"dep","version":"1.0.0","files":["dist"]}"#,
            ),
            ("pkg/dist/index.js", ""),
            ("pkg/src/index.js", ""),
            ("pkg/README.md", ""),
            (
                "other/package.json",
                r#"{"name":"other","version":"1.0.0"}"#,
            ),
            ("other/index.js", ""),
            ("other/secret.txt", ""),
            ("other/.npmignore", "secret.txt\n"),
        ] {
            let path = dir.path().join(rel);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, body).unwrap();
            std::fs::write(aube_util::fs_atomic::sibling_tempdir(&path), body).unwrap();
        }
        let store = std::sync::Arc::new(aube_store::Store::at(dir.path().join("store")));
        store.prepare_for_write().unwrap();
        let installed = async |rel: &str, deploy_all_files: bool| {
            let local = aube_lockfile::LocalSource::Directory(std::path::PathBuf::from(rel));
            let index = super::import_local_source(
                &store,
                dir.path(),
                &local,
                None,
                crate::commands::LifecycleScripts::OFF,
                0,
                None,
                &[],
                deploy_all_files,
                rel,
                "1.0.0",
                None,
            )
            .await
            .unwrap()
            .expect("an index");
            let mut files: Vec<String> = index.keys().cloned().collect();
            files.sort();
            files.join(" ")
        };

        assert_eq!(
            installed("pkg", false).await,
            "README.md dist/index.js package.json"
        );
        assert_eq!(installed("other", false).await, "index.js package.json");
        assert_eq!(
            installed("pkg", true).await,
            "README.md dist/index.js package.json src/index.js"
        );
    }

    fn one_file_index() -> aube_store::PackageIndex {
        let mut index = aube_store::PackageIndex::default();
        index.insert(
            "package.json".to_string(),
            aube_store::StoredFile {
                hex_hash: "deadbeef".to_string(),
                store_path: std::path::PathBuf::from("/store/de/adbeef"),
                executable: false,
                size: Some(2),
            },
        );
        index
    }

    fn git_pkg(dep_path: &str) -> aube_lockfile::LockedPackage {
        aube_lockfile::LockedPackage {
            name: "left-pad".to_string(),
            version: "5.0.0".to_string(),
            dep_path: dep_path.to_string(),
            local_source: Some(aube_lockfile::LocalSource::Git(aube_lockfile::GitSource {
                url: "git+https://github.com/x/left-pad.git".to_string(),
                committish: None,
                resolved: "3c803342e33ad8281122334455667788".to_string(),
                integrity: None,
                subpath: None,
            })),
            ..Default::default()
        }
    }

    // Regression: a git dep that the peer-context pass tags with a
    // `(peer@ver)` suffix must still resolve its streamed canonical
    // index. Before the fix the contextualized dep_path missed both
    // lookups (`dep_path` carries the suffix; `spec_key()` is the
    // semver, not the git coordinate), so the linker's global-virtual-
    // store pass tripped `ERR_AUBE_MISSING_PACKAGE_INDEX`.
    #[test]
    fn remap_recovers_git_dep_index_through_peer_suffix() {
        let canonical = "left-pad@git+3c803342e33ad828";
        let contextualized = format!("{canonical}(ramda@0.30.1)");

        let mut canonical_indices = std::collections::BTreeMap::new();
        canonical_indices.insert(canonical.to_string(), one_file_index());

        let mut graph = aube_lockfile::LockfileGraph::default();
        graph
            .packages
            .insert(contextualized.clone(), git_pkg(&contextualized));

        let out = super::remap_indices_to_contextualized(canonical_indices, &graph);
        assert!(
            out.contains_key(&contextualized),
            "git dep with peer suffix should recover its canonical index; got {:?}",
            out.keys().collect::<Vec<_>>()
        );
    }

    // Same recovery for the hashed-suffix form the peer-context pass
    // emits when the suffix body exceeds the length cap: a single
    // parenthesized short hash `(<short-hash>)`.
    #[test]
    fn remap_recovers_git_dep_index_through_hashed_peer_suffix() {
        let canonical = "left-pad@git+3c803342e33ad828";
        let contextualized = format!("{canonical}(0123456789abcdef0123456789abcdef)");

        let mut canonical_indices = std::collections::BTreeMap::new();
        canonical_indices.insert(canonical.to_string(), one_file_index());

        let mut graph = aube_lockfile::LockfileGraph::default();
        graph
            .packages
            .insert(contextualized.clone(), git_pkg(&contextualized));

        let out = super::remap_indices_to_contextualized(canonical_indices, &graph);
        assert!(
            out.contains_key(&contextualized),
            "git dep with hashed peer suffix should recover its canonical index; got {:?}",
            out.keys().collect::<Vec<_>>()
        );
    }

    // A suffix-less git dep keyed identically in both maps still maps
    // straight through (guards against the strip changing the happy path).
    #[test]
    fn remap_maps_suffixless_git_dep_directly() {
        let canonical = "left-pad@git+3c803342e33ad828";

        let mut canonical_indices = std::collections::BTreeMap::new();
        canonical_indices.insert(canonical.to_string(), one_file_index());

        let mut graph = aube_lockfile::LockfileGraph::default();
        graph
            .packages
            .insert(canonical.to_string(), git_pkg(canonical));

        let out = super::remap_indices_to_contextualized(canonical_indices, &graph);
        assert!(out.contains_key(canonical));
    }
}
