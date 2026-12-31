use super::{AddArgs, run};
use crate::diagnostic::IntoDiagnostic;
use miette::Context;
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};

pub(super) struct GlobalAddOptions {
    pub(super) allow_build: Vec<String>,
    pub(super) allow_similar_name: bool,
    pub(super) allow_new_name: bool,
    pub(super) allow_low_downloads: bool,
    pub(super) dangerously_allow_all_builds: Option<bool>,
    pub(super) deny_build: Vec<String>,
    pub(super) cache: crate::cli_args::OfflineArgs,
    /// An explicitly named pnpmfile survives the hop into the throwaway
    /// global install dir. Only the cwd-DEFAULT discovery is meaningless
    /// there — a path the user named is a path the user meant, and pnpm
    /// carries its install options onto the global add unchanged.
    ///
    /// Absolute by the time they arrive: `run_global_inner` chdirs, so a
    /// relative path resolved after the hop would name a file inside the
    /// temporary directory instead of one beside the user's project.
    pub(super) pnpmfile: Option<std::path::PathBuf>,
    pub(super) global_pnpmfile: Option<std::path::PathBuf>,
    pub(super) ignore_pnpmfile: Option<bool>,
    pub(super) ignore_scripts: Option<bool>,
}

/// `aube add -g <pkg>...` — install into an isolated global install dir
/// and symlink the resulting binaries into the global bin dir.
///
/// The project-local `run` path assumes a `package.json` in the cwd. The
/// global path deliberately does *not* — it creates a fresh install dir
/// under `<pkg_dir>/<pid>-<ts>`, writes a minimal `package.json` so the
/// normal install pipeline has something to resolve against, chdirs into
/// it, and then re-enters `run` with the local flow. After the install
/// lands we scan the install dir's `node_modules/.bin/` and symlink each
/// bin into `<bin_dir>`.
///
/// The freshly-created install dir is cleaned up if *any* step after
/// creation fails — inner install, manifest re-read, hash pointer, or
/// bin linking. Without this guard every failed `add -g` would leak a
/// subdir that `scan_packages` ignores (no hash symlink) but disk space
/// keeps.
pub(super) async fn run_global(
    packages: &[String],
    options: GlobalAddOptions,
    lockfile: crate::cli_args::HiddenLockfileArgs,
    network: crate::cli_args::NetworkArgs,
    virtual_store: crate::cli_args::VirtualStoreArgs,
) -> miette::Result<()> {
    use crate::commands::global;

    let mut layout = global::GlobalLayout::resolve_for_write()?;
    let install_dir_raw = global::create_install_dir(&layout.pkg_dir)?;

    // Canonicalize both the install dir and the layout's pkg dir so the
    // comparisons downstream (`find_package`, `remove_package`) see the
    // same form regardless of filesystem-level symlinks. On macOS the
    // default temp dir `/var/folders/...` is itself a symlink to
    // `/private/var/folders/...`, and `scan_packages` always canonicalizes
    // the hash-symlink targets — so without normalizing our side the
    // `!=` / `starts_with` checks all come out wrong and we either leak
    // orphan install dirs or leave duplicate hash pointers behind.
    // Use `dirs::canonicalize` (not `std::fs::canonicalize`) so the
    // result on Windows is a plain drive path, not the `\\?\C:\…`
    // verbatim form. `create_bin_link` later concatenates this dir
    // into the relative bin-shim target via `%~dp0\{rel}`; a verbatim
    // prefix in `{rel}` produces a path neither `cmd.exe` nor Node can
    // resolve and surfaces as `Cannot find module '<bin>\?\<target>'`.
    let install_dir = crate::dirs::canonicalize(&install_dir_raw)
        .into_diagnostic()
        .wrap_err_with(|| {
            format!(
                "failed to canonicalize install dir {}",
                install_dir_raw.display()
            )
        })?;
    if let Ok(canon) = crate::dirs::canonicalize(&layout.pkg_dir) {
        layout.pkg_dir = canon;
    }

    // Everything from here until the final `Ok(())` must run under a
    // cleanup guard so a mid-flight failure doesn't leave an orphan dir,
    // a dangling hash pointer, or a command that points into either.
    let before = hash_pointers(&layout.pkg_dir);
    let mut replaced_bins = Vec::new();
    let result = run_global_inner(
        packages,
        options,
        &layout,
        &install_dir,
        lockfile,
        network,
        virtual_store,
        &mut replaced_bins,
    )
    .await;
    if result.is_err() {
        roll_back(&layout.pkg_dir, &install_dir, &before, &replaced_bins);
    }
    result
}

