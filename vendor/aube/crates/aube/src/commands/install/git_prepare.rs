use miette::{Context, IntoDiagnostic, miette};

use super::{FrozenMode, InstallOptions, run};
use crate::commands::LifecycleScripts;

/// What an install hands down to the one that builds a git dependency.
pub(super) struct OuterInstall {
    pub(super) scripts: LifecycleScripts,
    pub(super) network_mode: aube_registry::NetworkMode,
    pub(super) git_prepare_depth: u32,
    pub(super) build_policy: Option<std::sync::Arc<aube_scripts::BuildPolicy>>,
}

/// Unique-per-call scratch directory that `rm -rf`s itself on drop.
/// Used to run a git dep's `prepare` script without mutating the
/// shared `git_shallow_clone` cache under `<cache>/git/<tool>-git-*`.
pub(super) struct ScratchDir(std::path::PathBuf);

impl ScratchDir {
    pub(super) fn path(&self) -> &std::path::Path {
        &self.0
    }

    /// Remove the tree on a blocking thread, where an async caller would
    /// otherwise run `Drop`'s `remove_dir_all` on its worker.
    pub(super) async fn remove(self) {
        let _ = tokio::task::spawn_blocking(move || drop(self)).await;
    }
}

impl Drop for ScratchDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Recursively copy `src` into a fresh temp directory and return it
/// wrapped in a [`ScratchDir`]. A top-level `.git` is skipped —
/// prepare scripts never need the history, and dropping it keeps the
/// copy an order of magnitude smaller on large repos.
///
/// The copy is in-process rather than a `cp -a` subprocess, which
/// stock Windows does not have. It keeps what `cp -a` kept that a
/// prepare script can observe: symlinks stay symlinks, permission
/// bits (the exec bit above all) survive through `fs::copy`, and file
/// modification times are carried over best-effort.
fn prepare_scratch_copy(src: &std::path::Path, spec: &str) -> miette::Result<ScratchDir> {
    let scratch = new_scratch_dir(src, spec)?;
    copy_checkout(src, scratch.path(), true)
        .map_err(|e| miette!("git dep {spec}: scratch copy failed: {e}"))?;
    Ok(scratch)
}

/// Write a hosted git dep's raw archive, as the store indexed it, into a
/// fresh temp directory: the source a `prepare` build runs on when the
/// archive's extracted checkout is no longer cached.
fn scratch_from_index(index: &aube_store::PackageIndex, spec: &str) -> miette::Result<ScratchDir> {
    let scratch = new_scratch_dir(std::path::Path::new(spec), spec)?;
    for (rel, file) in index {
        let rel = std::path::Path::new(rel);
        if !rel
            .components()
            .all(|c| matches!(c, std::path::Component::Normal(_)))
        {
            return Err(miette!(
                "git dep {spec}: unsafe path {} in index",
                rel.display()
            ));
        }
        let to = scratch.path().join(rel);
        if let Some(parent) = to.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| miette!("git dep {spec}: create {}: {e}", parent.display()))?;
        }
        std::fs::copy(&file.store_path, &to)
            .map_err(|e| miette!("git dep {spec}: write {}: {e}", to.display()))?;
        // Store files are read-only; a build may rewrite its sources.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = if file.executable { 0o755 } else { 0o644 };
            std::fs::set_permissions(&to, std::fs::Permissions::from_mode(mode))
                .map_err(|e| miette!("git dep {spec}: chmod {}: {e}", to.display()))?;
        }
        #[cfg(not(unix))]
        {
            let mut perms = std::fs::metadata(&to).into_diagnostic()?.permissions();
            #[allow(clippy::permissions_set_readonly_false)]
            perms.set_readonly(false);
            std::fs::set_permissions(&to, perms).into_diagnostic()?;
        }
    }
    Ok(scratch)
}

/// [`prepare_scratch_copy`] on a blocking thread: the copy walks a whole
/// checkout with std I/O, which must stay off the async workers.
pub(super) async fn scratch_copy_off_worker(
    src: std::path::PathBuf,
    spec: String,
) -> miette::Result<ScratchDir> {
    tokio::task::spawn_blocking(move || prepare_scratch_copy(&src, &spec))
        .await
        .map_err(|e| miette!("scratch copy task panicked: {e}"))?
}

/// [`scratch_from_index`] on a blocking thread, for the same reason.
pub(super) async fn scratch_from_index_off_worker(
    index: aube_store::PackageIndex,
    spec: String,
) -> miette::Result<ScratchDir> {
    tokio::task::spawn_blocking(move || scratch_from_index(&index, &spec))
        .await
        .map_err(|e| miette!("scratch rebuild task panicked: {e}"))?
}

