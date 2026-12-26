use miette::miette;

pub(super) struct InstallLayoutConfig {
    pub(super) modules_dir_name: String,
    pub(super) aube_dir: std::path::PathBuf,
    /// Whether the install goes by a lockfile: the project's own, or the one kept for a
    /// project that has none.
    pub(super) lockfile_enabled: bool,
    /// Whether it is the kept one, which stands for no file of the project.
    pub(super) lockfile_kept: bool,
    pub(super) shared_workspace_lockfile: bool,
    pub(super) lockfile_only_effective: bool,
    pub(super) lockfile_include_tarball_url: bool,
}

pub(super) fn resolve_install_layout(
    cwd: &std::path::Path,
    settings_ctx: &aube_settings::ResolveCtx<'_>,
    lockfile_only: bool,
    strict_no_lockfile: bool,
) -> miette::Result<InstallLayoutConfig> {
    let modules_dir_name = aube_settings::resolved::modules_dir(settings_ctx);
    let aube_dir = super::super::resolve_virtual_store_dir(settings_ctx, cwd);

    let has_lockfile = aube_settings::resolved::lockfile(settings_ctx);
    let shared_workspace_lockfile = shares_lockfile(settings_ctx);
    let modules_dir_enabled = aube_settings::resolved::enable_modules_dir(settings_ctx);
    let lockfile_only_effective = lockfile_only || !modules_dir_enabled;

    validate_lockfile_mode(
        has_lockfile,
        modules_dir_enabled,
        lockfile_only,
        strict_no_lockfile,
    )?;

    let lockfile_kept = !has_lockfile && aube_lockfile::kept_lockfile_dir(cwd).is_some();
    let lockfile_enabled = has_lockfile || lockfile_kept;
    let lockfile_include_tarball_url =
        aube_settings::resolved::lockfile_include_tarball_url(settings_ctx);
    tracing::debug!(
        "lockfile: enabled={lockfile_enabled}, kept={lockfile_kept}, include-tarball-url={lockfile_include_tarball_url}"
    );

    Ok(InstallLayoutConfig {
        modules_dir_name,
        aube_dir,
        lockfile_enabled,
        lockfile_kept,
        shared_workspace_lockfile,
        lockfile_only_effective,
        lockfile_include_tarball_url,
    })
}

/// The directory `lockfileDir` names, which may not be there yet.
pub(crate) fn configured_lockfile_dir(
    cwd: &std::path::Path,
    settings_ctx: &aube_settings::ResolveCtx<'_>,
) -> Option<std::path::PathBuf> {
    aube_settings::resolved::lockfile_dir(settings_ctx)
        .map(|dir| aube_util::path::normalize_lexical(&cwd.join(dir)))
}

/// Whether the projects of a workspace have one lockfile. In pnpm `lockfileDir` names the one
/// for all of them, whatever `sharedWorkspaceLockfile` says.
pub(crate) fn shares_lockfile(ctx: &aube_settings::ResolveCtx<'_>) -> bool {
    aube_settings::resolved::shared_workspace_lockfile(ctx)
        || aube_settings::resolved::lockfile_dir(ctx).is_some()
}

/// Collapse persistent `enableModulesDir=false` onto lockfile-only mode and
/// reject combinations that would otherwise become confusing no-op installs.
fn validate_lockfile_mode(
    has_lockfile: bool,
    modules_dir_enabled: bool,
    lockfile_only: bool,
    strict_no_lockfile: bool,
) -> miette::Result<()> {
    if !has_lockfile && lockfile_only {
        return Err(miette!(
            "--lockfile-only is incompatible with lockfile=false; \
             remove one or the other"
        ));
    }
    if !has_lockfile && !modules_dir_enabled {
        return Err(miette!(
            "enableModulesDir=false is incompatible with lockfile=false; \
             remove one or the other"
        ));
    }
    if !has_lockfile && strict_no_lockfile {
        return Err(miette!(
            "--frozen-lockfile is incompatible with lockfile=false; \
             remove one or the other"
        ));
    }
    Ok(())
}