/// Every hash pointer in `pkg_dir` with the install dir it resolves to, through
/// `dirs::canonicalize` like `install_dir` itself so the two compare equal.
fn hash_pointers(pkg_dir: &Path) -> HashMap<PathBuf, PathBuf> {
    std::fs::read_dir(pkg_dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_symlink()))
        .filter_map(|entry| {
            let target = crate::dirs::canonicalize(&entry.path()).ok()?;
            Some((entry.path(), target))
        })
        .collect()
}

/// Undo a global install that failed part way. A command or a pointer it took
/// over goes back to the install it named before, which is still on disk, and a
/// new one goes. One that another install has taken since stays.
fn roll_back(
    pkg_dir: &Path,
    install_dir: &Path,
    before: &HashMap<PathBuf, PathBuf>,
    replaced_bins: &[aube_linker::SavedBinShim],
) {
    // Latest first: two packages of one install can provide the same command.
    for bin in replaced_bins.iter().rev() {
        bin.restore();
    }
    for (pointer, target) in hash_pointers(pkg_dir) {
        if target != install_dir {
            continue;
        }
        let _ = match before.get(&pointer) {
            Some(previous) => crate::commands::symlink_dir(previous, &pointer),
            None => crate::commands::remove_existing(&pointer),
        };
    }
    // Last: a pointer whose target is gone no longer resolves to it.
    let _ = std::fs::remove_dir_all(install_dir);
}