fn new_scratch_dir(seed: &std::path::Path, spec: &str) -> miette::Result<ScratchDir> {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    use std::hash::{Hash, Hasher};
    seed.hash(&mut hasher);
    std::process::id().hash(&mut hasher);
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0)
        .hash(&mut hasher);
    let dst = std::env::temp_dir().join(format!(
        "{}-git-prep-{:x}",
        aube_util::prog(),
        hasher.finish()
    ));
    if dst.exists() {
        let _ = std::fs::remove_dir_all(&dst);
    }
    std::fs::create_dir_all(&dst)
        .map_err(|e| miette!("git dep {spec}: create scratch dir {}: {e}", dst.display()))?;
    // Owned before the caller's fallible fill, so a failure part-way
    // through still removes the partial tree on drop instead of leaking
    // it under `<tmp>/<tool>-git-prep-*`.
    Ok(ScratchDir(dst))
}

fn copy_checkout(
    src: &std::path::Path,
    dst: &std::path::Path,
    top_level: bool,
) -> std::io::Result<()> {
    let with_path = |path: &std::path::Path, e: std::io::Error| {
        std::io::Error::new(e.kind(), format!("{}: {e}", path.display()))
    };
    for entry in std::fs::read_dir(src).map_err(|e| with_path(src, e))? {
        let entry = entry.map_err(|e| with_path(src, e))?;
        let name = entry.file_name();
        if top_level && name == ".git" {
            continue;
        }
        let from = entry.path();
        let to = dst.join(&name);
        let file_type = entry.file_type().map_err(|e| with_path(&from, e))?;
        if file_type.is_symlink() {
            copy_symlink(&from, &to, file_type).map_err(|e| with_path(&from, e))?;
        } else if file_type.is_dir() {
            std::fs::create_dir(&to).map_err(|e| with_path(&to, e))?;
            copy_checkout(&from, &to, false)?;
        } else if file_type.is_file() {
            std::fs::copy(&from, &to).map_err(|e| with_path(&from, e))?;
            // Times are fidelity, not correctness: a build that compares
            // them still works from fresh ones, so a refusal (a read-only
            // file, a filesystem without the call) does not fail the copy.
            if let Ok(meta) = entry.metadata()
                && let Ok(file) = std::fs::OpenOptions::new().write(true).open(&to)
            {
                let mut times = std::fs::FileTimes::new();
                if let Ok(modified) = meta.modified() {
                    times = times.set_modified(modified);
                }
                if let Ok(accessed) = meta.accessed() {
                    times = times.set_accessed(accessed);
                }
                let _ = file.set_times(times);
            }
        }
        // Git stores no other file type, so a FIFO or socket here is
        // stray local state; skipping it also keeps `fs::copy` from
        // blocking on a FIFO's read end.
    }
    Ok(())
}

#[cfg(unix)]
fn copy_symlink(
    src: &std::path::Path,
    dst: &std::path::Path,
    _file_type: std::fs::FileType,
) -> std::io::Result<()> {
    std::os::unix::fs::symlink(std::fs::read_link(src)?, dst)
}

#[cfg(windows)]
fn copy_symlink(
    src: &std::path::Path,
    dst: &std::path::Path,
    file_type: std::fs::FileType,
) -> std::io::Result<()> {
    use std::os::windows::fs::FileTypeExt;
    let target = std::fs::read_link(src)?;
    if file_type.is_symlink_dir() {
        return aube_linker::create_dir_link(&target, dst);
    }
    // A file symlink needs Developer Mode or an elevated shell. Without
    // either, copy what it points at — what Git for Windows' `cp`
    // produced, so the users who had one on PATH see no change.
    match std::os::windows::fs::symlink_file(&target, dst) {
        Ok(()) => Ok(()),
        Err(e) if std::fs::metadata(src).is_ok_and(|m| m.is_file()) => {
            tracing::debug!(
                "git prepare: symlink {} unavailable ({e}); copying its target",
                dst.display()
            );
            std::fs::copy(src, dst).map(|_| ())
        }
        Err(e) => Err(e),
    }
}

/// Scripts pnpm runs after the nested install, which has already run
/// `prepare`. `prepublishOnly` is left out: neither npm nor Yarn runs it
/// for a git dependency.
const PREPUBLISH_SCRIPTS: [&str; 3] = ["prepublish", "prepack", "publish"];

fn has_script(manifest: &aube_manifest::PackageJson, name: &str) -> bool {
    manifest.scripts.get(name).is_some_and(|s| !s.is_empty())
}

/// Whether a git checkout has to be built before it is installed: it
/// declares `prepare`, or a `prepublish`/`prepack`/`publish` script with
/// its `main` file missing. pnpm's `packageShouldBeBuilt`. `has_file`
/// answers for a path relative to the package root.
pub(super) fn checkout_needs_build(
    manifest: &aube_manifest::PackageJson,
    has_file: impl Fn(&str) -> bool,
) -> bool {
    if has_script(manifest, "prepare") {
        return true;
    }
    if !PREPUBLISH_SCRIPTS.iter().any(|s| has_script(manifest, s)) {
        return false;
    }
    let main = manifest
        .extra
        .get("main")
        .and_then(|v| v.as_str())
        .unwrap_or("index.js");
    !has_file(main)
}

