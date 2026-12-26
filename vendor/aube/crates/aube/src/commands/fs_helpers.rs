use crate::diagnostic::IntoDiagnostic;
use miette::Context;

/// Format the resolved `virtualStoreDir` as a display-ready prefix for
/// `aube list --long` and `aube why --long`, ending with a path
/// separator so callers can concatenate an encoded `dep_path`
/// filename. When `aube_dir` is a subdirectory of `ref_dir` the result
/// is relative (`./node_modules/.aube/`), matching the historical
/// output. For overrides that sit above or outside `ref_dir` (custom
/// `virtualStoreDir` like `~/.my-store/project` or `.vstore-out`) the
/// absolute path is returned so users can still find where packages
/// actually live — `../../../...` would be technically correct but
/// hard to paste into a shell.
pub(crate) fn format_virtual_store_display_prefix(
    aube_dir: &std::path::Path,
    ref_dir: &std::path::Path,
) -> String {
    if let Some(rel) = pathdiff::diff_paths(aube_dir, ref_dir)
        && !rel.as_os_str().is_empty()
        && !rel
            .components()
            .any(|c| matches!(c, std::path::Component::ParentDir))
    {
        return format!("./{}/", rel.display());
    }
    format!("{}/", aube_dir.display())
}

/// Remove an existing file/dir/symlink at the given path, if present. A link
/// goes alone, its target untouched.
pub(crate) fn remove_existing(path: &std::path::Path) -> miette::Result<()> {
    let Ok(metadata) = path.symlink_metadata() else {
        return Ok(());
    };
    if metadata.is_dir() {
        std::fs::remove_dir_all(path)
    } else {
        aube_util::fs::remove_link(path)
    }
    .into_diagnostic()
    .wrap_err_with(|| format!("failed to remove {}", path.display()))
}

/// Remove the directory link at `path` without touching its target, and refuse
/// anything that is not a link.
pub(crate) fn remove_dir_link(path: &std::path::Path) -> miette::Result<()> {
    let metadata = path
        .symlink_metadata()
        .into_diagnostic()
        .wrap_err_with(|| format!("failed to read {}", path.display()))?;
    if !metadata.file_type().is_symlink() {
        return Err(miette::miette!(
            "{} is not a link; refusing to remove it",
            path.display()
        ));
    }
    aube_util::fs::remove_link(path)
        .into_diagnostic()
        .wrap_err_with(|| format!("failed to remove {}", path.display()))
}

/// Refuse a package name that is not `name` or `@scope/name` before it is
/// joined onto a links or `node_modules` directory: a name from a manifest or
/// the command line must not reach a path outside it.
pub(crate) fn validate_link_name(name: &str) -> miette::Result<()> {
    aube_linker::validate_package_link_name(name).map_err(miette::Report::new)
}

/// Make `dst` a directory link (symlink on Unix, NTFS junction on Windows) to
/// `src`, over whatever is there. An old link goes only once the new one can
/// take its place: a global install without its pointer, or a package without
/// its registration, is lost to every later command.
pub(crate) fn symlink_dir(src: &std::path::Path, dst: &std::path::Path) -> miette::Result<()> {
    if aube_util::fs::is_real_dir(dst) {
        remove_existing(dst)?;
    }
    aube_linker::create_dir_link(src, dst)
        .into_diagnostic()
        .wrap_err_with(|| format!("failed to link {}", dst.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn removes_a_symlink_pointing_at_a_populated_directory_without_touching_target() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("target");
        std::fs::create_dir(&target).unwrap();
        let canary = target.join("keep.txt");
        std::fs::write(&canary, b"keep me").unwrap();

        let link = dir.path().join("link");
        symlink_dir(&target, &link).unwrap();

        // Every caller's link test, so it must hold for a Windows junction.
        assert!(link.symlink_metadata().unwrap().file_type().is_symlink());
        remove_existing(&link).unwrap();
        assert!(!link.exists());
        assert!(
            canary.exists(),
            "remove_existing must not recurse into the symlink's target"
        );
    }

    #[test]
    fn remove_dir_link_removes_only_the_link_and_refuses_a_directory() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("target");
        std::fs::create_dir(&target).unwrap();
        std::fs::write(target.join("keep.txt"), b"keep me").unwrap();
        let link = dir.path().join("link");
        symlink_dir(&target, &link).unwrap();

        assert!(remove_dir_link(&target).is_err());
        assert!(target.join("keep.txt").exists());
        remove_dir_link(&link).unwrap();
        assert!(link.symlink_metadata().is_err());
        assert!(target.join("keep.txt").exists());
    }

    #[test]
    fn missing_path_is_a_noop() {
        let dir = tempfile::tempdir().unwrap();
        remove_existing(&dir.path().join("does-not-exist")).unwrap();
    }
}
