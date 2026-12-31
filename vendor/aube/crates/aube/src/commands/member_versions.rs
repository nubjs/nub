//! The projects of a workspace, for the commands that save one as a dependency.

use miette::miette;
use std::collections::HashMap;
use std::path::Path;

/// Their versions by name. Unlike [`aube_workspace::Members`], it says which have none.
#[derive(Default)]
pub(super) struct MemberVersions(HashMap<String, Option<String>>);

impl MemberVersions {
    /// Those of the workspace around `cwd`. None outside of one or when discovery fails: a
    /// partial workspace is no reason to fail here.
    pub(super) fn of(cwd: &Path) -> Self {
        let workspace_root = match crate::dirs::find_workspace_yaml_root(cwd)
            .or_else(|| crate::dirs::find_workspace_root(cwd))
        {
            Some(root) => root,
            None => return Self::default(),
        };
        let mut out = HashMap::new();
        let dirs = match aube_workspace::find_workspace_packages(&workspace_root) {
            Ok(d) => d,
            Err(_) => return Self(out),
        };
        for dir in dirs {
            let Ok(pkg) = aube_manifest::PackageJson::from_path(&dir.join("package.json")) else {
                continue;
            };
            if let Some(name) = pkg.name {
                out.insert(name, pkg.version);
            }
        }
        Self(out)
    }

    /// The same for `--workspace`.
    pub(super) fn required(cwd: &Path) -> miette::Result<Self> {
        ensure_workspace(cwd)?;
        Ok(Self::of(cwd))
    }

    pub(super) fn has(&self, name: &str) -> bool {
        self.0.contains_key(name)
    }

    /// `None` is for a project whose `package.json` has no version.
    pub(super) fn version_of(&self, name: &str) -> miette::Result<Option<&str>> {
        let version = self.0.get(name).ok_or_else(|| self.not_found(name))?;
        Ok(version.as_deref())
    }

    pub(super) fn not_found(&self, name: &str) -> miette::Report {
        miette!(
            code = aube_codes::errors::ERR_AUBE_WORKSPACE_PKG_NOT_FOUND,
            help = "`--workspace` and `workspace:` take packages from the workspace alone. \
                    To change the `package.json` of the workspace's root, use `-w` or \
                    `--workspace-root`.",
            "no project of the workspace is named {name}"
        )
    }
}

/// Refuse `--workspace` where `cwd` is in none.
pub(super) fn ensure_workspace(cwd: &Path) -> miette::Result<()> {
    match crate::dirs::find_workspace_root(cwd) {
        Some(_) => Ok(()),
        None => Err(miette!("--workspace only works inside a workspace")),
    }
}