/// Whether the install's build policy lets a git checkout be built.
///
/// pnpm's `resolvePackageBuildPermission`. The policy is asked under the
/// checkout's own manifest name and under its source
/// (`<name>@<url>#<commit>`, or the hosted archive URL) in place of a
/// version. So only an exact source key, a `<name>@git+<repository>` key or
/// allow-all approves it; a bare name cannot, since it would approve
/// whatever bytes a repository serves. A deny skips the build and the
/// checkout installs as it is; it counts under `installed_as` too, the name
/// the project gives the dependency, which pnpm never asks about and which
/// approves nothing here. No rule at all fails the install, because an
/// unbuilt checkout is usually a package with nothing in it to run.
pub(super) fn checkout_build_allowed(
    policy: Option<&aube_scripts::BuildPolicy>,
    local: &aube_lockfile::LocalSource,
    installed_as: &str,
    manifest: &aube_manifest::PackageJson,
) -> miette::Result<bool> {
    let deny_all = aube_scripts::BuildPolicy::deny_all();
    let policy = policy.unwrap_or(&deny_all);
    let name = manifest.name.as_deref().unwrap_or("");
    let source = local.specifier();
    let decided = |name: &str| {
        policy.decide_package_with_git_repository(
            name,
            &source,
            Some(&local.source_approval_key(name)),
            local.git_repository_approval_key(name).as_deref(),
        )
    };
    let decision = decided(name);
    if [decision, decided(installed_as)].contains(&aube_scripts::AllowDecision::Deny) {
        return Ok(false);
    }
    if decision == aube_scripts::AllowDecision::Allow {
        return Ok(true);
    }
    let version = manifest.version.as_deref().unwrap_or("");
    let field = aube_manifest::allow_scripts_field_name();
    let source_key = local.source_approval_key(name);
    // The keys hold no login; a token in the URL's query stays out of CI logs.
    let key = aube_util::url::redact_url(&source_key);
    let example = if field == aube_manifest::ROOT_ALLOW_SCRIPTS_KEY {
        format!(
            "Add the package to \"{field}\" in your project's package.json to allow it to run scripts. For example:\n\"{field}\": {{ \"{key}\": true }}"
        )
    } else {
        format!(
            "Add the package to \"{field}\" in your project's pnpm-workspace.yaml to allow it to run scripts. For example:\n{field}:\n  {key}: true"
        )
    };
    Err(miette!(
        code = aube_codes::errors::ERR_AUBE_GIT_DEP_PREPARE_NOT_ALLOWED,
        help = example,
        "The git-hosted package \"{name}@{version}\" needs to execute build scripts but is not in the \"{field}\" allowlist."
    ))
}

/// Hard cap for nested git dep `prepare` installs. Four levels is more
/// than any real-world chain we've seen and prevents a pathological repo
/// from wedging install in an infinite clone loop.
const GIT_PREPARE_MAX_DEPTH: u32 = 4;

/// A git dependency's checkout to install, build and pack, and all that takes
/// from the install that needs it. Everything else is the checkout's own or the
/// user's: pnpm runs `pnpm install` there as a process of its own.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct GitCheckout {
    pub dir: std::path::PathBuf,
    /// Where the prepared checkout's tarball goes.
    tarball: std::path::PathBuf,
    /// Outranks the checkout's own `ignoreScripts`
    /// ([`LifecycleScripts::nested_flag`]).
    ignore_scripts: Option<bool>,
    /// How many git dependencies led to this one.
    depth: u32,
    /// The requesting project's build approvals, which the checkout's own add
    /// to.
    build_policy: Option<aube_scripts::BuildPolicy>,
    /// `--offline` and `--prefer-offline`, which npm and pnpm 10 hand on.
    network_mode: aube_registry::NetworkMode,
}