#[allow(clippy::too_many_arguments)]
async fn run_global_inner(
    packages: &[String],
    options: GlobalAddOptions,
    layout: &crate::commands::global::GlobalLayout,
    install_dir: &std::path::Path,
    lockfile: crate::cli_args::HiddenLockfileArgs,
    network: crate::cli_args::NetworkArgs,
    virtual_store: crate::cli_args::VirtualStoreArgs,
    replaced_bins: &mut Vec<aube_linker::SavedBinShim>,
) -> miette::Result<()> {
    use crate::commands::global;
    let GlobalAddOptions {
        allow_build,
        allow_similar_name,
        allow_new_name,
        allow_low_downloads,
        cache,
        dangerously_allow_all_builds,
        deny_build,
        pnpmfile,
        global_pnpmfile,
        ignore_pnpmfile,
        ignore_scripts,
    } = options;

    // Seed a minimal package.json so the resolver has a project to work
    // against. We never persist metadata beyond this; the install dir is
    // throwaway and lives only to host `node_modules/`.
    let seed = serde_json::json!({
        "name": "aube-global",
        "version": "0.0.0",
        "private": true,
    });
    let seed_str = serde_json::to_string_pretty(&seed)
        .into_diagnostic()
        .wrap_err("failed to serialize seed package.json")?;
    aube_util::fs_atomic::atomic_write(
        &install_dir.join("package.json"),
        format!("{seed_str}\n").as_bytes(),
    )
    .into_diagnostic()
    .wrap_err("failed to write seed package.json")?;

    // chdir into the install dir before anything reads `dirs::cwd()` so
    // the whole install pipeline targets the fresh directory. See the
    // invariant note on `run_global` above — this works only because
    // nothing upstream has called `dirs::cwd()` yet.
    std::env::set_current_dir(install_dir)
        .into_diagnostic()
        .wrap_err_with(|| format!("failed to chdir into {}", install_dir.display()))?;
    crate::dirs::set_cwd(install_dir)?;

    // Build registry map before the inner `run` takes its own view of
    // the config — we need it for the cache key hash.
    let npm_config = aube_registry::config::NpmConfig::load(install_dir);
    let mut registries: BTreeMap<String, String> = BTreeMap::new();
    registries.insert("default".to_string(), npm_config.registry.clone());
    for (scope, url) in &npm_config.scoped_registries {
        registries.insert(scope.clone(), url.clone());
    }

    // Re-enter the local add path inside the throwaway project. As with
    // `pnpm add -g`, the resolved version is saved without the save prefix,
    // so the synthetic manifest has a `^` only if the command had one.
    let inner = AddArgs {
        packages: packages.to_vec(),
        save_dev: false,
        save_exact: true,
        no_save_exact: false,
        save_prefix: None,
        tilde: false,
        global: false,
        save_optional: false,
        save_prod: false,
        ignore_scripts,
        no_save: false,
        save_peer: false,
        save_types: false,
        // A global add never follows a project's `saveTypes`.
        no_save_types: true,
        save_workspace_protocol: false,
        no_save_workspace_protocol: false,
        // The throwaway install dir is never a workspace root, but
        // `run_global_inner` is the one place in aube that chdirs
        // after startup — if a future refactor reads `dirs::cwd()`
        // before command dispatch the synthetic `AddArgs` could end
        // up being evaluated against the *caller's* cwd. Opting out
        // of the check here keeps `aube add -g` robust against that
        // regression without relying on the chdir-ordering invariant.
        ignore_workspace_root_check: true,
        // Global installs always link into the global store; a
        // lockfile-only global add makes no sense, so the synthetic
        // inner add never sets it.
        lockfile_only: false,
        prod: false,
        // Already absolutised against the caller's cwd (see
        // `GlobalAddOptions`); the throwaway dir has no default pnpmfile
        // of its own, so only an explicitly named one can apply here.
        pnpmfile,
        global_pnpmfile,
        ignore_pnpmfile,
        workspace: false,
        workspace_root: false,
        save_catalog: false,
        save_catalog_name: None,
        // Forward `--allow-build=<pkg>` flags from the outer invocation:
        // the inner `run()` writes them to the throwaway install dir's
        // `package.json#aube.allowBuilds` (no workspace yaml exists
        // there) before lifecycle scripts run, matching pnpm's
        // `pnpm add -g --allow-build=<pkg>` behavior. Without this the
        // outer flag is silently dropped — under `strictDepBuilds=true`
        // the install then errors with "must be reviewed before
        // install" even when the user explicitly approved the dep
        // (see Discussion #617).
        allow_build,
        dangerously_allow_all_builds: dangerously_allow_all_builds == Some(true),
        no_dangerously_allow_all_builds: dangerously_allow_all_builds == Some(false),
        // Same contract as `allow_build`, but force-denies matching
        // packages so global installs can satisfy `strictDepBuilds=true`
        // while keeping selected lifecycle scripts skipped.
        deny_build,
        // The synthetic inner `run()` is the one that actually fires
        // the supply-chain gate (`add` only checks once, in the main
        // path). Forward the outer caller's overrides through so
        // `aube add -g --allow-similar-name <pkg>` skips the prompt as
        // expected.
        allow_similar_name,
        allow_new_name,
        allow_low_downloads,
        // Propagate the outer caller's flag groups through so the inner
        // run()'s `install_overrides()` calls reset the global slots to the
        // same values rather than wiping them — `set_registry_override`
        // backs an RwLock that always overwrites, unlike the OnceLock
        // siblings, so a `Default` here would silently drop `--registry`.
        cache,
        lockfile,
        network,
        virtual_store,
    };
    Box::pin(run(
        inner,
        aube_workspace::selector::EffectiveFilter::default(),
    ))
    .await?;

    // Re-read the install dir's package.json to get the resolved alias
    // list. Anything in `dependencies` at this point was added by the
    // inner run; we stamp a hash pointer on that set.
    let manifest_json: serde_json::Value =
        aube_util::package_json::load(install_dir.join("package.json"))
            .into_diagnostic()
            .wrap_err("failed to re-read install dir package.json")?;
    let aliases: Vec<String> = manifest_json
        .get("dependencies")
        .and_then(|d| d.as_object())
        .map(|m| m.keys().cloned().collect())
        .unwrap_or_default();

    // Commit the new install *before* tearing down any prior ones. If
    // the hash pointer or bin-link step fails, the outer cleanup guard
    // still wipes the new install dir, but the user's previous global
    // install is untouched — they're never left without a working copy.
    // Capture every prior install whose pointer (or aliases) overlaps
    // the new one *before* we touch the filesystem. We can't scan for
    // priors after the new pointer lands, because the overwrite loses
    // the previous target — `find_package` would return our fresh
    // install instead. Two kinds of prior matter:
    //
    // 1. The install a same-hash pointer used to point at (the caller
    //    re-ran `add -g` with the exact same alias set).
    // 2. Installs that own one of the new aliases under a *different*
    //    hash (alias set grew/shrank).
    let hash = global::cache_key(&aliases, &registries);
    let hash_ptr = global::hash_link(&layout.pkg_dir, &hash);
    let mut priors: Vec<global::GlobalPackageInfo> = Vec::new();
    // `dirs::canonicalize` for the same Windows-prefix reason as above —
    // we compare against `install_dir`, which is itself stripped.
    if let Ok(existing_target) = crate::dirs::canonicalize(&hash_ptr)
        && existing_target != install_dir
    {
        priors.extend(
            global::scan_packages(&layout.pkg_dir)
                .into_iter()
                .filter(|p| p.install_dir == existing_target),
        );
    }
    for alias in &aliases {
        if let Some(existing) = global::find_package(&layout.pkg_dir, alias)
            && existing.install_dir != install_dir
            && existing.hash != hash
            && !priors.iter().any(|p| p.hash == existing.hash)
        {
            priors.push(existing);
        }
    }

    let prior_bins: Vec<global::OwnedBin> = priors
        .iter()
        .flat_map(|prior| global::owned_bins(&prior.install_dir, &prior.aliases))
        .collect();

    // Commit the new install *before* tearing down the priors. If the
    // hash pointer or bin-link step fails, the outer cleanup guard
    // wipes the new install dir but the priors survive — users never
    // end up with no working copy.
    crate::commands::symlink_dir(install_dir, &hash_ptr)?;
    // Honor extendNodePath / preferSymlinkedExecutables for global bins too —
    // settings resolved from the user's `.npmrc` via the normal cwd-walking
    // chain starting at the throwaway install dir, which lives under
    // `~/.aube/global/` and will still pick up the user-level `.npmrc`.
    // `hidden_modules_dir = None`: the global install lays packages out
    // at `<install>/node_modules/<name>` (hoisted shape, no `.aube/`
    // store), so the bin's `$basedir/..` already lands the resolver on
    // every transitive — no second NODE_PATH entry needed.
    let shim_opts =
        crate::commands::with_settings_ctx(install_dir, |ctx| aube_linker::BinShimOptions {
            extend_node_path: aube_settings::resolved::extend_node_path(ctx),
            prefer_symlinked_executables: aube_settings::resolved::prefer_symlinked_executables(
                ctx,
            ),
            hidden_modules_dir: None,
        });
    let linked = global::link_bins(
        install_dir,
        &layout.bin_dir,
        &layout.pkg_dir,
        &aliases,
        shim_opts,
        &prior_bins,
        replaced_bins,
    )?;

    // Now safe to drop priors. Errors here are non-fatal — the new
    // install is already live — but we still surface them so the user
    // knows they have leftover state.
    //
    // If a prior shares the new hash, its pointer is already pointing
    // at the *new* install dir (we overwrote it a few lines up). Deleting
    // the pointer in that case would break the live install, so we only
    // wipe the prior's physical dir + bins.
    // A prior sharing a package+version with the new install resolves to the
    // same content-store path, so its recorded bin targets still match the
    // links `link_bins` wrote a moment ago. Excluding what we just linked is
    // what stops the teardown from deleting the live install's own bins.
    let linked_set: std::collections::BTreeSet<&str> = linked.iter().map(String::as_str).collect();
    for prior in &priors {
        let res = if prior.hash == hash {
            let bins: Vec<global::OwnedBin> =
                global::owned_bins(&prior.install_dir, &prior.aliases)
                    .into_iter()
                    .filter(|bin| !linked_set.contains(bin.name.as_str()))
                    .collect();
            global::unlink_bins(&prior.install_dir, &layout.bin_dir, &bins);
            std::fs::remove_dir_all(&prior.install_dir)
                .or_else(|e| {
                    if e.kind() == std::io::ErrorKind::NotFound {
                        Ok(())
                    } else {
                        Err(e)
                    }
                })
                .map_err(|e| {
                    miette::miette!(
                        code = aube_codes::errors::ERR_AUBE_REMOVE_PRIOR_INSTALL_DIR,
                        "failed to remove prior install dir: {e}"
                    )
                })
        } else {
            global::remove_package(prior, layout, &linked_set)
        };
        if let Err(e) = res {
            eprintln!("warning: failed to remove prior global install: {e}");
        }
    }

    if !linked.is_empty() {
        eprintln!(
            "Linked {} into {}",
            pluralizer::pluralize("bin", linked.len() as isize, true),
            layout.bin_dir.display()
        );
        // Whether the bin dir is on PATH — and what to do when it is not — is
        // deliberately NOT reported here. A host that wires PATH itself would
        // otherwise print a remediation immediately before announcing it had
        // already applied it. `global::dir_is_on_path` is public so the host
        // owns that decision and emits exactly one message.
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::symlink_dir;

    #[test]
    fn a_failed_global_install_gives_back_the_pointers_it_took() {
        let dir = tempfile::tempdir().unwrap();
        let pkg_dir = crate::dirs::canonicalize(dir.path()).unwrap();
        let install = |name: &str| {
            let install_dir = pkg_dir.join(name);
            std::fs::create_dir(&install_dir).unwrap();
            install_dir
        };
        let (previous, other, failed) = (install("1-1"), install("2-2"), install("3-3"));
        let pointer = |name: &str| pkg_dir.join(name);
        symlink_dir(&previous, &pointer("reinstalled")).unwrap();
        symlink_dir(&other, &pointer("unrelated")).unwrap();
        let before = hash_pointers(&pkg_dir);
        symlink_dir(&failed, &pointer("reinstalled")).unwrap();
        symlink_dir(&failed, &pointer("new")).unwrap();

        roll_back(&pkg_dir, &failed, &before, &[]);

        assert_eq!(
            hash_pointers(&pkg_dir),
            HashMap::from([
                (pointer("reinstalled"), previous),
                (pointer("unrelated"), other),
            ])
        );
        assert!(pointer("new").symlink_metadata().is_err());
        assert!(!failed.exists());
    }

    #[test]
    fn a_failed_global_install_gives_back_the_commands_it_took() {
        let shapes: &[Option<bool>] = if cfg!(windows) {
            &[None]
        } else {
            &[None, Some(false)]
        };
        for &prefer_symlinked_executables in shapes {
            let dir = tempfile::tempdir().unwrap();
            let root = crate::dirs::canonicalize(dir.path()).unwrap();
            let (pkg_dir, bin_dir) = (root.join("global"), root.join("bin"));
            let install = |name: &str, bin: serde_json::Value| {
                let install_dir = pkg_dir.join(name);
                let package = install_dir.join("node_modules/tool");
                std::fs::create_dir_all(&package).unwrap();
                std::fs::write(package.join("cli.js"), "#!/usr/bin/env node\n").unwrap();
                let manifest = serde_json::json!({ "name": "tool", "bin": bin });
                std::fs::write(package.join("package.json"), manifest.to_string()).unwrap();
                install_dir
            };
            let link = |install_dir: &Path, replaced: &mut Vec<_>| {
                let opts = aube_linker::BinShimOptions {
                    prefer_symlinked_executables,
                    ..Default::default()
                };
                let aliases = ["tool".to_string()];
                crate::commands::global::link_bins(
                    install_dir,
                    &bin_dir,
                    &pkg_dir,
                    &aliases,
                    opts,
                    &[],
                    replaced,
                )
            };
            // Each entry as its link target, or its contents.
            let commands = || -> BTreeMap<PathBuf, Vec<u8>> {
                std::fs::read_dir(&bin_dir)
                    .unwrap()
                    .map(|entry| {
                        let path = entry.unwrap().path();
                        let runs = match std::fs::read_link(&path) {
                            Ok(target) => target.into_os_string().into_encoded_bytes(),
                            Err(_) => std::fs::read(&path).unwrap(),
                        };
                        (path, runs)
                    })
                    .collect()
            };

            let previous = install("1-1", serde_json::json!({ "tool": "cli.js" }));
            link(&previous, &mut Vec::new()).unwrap();
            // A file where the last command needs a directory.
            std::fs::write(bin_dir.join("@blocked"), "").unwrap();
            let before = commands();

            let failed = install(
                "2-2",
                serde_json::json!({ "tool": "cli.js", "new": "cli.js", "@blocked/tool": "cli.js" }),
            );
            let mut replaced = Vec::new();
            link(&failed, &mut replaced).unwrap_err();
            let taken = commands();
            assert_ne!(
                taken.get(&bin_dir.join("tool")),
                before.get(&bin_dir.join("tool"))
            );
            assert!(taken.contains_key(&bin_dir.join("new")));

            roll_back(&pkg_dir, &failed, &HashMap::new(), &replaced);

            assert_eq!(commands(), before);

            let mut replaced = Vec::new();
            let failed = install(
                "3-3",
                serde_json::json!({ "tool": "cli.js", "new": "cli.js", "@blocked/tool": "cli.js" }),
            );
            link(&failed, &mut replaced).unwrap_err();
            let other = install("4-4", serde_json::json!({ "tool": "cli.js" }));
            link(&other, &mut Vec::new()).unwrap();
            let mut expected = commands();
            expected.retain(|path, _| path.file_stem() != Some("new".as_ref()));
            assert_ne!(expected, before);

            roll_back(&pkg_dir, &failed, &HashMap::new(), &replaced);

            assert_eq!(commands(), expected, "another install took `tool` since");
        }
    }
}
