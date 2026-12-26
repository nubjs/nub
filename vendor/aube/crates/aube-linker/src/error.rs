use aube_lockfile::LockedPackage;
use std::path::{Path, PathBuf};

#[derive(Debug, thiserror::Error, miette::Diagnostic)]
pub enum Error {
    #[error("I/O error at {0}: {1}")]
    Io(PathBuf, std::io::Error),
    #[error("file error: {0}")]
    Xx(String),
    #[error("failed to replace the old copy of `{package}` at {}: {error}", path.display())]
    #[diagnostic(code(ERR_AUBE_LINK_FAILED))]
    NotReplaced {
        package: String,
        path: PathBuf,
        error: std::io::Error,
        #[help]
        help: Option<String>,
    },
    #[error("failed to link {0} -> {1}: {2}")]
    #[diagnostic(code(ERR_AUBE_LINK_FAILED))]
    Link(PathBuf, PathBuf, String),
    #[error(
        "`{name}` can only be installed as a link to {}, and links don't work in this folder",
        target.display()
    )]
    #[diagnostic(
        code(ERR_AUBE_FOLDER_LINKS_UNSUPPORTED),
        help("Move the project to a local disk whose file system has links.")
    )]
    NoFolderLinks { name: String, target: PathBuf },
    #[error("failed to apply patch for {0}: {1}")]
    #[diagnostic(code(ERR_AUBE_PATCH_FAILED))]
    Patch(String, String),
    #[error(
        "internal: missing package index for {0} — caller skipped `load_index` but the package wasn't already materialized"
    )]
    #[diagnostic(code(ERR_AUBE_MISSING_PACKAGE_INDEX))]
    MissingPackageIndex(String),
    #[error("refusing to materialize unsafe index key: {0:?}")]
    #[diagnostic(code(ERR_AUBE_UNSAFE_INDEX_KEY))]
    UnsafeIndexKey(String),
    #[error("refusing to create node_modules entry for unsafe package name: {0:?}")]
    #[diagnostic(code(ERR_AUBE_UNSAFE_PACKAGE_NAME))]
    UnsafePackageName(String),
    #[error("refusing to use a modules directory that is not inside the project: {0}")]
    #[diagnostic(code(ERR_AUBE_UNSAFE_MODULES_DIR))]
    UnsafeModulesDir(PathBuf),
    #[error(
        "cached package index references a missing CAS shard at {store_path} (file: {rel_path:?}). The store and its index cache are out of sync — rerun the install to re-fetch the tarball."
    )]
    #[diagnostic(code(ERR_AUBE_MISSING_STORE_FILE))]
    MissingStoreFile {
        store_path: PathBuf,
        rel_path: String,
    },
}

impl Error {
    pub(crate) fn not_replaced(
        package: &LockedPackage,
        path: &Path,
        error: std::io::Error,
    ) -> Self {
        Self::NotReplaced {
            package: package.spec_key(),
            path: path.to_path_buf(),
            help: still_open_help(&error),
            error,
        }
    }
}

/// What helps where a package can't be moved or deleted because a program uses it. Only
/// Windows refuses that.
pub fn still_open_help(error: &std::io::Error) -> Option<String> {
    aube_util::fs_atomic::is_windows_file_lock(error).then(|| {
        "A program still has this folder or a file in it open, such as a dev server, an editor, \
         or a terminal. Close it and run the install again."
            .to_string()
    })
}
