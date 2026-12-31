//! What a clean install (`ci`) replaces.

use super::gvs::{KeepPaths, is_linked, remove_entry_except, remove_packages};
use super::link::OTHER_RECORDS;
use crate::commands::clean::is_managed_modules_entry;
use crate::diagnostic::IntoDiagnostic;
use miette::Context;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

/// The contents of the `node_modules` that a clean install fills anew.
///
/// They go right before the link phase, like a tree of the other virtual-store mode
/// ([`super::gvs::PendingModeReset`]). An install that fails up to there, for an outdated
/// lockfile, a missing patch, or a package that can't be downloaded, leaves the project
/// working. npm and pnpm compare the lockfile first and delete then, ahead of the
/// downloads.
#[derive(Default)]
pub(super) struct OldTree {
    entries: Vec<PathBuf>,
    /// Hidden folders of other tools, such as `.vite`. Only npm's `ci` removes them.
    foreign: Vec<PathBuf>,
    dirs: Vec<PathBuf>,
    is_whole: bool,
}

impl OldTree {
    /// Listed before the projects' scripts run, so that what a `preinstall` adds stays.
    ///
    /// Only the `selected` projects are cleaned, if the install doesn't link all of them.
    /// Their packages are in `aube_dir` together, so that stays even if the root is selected.
    pub(super) fn find<'a>(
        cwd: &Path,
        modules_dir_name: &str,
        aube_dir: &Path,
        importers: impl Iterator<Item = &'a str>,
        selected: Option<&BTreeSet<String>>,
    ) -> miette::Result<Self> {
        let mut found = Self {
            is_whole: selected.is_none(),
            ..Self::default()
        };
        for importer in importers {
            if selected.is_some_and(|selected| !selected.contains(importer)) {
                continue;
            }
            let project = super::importer_project_dir(cwd, importer);
            let dir = project.join(modules_dir_name);
            // `modulesDir` can name a folder that isn't the project's.
            let normalize = aube_util::path::normalize_lexical;
            let inside = normalize(&dir)
                .strip_prefix(normalize(&project))
                .is_ok_and(|rest| rest != Path::new(""));
            if inside {
                found
                    .list(&dir, aube_dir)
                    .into_diagnostic()
                    .wrap_err_with(|| format!("failed to read {}", dir.display()))?;
            }
        }
        Ok(found)
    }

    fn list(&mut self, dir: &Path, aube_dir: &Path) -> std::io::Result<()> {
        let holds_store = |path: &Path| aube_dir.starts_with(path);
        let metadata = match dir.symlink_metadata() {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(error),
        };
        // Where it is a link, the link goes and its target stays.
        if !metadata.is_dir() {
            if self.is_whole || !holds_store(dir) {
                self.entries.push(dir.to_path_buf());
            }
            return Ok(());
        }
        for entry in std::fs::read_dir(dir)? {
            let entry = entry?;
            let path = entry.path();
            if holds_store(&path) {
                if self.is_whole {
                    self.entries.push(path);
                }
            } else if is_managed_modules_entry(&entry.file_name())
                || OTHER_RECORDS.iter().any(|name| entry.file_name() == *name)
            {
                self.entries.push(path);
            } else {
                self.foreign.push(path);
            }
        }
        self.dirs.push(dir.to_path_buf());
        Ok(())
    }

    /// Whether `dir` goes with it.
    pub(super) fn holds(&self, dir: &Path) -> bool {
        self.entries.iter().any(|entry| dir.starts_with(entry))
    }

    pub(super) fn remove(
        mut self,
        cwd: &Path,
        aube_dir: &Path,
        keep: impl FnOnce() -> Vec<PathBuf>,
        lockfile: aube_lockfile::LockfileKind,
    ) -> miette::Result<()> {
        if lockfile.is_npm() {
            self.entries.append(&mut self.foreign);
        }
        if self.entries.is_empty() {
            return Ok(());
        }
        super::control::output(
            super::InstallOutputLevel::Info,
            None,
            "Removing existing node_modules...",
        );
        // First, or a process killed halfway leaves state that describes what is gone.
        if !is_linked(cwd, &crate::state::state_dir(cwd)) {
            crate::state::invalidate_state(cwd)
                .into_diagnostic()
                .wrap_err("failed to remove the install state")?;
        }
        let keep = KeepPaths::of(&keep());
        if self.holds(aube_dir) {
            remove_packages(cwd, aube_dir, &keep)?;
        }
        for entry in &self.entries {
            let removed = entry.symlink_metadata().and_then(|metadata| {
                let real = match (entry.parent(), entry.file_name()) {
                    (Some(parent), Some(name)) => std::fs::canonicalize(parent)?.join(name),
                    _ => entry.clone(),
                };
                remove_entry_except(entry, &real, metadata.file_type(), &keep)
            });
            match removed {
                // One of the project's scripts was faster.
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                removed => removed
                    .into_diagnostic()
                    .wrap_err_with(|| format!("failed to remove {}", entry.display()))?,
            }
        }
        for dir in &self.dirs {
            // Only an empty one goes, and none that is a mount point.
            let _ = std::fs::remove_dir(dir);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A folder that is a link loses the link and nothing behind it, one outside the project
    /// isn't touched, and a store inside the tree stays. The packages stay while only some
    /// projects are cleaned.
    #[test]
    fn what_is_not_the_projects_own_stays() {
        let root = tempfile::tempdir().unwrap();
        let at = |path: &str| root.path().join(path);
        for dir in [
            "elsewhere/kept",
            "elsewhere/.store/lib@1.0.0",
            "app/node_modules/lib",
            "app/node_modules/store/v1",
            "app/node_modules/.store/lib@1.0.0",
            "app/node_modules/.store/own/v1",
            "app/a",
            "outside/lib",
        ] {
            std::fs::create_dir_all(at(dir)).unwrap();
        }
        aube_linker::create_dir_link(&at("elsewhere"), &at("app/a/node_modules")).unwrap();
        let app = at("app");
        let stores = ["store/v1", ".store/own/v1"];
        let clean = |modules: &str, selected: Option<&BTreeSet<String>>, stores: &[&str]| {
            let store = app.join(modules).join(".store");
            let tree = OldTree::find(&app, modules, &store, [".", "a"].into_iter(), selected);
            let stores = stores.iter().map(|dir| at("app/node_modules").join(dir));
            let keep = || stores.collect();
            let lockfile = aube_lockfile::LockfileKind::Pnpm;
            tree.unwrap().remove(&app, &store, keep, lockfile).unwrap();
        };

        clean("../outside", None, &stores);
        assert!(at("outside/lib").exists());
        assert!(at("app/node_modules/lib").exists());

        let a = BTreeSet::from(["a".to_string()]);
        clean("node_modules", Some(&a), &stores);
        assert!(at("app/a/node_modules").symlink_metadata().is_err());
        assert!(at("elsewhere/kept").exists());
        assert!(at("app/node_modules/.store/lib@1.0.0").exists());

        clean("node_modules", None, &stores);
        assert!(!at("app/node_modules/lib").exists());
        assert!(!at("app/node_modules/.store/lib@1.0.0").exists());
        assert!(at("app/node_modules/store/v1").exists());
        assert!(at("app/node_modules/.store/own/v1").exists());

        std::fs::remove_dir_all(at("app/node_modules")).unwrap();
        aube_linker::create_dir_link(&at("elsewhere"), &at("app/node_modules")).unwrap();
        let state = crate::state::state_dir(&app);
        std::fs::create_dir_all(&state).unwrap();
        clean("node_modules", None, &[]);
        assert!(at("app/node_modules").symlink_metadata().is_err());
        assert!(at("elsewhere/.store/lib@1.0.0").exists());
        assert!(at("elsewhere").join(state.file_name().unwrap()).exists());
    }
}