/// Runs [`prepare_checkout`] for an install that found a [`GitCheckout`].
pub type CheckoutPreparer =
    fn(
        GitCheckout,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = miette::Result<()>> + Send>>;

static CHECKOUT_PREPARER: std::sync::OnceLock<CheckoutPreparer> = std::sync::OnceLock::new();

/// Let the embedder prepare checkouts, for one whose view of a project is kept
/// per process: preparing one in here would install it under the requesting
/// project's overrides, config files and defaults. The first call wins.
pub fn set_checkout_preparer(preparer: CheckoutPreparer) {
    let _ = CHECKOUT_PREPARER.set(preparer);
}

/// Link a git dependency's devDependencies in its checkout and run its
/// `prepare`, then its `prepublish`/`prepack`/`publish` scripts, and return the
/// tarball `aube pack` would make of it.
///
/// Callers skip this entirely when the outer install ignores scripts; the
/// answer is forwarded all the same, so a nested install reached some other
/// way stays off too. When scripts are on, the nested install still resolves
/// `ignoreScripts` for itself, so a checkout whose own `.npmrc` turns them
/// off keeps its `prepare` off, as under pnpm, unless the command line said
/// `--ignore-scripts=false` ([`LifecycleScripts::nested_flag`]).
pub(super) async fn run_git_dep_prepare(
    clone_dir: &std::path::Path,
    spec: &str,
    outer: OuterInstall,
) -> miette::Result<tempfile::TempPath> {
    let OuterInstall {
        scripts,
        network_mode,
        git_prepare_depth: depth,
        build_policy,
    } = outer;
    if depth >= GIT_PREPARE_MAX_DEPTH {
        return Err(miette!(
            "git dep {spec}: `prepare` nesting exceeded {GIT_PREPARE_MAX_DEPTH} levels"
        ));
    }
    // The nested install runs the dependency as its own root, so the check on
    // dependency hooks never sees these scripts.
    if !scripts.ignored() {
        aube_util::host_guard::check_dependency_code(&format!(
            "the prepare scripts of the git dependency {spec}"
        ))
        .map_err(|refusal| miette!("{refusal}"))?;
    }
    settle_lockfiles(clone_dir)
        .into_diagnostic()
        .wrap_err_with(|| format!("git dep {spec}: could not remove a second lockfile"))?;
    let tarball = tempfile::Builder::new()
        .suffix(".tgz")
        .tempfile()
        .into_diagnostic()
        .wrap_err_with(|| format!("git dep {spec}: no temporary file for its tarball"))?
        .into_temp_path();
    let checkout = GitCheckout {
        dir: clone_dir.to_path_buf(),
        tarball: tarball.to_path_buf(),
        ignore_scripts: scripts.nested_flag(),
        depth: depth + 1,
        build_policy: build_policy.map(std::sync::Arc::unwrap_or_clone),
        network_mode,
    };
    match CHECKOUT_PREPARER.get() {
        Some(prepare) => prepare(checkout).await,
        None => prepare_checkout_on_own_runtime(checkout, spec).await,
    }
    .wrap_err_with(|| format!("git dep {spec}: nested install for `prepare` failed"))?;
    Ok(tarball)
}

async fn prepare_checkout_on_own_runtime(checkout: GitCheckout, spec: &str) -> miette::Result<()> {
    // The outer install waits for these scripts too, on another thread.
    let outer = aube_scripts::CurrentScope::capture();
    tokio::task::spawn_blocking(move || -> miette::Result<()> {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .into_diagnostic()
            .wrap_err("failed to build nested git prepare runtime")?
            .block_on(outer.run(prepare_checkout(checkout)))
    })
    .await
    .into_diagnostic()
    .wrap_err_with(|| format!("git dep {spec}: nested install task failed"))?
}

/// Install `checkout` as a root of its own, run what its `prepare` runs, and
/// pack it. Packing reads the checkout's catalogs, so it belongs here too.
pub async fn prepare_checkout(checkout: GitCheckout) -> miette::Result<()> {
    let mut opts = InstallOptions::with_mode(super::super::chained_frozen_mode(FrozenMode::Prefer));
    opts.project_dir = Some(checkout.dir.clone());
    opts.set_ignore_scripts(checkout.ignore_scripts);
    opts.git_prepare_depth = checkout.depth;
    opts.inherited_build_policy = checkout.build_policy.map(std::sync::Arc::new);
    opts.network_mode = checkout.network_mode;
    // Override the chained-call default: this nested install's "root" IS
    // the git dep itself, and running its `prepare` (plus
    // pre/post-install) is the entire point of git-dep preparation.
    // Treat this as if it were an argumentless `aube install` against the
    // dep's clone directory.
    opts.skip_root_lifecycle = false;
    opts.run_dev_preinstall = true;
    // pnpm prepares a git dep with `strictDepBuilds` off (git-fetcher's
    // `prepare_env`): an unapproved build among the dep's own
    // devDependencies is skipped with a warning, not a failed prepare.
    opts.cli_flags
        .push(("strictDepBuilds".to_string(), "false".to_string()));
    run(opts).await?;
    // The install has taken its Node and its script settings with it. They get a scope
    // of their own here too, since an install that waits for this one keeps its own.
    let publishing = async {
        crate::commands::ready_project_scripts(&checkout.dir, "install").await?;
        // The checkout's own scripts, whatever project's script this run is in.
        run_prepublish_scripts(
            LifecycleScripts::from_nested_flag(checkout.ignore_scripts),
            &checkout.dir,
        )
        .await
    };
    crate::runtime::scope(aube_scripts::scope(None, publishing)).await?;
    let archive = crate::commands::pack::build_archive(&checkout.dir)
        .wrap_err("failed to pack the prepared checkout")?;
    std::fs::write(&checkout.tarball, archive.tarball)
        .into_diagnostic()
        .wrap_err("failed to write the prepared checkout's tarball")
}

/// Whether `path`, relative to the package root, names a file or a
/// directory in an archive's index, as `Path::exists` answers for the
/// extracted tree. The index keys files alone, by normalized relative path,
/// so a directory is a key prefix.
pub(super) fn archive_has_path<V>(
    index: &aube_util::collections::FxMap<String, V>,
    path: &str,
) -> bool {
    let mut parts = Vec::new();
    for part in path.split(['/', '\\']) {
        match part {
            "" | "." => {}
            ".." => {
                if parts.pop().is_none() {
                    return false;
                }
            }
            part => parts.push(part),
        }
    }
    if parts.is_empty() {
        return true;
    }
    let key = parts.join("/");
    let dir = format!("{key}/");
    index.contains_key(&key) || index.keys().any(|k| k.starts_with(&dir))
}

/// Whether the checkout's own package manager runs `pre<script>` and
/// `post<script>` around a script. pnpm runs a publishing script raw for a
/// pnpm checkout and as `<pm> run <script>` for any other, and of those only
/// Yarn Berry skips the hooks. The package manager is picked as pnpm's
/// `detect_wanted_pm` picks it: the first known one `devEngines` or
/// `packageManager` declares, else the one its lockfile belongs to, else
/// npm. A Yarn without a version is Berry when its `yarn.lock` is.
fn runs_pre_post_hooks(dir: &std::path::Path, manifest: &aube_manifest::PackageJson) -> bool {
    let package_manager = manifest
        .extra
        .get("packageManager")
        .and_then(|v| v.as_str())
        .map(|spec| match spec.split_once('@') {
            Some((name, version)) => (name.to_string(), Some(version.to_string())),
            None => (spec.to_string(), None),
        });
    let declared = manifest
        .dev_engines
        .iter()
        .flat_map(|d| d.package_manager.iter())
        .map(|d| (d.name.clone(), d.version.clone()))
        .chain(package_manager)
        .find(|(name, _)| ["pnpm", "npm", "yarn", "bun"].contains(&name.as_str()));
    let (name, version) =
        declared.unwrap_or_else(|| (lockfile_package_manager(dir).to_string(), None));
    match name.as_str() {
        "pnpm" => false,
        "yarn" => match version.as_deref().and_then(yarn_spec_is_berry) {
            Some(berry) => !berry,
            None => !aube_lockfile::yarn::is_berry_path(&dir.join("yarn.lock")),
        },
        _ => true,
    }
}

/// Removes the lockfiles of other package managers from a checkout whose own
/// is unclear, or isn't the one it declares. An install refuses such a project,
/// and whoever depends on it can't settle it. pnpm 12 goes by what the checkout
/// declares, then by [`lockfile_package_manager`].
fn settle_lockfiles(dir: &std::path::Path) -> std::io::Result<()> {
    use aube_lockfile::{Error, LockfileKind, lockfile_family};
    let existing = aube_lockfile::existing_lockfiles(dir);
    let own = existing.iter().any(|(_, kind)| *kind == LockfileKind::Aube);
    let keeps = match aube_lockfile::resolve_project_lockfile_kind(dir) {
        Err(Error::DeclarationMismatch { declared, .. }) => declared,
        Err(Error::AmbiguousLockfiles { .. }) if own => {
            lockfile_family(LockfileKind::Aube).to_string()
        }
        Err(Error::AmbiguousLockfiles { .. }) => lockfile_package_manager(dir).to_string(),
        _ => return Ok(()),
    };
    for (path, kind) in existing {
        if lockfile_family(kind) != keeps {
            std::fs::remove_file(path)?;
        }
    }
    Ok(())
}

/// pnpm's `detect_preferred_pm`: the package manager a checkout's lockfile
/// or workspace file belongs to, npm when it has neither.
fn lockfile_package_manager(dir: &std::path::Path) -> &'static str {
    let has = |file: &str| dir.join(file).exists();
    if has("pnpm-lock.yaml") {
        "pnpm"
    } else if has("yarn.lock") {
        "yarn"
    } else if has("package-lock.json") {
        "npm"
    } else if has("bun.lockb") || has("bun.lock") {
        "bun"
    } else if has("pnpm-workspace.yaml") {
        "pnpm"
    } else {
        "npm"
    }
}

/// Whether a Yarn version spec selects Berry. pnpm provisions a range
/// that still admits a 1.x release as Yarn Classic (`^1 || ^4` gets
/// 1.22.22), so only a range with no 1.x left in it is Berry. `None` for
/// a spec that is not a range, which pnpm treats as no version.
fn yarn_spec_is_berry(spec: &str) -> Option<bool> {
    let spec = spec
        .split_once('+')
        .map_or(spec, |(version, _build)| version);
    let range = aube_semver::parse_range(spec).ok()?;
    Some(!range.overlaps(&aube_semver::parse_range("<2.0.0-0").ok()?))
}

/// Run the `prepublish`/`prepack`/`publish` scripts the checkout declares,
/// in that order, as pnpm does once its nested install is done.
async fn run_prepublish_scripts(
    scripts: LifecycleScripts,
    dir: &std::path::Path,
) -> miette::Result<()> {
    let manifest = aube_manifest::PackageJson::from_path(&dir.join("package.json"))
        .map_err(miette::Report::new)?;
    let modules_dir_name = crate::commands::resolve_modules_dir_name_for_cwd(dir);
    let hooks = runs_pre_post_hooks(dir, &manifest);
    for script in PREPUBLISH_SCRIPTS {
        if !has_script(&manifest, script) {
            continue;
        }
        let stages = if hooks {
            vec![
                format!("pre{script}"),
                script.to_string(),
                format!("post{script}"),
            ]
        } else {
            vec![script.to_string()]
        };
        for stage in stages.iter().filter(|stage| has_script(&manifest, stage)) {
            super::lifecycle::run_root_lifecycle_script(
                scripts,
                dir,
                &modules_dir_name,
                &manifest,
                stage,
            )
            .await?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The store's copy of a hosted archive becomes a writable source
    /// tree a `prepare` build can run on, exec bits included.
    #[test]
    fn scratch_from_index_writes_the_archive_as_a_writable_tree() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src");
        std::fs::create_dir_all(src.join("bin")).unwrap();
        std::fs::write(src.join("package.json"), "{}").unwrap();
        std::fs::write(src.join("bin/build.sh"), "#!/bin/sh\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(
                src.join("bin/build.sh"),
                std::fs::Permissions::from_mode(0o755),
            )
            .unwrap();
        }
        let store = aube_store::Store::at(dir.path().join("store"));
        store.prepare_for_write().unwrap();
        let index = store.import_directory(&src).unwrap();

        let scratch = scratch_from_index(&index, "github:o/r#abc").unwrap();
        let script = scratch.path().join("bin/build.sh");
        assert_eq!(std::fs::read_to_string(&script).unwrap(), "#!/bin/sh\n");
        assert!(scratch.path().join("package.json").is_file());
        let meta = std::fs::metadata(&script).unwrap();
        assert!(!meta.permissions().readonly(), "the build may rewrite it");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(meta.permissions().mode() & 0o777, 0o755);
        }
        let path = scratch.path().to_path_buf();
        drop(scratch);
        assert!(!path.exists(), "the scratch tree is removed on drop");

        // A store missing one of the files is an error the caller treats
        // as a miss and downloads instead.
        let stored = &index["bin/build.sh"].store_path;
        let mut perms = std::fs::metadata(stored).unwrap().permissions();
        #[allow(clippy::permissions_set_readonly_false)]
        perms.set_readonly(false);
        std::fs::set_permissions(stored, perms).unwrap();
        std::fs::remove_file(stored).unwrap();
        assert!(scratch_from_index(&index, "github:o/r#abc").is_err());
    }

    /// A range keeps Classic while its bounds still reach below 2.0.0, a
    /// named 1.x prerelease included.
    #[test]
    fn a_yarn_range_is_berry_only_with_no_1_x_left() {
        assert_eq!(yarn_spec_is_berry("^4.5.0"), Some(true));
        assert_eq!(yarn_spec_is_berry("^1 || ^4"), Some(false));
        assert_eq!(yarn_spec_is_berry("1.0.0-rc.1 || ^4"), Some(false));
        // A 2.0.0 prerelease is Berry, though it sorts below 2.0.0.
        assert_eq!(yarn_spec_is_berry("2.0.0-rc.27"), Some(true));
        assert_eq!(yarn_spec_is_berry("latest"), None);
    }

    #[test]
    fn a_checkout_keeps_the_lockfiles_of_one_package_manager() {
        fn settled<'a>(manifest: &str, lockfiles: &[&'a str]) -> Vec<&'a str> {
            let dir = tempfile::tempdir().unwrap();
            std::fs::write(dir.path().join("package.json"), manifest).unwrap();
            for file in lockfiles {
                std::fs::write(dir.path().join(file), "").unwrap();
            }
            settle_lockfiles(dir.path()).unwrap();
            let mut lockfiles = lockfiles.to_vec();
            lockfiles.retain(|file| dir.path().join(file).exists());
            lockfiles
        }
        let both = ["yarn.lock", "package-lock.json"];
        assert_eq!(settled("{}", &both), ["yarn.lock"]);
        assert_eq!(settled("{}", &both[1..]), ["package-lock.json"]);
        let npm = r#"{ "packageManager": "npm@11.0.0" }"#;
        assert_eq!(settled(npm, &both), both);
        let pnpm = r#"{ "packageManager": "pnpm@11.0.0" }"#;
        assert!(settled(pnpm, &both).is_empty());
    }

    #[test]
    fn scratch_copy_keeps_the_checkout_but_not_its_history() {
        let src = tempfile::tempdir().unwrap();
        let root = src.path();
        std::fs::create_dir_all(root.join(".git/objects")).unwrap();
        std::fs::write(root.join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();
        std::fs::write(root.join(".npmrc"), "x=1\n").unwrap();
        std::fs::create_dir_all(root.join("src/nested")).unwrap();
        std::fs::write(root.join("src/nested/a.js"), "a\n").unwrap();
        std::fs::write(root.join("build.sh"), "#!/bin/sh\n").unwrap();
        let mtime = std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000);
        std::fs::File::options()
            .write(true)
            .open(root.join("src/nested/a.js"))
            .unwrap()
            .set_modified(mtime)
            .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(
                root.join("build.sh"),
                std::fs::Permissions::from_mode(0o755),
            )
            .unwrap();
            std::os::unix::fs::symlink("build.sh", root.join("alias.sh")).unwrap();
        }
        #[cfg(windows)]
        std::os::windows::fs::symlink_file("build.sh", root.join("alias.sh")).unwrap();

        let scratch = prepare_scratch_copy(root, "test").unwrap();
        let dst = scratch.path();

        assert!(
            !dst.join(".git").exists(),
            "the clone's history is not copied"
        );
        assert_eq!(
            std::fs::read_to_string(dst.join(".npmrc")).unwrap(),
            "x=1\n"
        );
        assert_eq!(
            std::fs::read_to_string(dst.join("src/nested/a.js")).unwrap(),
            "a\n"
        );
        assert_eq!(
            std::fs::metadata(dst.join("src/nested/a.js"))
                .unwrap()
                .modified()
                .unwrap(),
            mtime,
            "modification time carries over"
        );
        assert_eq!(
            std::fs::read_link(dst.join("alias.sh")).unwrap(),
            std::path::Path::new("build.sh"),
            "a symlink is recreated as a symlink, target unchanged"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(dst.join("build.sh"))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o755, "the exec bit survives");
        }

        let copied = dst.to_path_buf();
        drop(scratch);
        assert!(!copied.exists(), "the scratch dir removes itself on drop");
    }

    fn manifest(json: &str) -> aube_manifest::PackageJson {
        aube_manifest::PackageJson::from_slice(json.as_bytes()).unwrap()
    }

    #[test]
    fn a_checkout_needs_building_for_prepare_or_a_missing_packed_main() {
        let none = |_: &str| false;
        let built = |p: &str| p == "./dist/x.js";
        for (json, has_file, needs) in [
            (
                r#"{"scripts":{"prepare":"tsc"}}"#,
                &none as &dyn Fn(&str) -> bool,
                true,
            ),
            (r#"{"scripts":{"prepare":""}}"#, &none, false),
            (r#"{"scripts":{"postinstall":"x"}}"#, &none, false),
            (
                r#"{"main":"./dist/x.js","scripts":{"prepack":"x"}}"#,
                &none,
                true,
            ),
            (
                r#"{"main":"./dist/x.js","scripts":{"prepack":"x"}}"#,
                &built,
                false,
            ),
        ] {
            assert_eq!(
                checkout_needs_build(&manifest(json), has_file),
                needs,
                "{json}"
            );
        }
    }

    #[test]
    fn a_git_checkout_builds_only_under_a_source_or_repository_approval() {
        const SHA: &str = "0123456789abcdef0123456789abcdef01234567";
        let local = aube_lockfile::LocalSource::Git(aube_lockfile::GitSource {
            url: "https://github.com/acme/demo.git".to_string(),
            committish: None,
            resolved: SHA.to_string(),
            integrity: None,
            subpath: None,
        });
        let manifest = manifest(r#"{"name":"demo","version":"1.0.0","scripts":{"prepare":"x"}}"#);
        let decide = |rules: &[(&str, bool)]| {
            let map = rules
                .iter()
                .map(|(k, v)| (k.to_string(), aube_manifest::AllowBuildRaw::Bool(*v)))
                .collect();
            let (policy, warnings) = aube_scripts::BuildPolicy::from_config(&map, &[], &[], false);
            assert!(warnings.is_empty(), "{warnings:?}");
            checkout_build_allowed(Some(&policy), &local, "renamed", &manifest)
        };

        let exact = format!("demo@https://github.com/acme/demo.git#{SHA}");
        let pnpm_exact = format!("demo@git+https://github.com/acme/demo.git#{SHA}");
        let repository = "demo@git+https://github.com/acme/demo.git";
        let renamed = format!("renamed@https://github.com/acme/demo.git#{SHA}");
        for key in [exact.as_str(), &pnpm_exact, repository] {
            assert!(decide(&[(key, true)]).unwrap(), "{key} approves the build");
        }
        for rules in [
            &[("demo", false)][..],
            &[(repository, false)][..],
            &[("demo", false), (exact.as_str(), true)][..],
            &[("renamed", false), (exact.as_str(), true)][..],
            &[(renamed.as_str(), false), (exact.as_str(), true)][..],
        ] {
            assert!(!decide(rules).unwrap(), "{rules:?} denies the build");
        }
        assert!(
            checkout_build_allowed(
                Some(&aube_scripts::BuildPolicy::allow_all()),
                &local,
                "renamed",
                &manifest
            )
            .unwrap()
        );

        for rules in [
            &[][..],
            &[("demo", true)][..],
            &[("demo@1.0.0", true)][..],
            &[("*", true)][..],
            &[(renamed.as_str(), true)][..],
        ] {
            let err = decide(rules).unwrap_err();
            assert_eq!(
                err.code().map(|c| c.to_string()).as_deref(),
                Some(aube_codes::errors::ERR_AUBE_GIT_DEP_PREPARE_NOT_ALLOWED),
                "{rules:?} neither allows nor denies: {err:?}"
            );
            let help = err.help().map(|h| h.to_string()).unwrap_or_default();
            assert!(
                help.contains(&pnpm_exact),
                "the remedy names the key: {help}"
            );
        }
    }

    #[test]
    fn an_archive_path_exists_as_a_file_or_a_directory() {
        let index: aube_util::collections::FxMap<String, ()> =
            [("lib/index.js".to_string(), ())].into_iter().collect();
        for path in [
            "lib",
            "./lib",
            "lib/",
            "lib/./index.js",
            "lib/index.js",
            ".",
        ] {
            assert!(archive_has_path(&index, path), "{path} exists");
        }
        for path in ["li", "lib/other.js", "dist/index.js", "../lib/index.js"] {
            assert!(!archive_has_path(&index, path), "{path} is missing");
        }
    }

    #[test]
    fn publishing_scripts_run_with_hooks_unless_the_checkout_is_pnpm_or_yarn_berry() {
        const BERRY_LOCK: &str = "__metadata:\n  version: 8\n";
        let dir = tempfile::tempdir().unwrap();
        let hooks = |manifest_json: &str, lockfiles: &[(&str, &str)]| {
            for f in ["pnpm-lock.yaml", "yarn.lock", "package-lock.json"] {
                let _ = std::fs::remove_file(dir.path().join(f));
            }
            for (f, contents) in lockfiles {
                std::fs::write(dir.path().join(f), contents).unwrap();
            }
            runs_pre_post_hooks(dir.path(), &manifest(manifest_json))
        };
        assert!(hooks("{}", &[]), "npm by default");
        assert!(hooks(r#"{"packageManager":"npm@11.0.0"}"#, &[]));
        assert!(hooks(r#"{"packageManager":"yarn@1.22.22"}"#, &[]));
        assert!(!hooks(r#"{"packageManager":"yarn@4.5.0"}"#, &[]));
        assert!(hooks(
            r#"{"packageManager":"yarn@1.22.22+sha512.abc"}"#,
            &[]
        ));
        assert!(
            hooks(
                r#"{"devEngines":{"packageManager":{"name":"yarn","version":"<2"}}}"#,
                &[]
            ),
            "a range below 2 is Classic"
        );
        assert!(
            hooks(
                r#"{"devEngines":{"packageManager":{"name":"yarn","version":"^1 || ^4"}}}"#,
                &[]
            ),
            "a range still admitting 1.x is provisioned as Classic"
        );
        assert!(!hooks(
            r#"{"devEngines":{"packageManager":{"name":"yarn","version":">=2"}}}"#,
            &[]
        ));
        assert!(!hooks(r#"{"packageManager":"pnpm@10.0.0"}"#, &[]));
        assert!(!hooks("{}", &[("pnpm-lock.yaml", "")]));
        assert!(hooks("{}", &[("yarn.lock", "# yarn lockfile v1\n")]));
        assert!(
            !hooks("{}", &[("yarn.lock", BERRY_LOCK)]),
            "a Berry lockfile, no config"
        );
        assert!(
            !hooks(
                r#"{"packageManager":"yarn@1.22.22","devEngines":{"packageManager":{"name":"yarn","version":"4.9.2"}}}"#,
                &[("yarn.lock", BERRY_LOCK)]
            ),
            "devEngines outranks packageManager"
        );
    }
}
