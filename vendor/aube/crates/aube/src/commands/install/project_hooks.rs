//! The scripts of the projects themselves, which `install` and `rebuild` run once the
//! packages are linked and built.

use super::ProjectStages;
use super::bin_linking::{is_built, unbuilt_links};
use super::lifecycle::run_importer_lifecycle;
use super::workspace::importer_project_dir;
use crate::commands::LifecycleScripts;
use crate::commands::inject::ProjectCopies;
use crate::diagnostic::IntoDiagnostic;
use crate::state;
use aube_manifest::PackageJson;
use aube_scripts::LifecycleHook;
use miette::Context;
use std::collections::BTreeSet;

pub(crate) struct ProjectHooks<'a> {
    pub(crate) scripts: LifecycleScripts,
    pub(crate) stages: ProjectStages,
    pub(crate) include_dev: bool,
    /// The root's `preinstall` ran before resolution (install step 1b), so it is not run
    /// a second time.
    pub(crate) root_preinstall_ran_early: bool,
    pub(crate) has_workspace: bool,
    pub(crate) modules_dir_name: &'a str,
    /// The linked tree, whose copies of a project get what its scripts build.
    pub(crate) copies: ProjectCopies<'a>,
}

impl ProjectHooks<'_> {
    /// Run the scripts of `projects`, one project at a time in the given (dependency) order,
    /// a linearization of pnpm's topological scheduling. npm's `install` takes the root
    /// after the linked members, and its `rebuild` before them. One that exits non-zero
    /// fails the run at once, as in pnpm.
    ///
    /// With scripts off, this records the projects that have any instead, for `rebuild` to
    /// make up for. One stays recorded until all that an install runs for it have run.
    pub(crate) async fn run(
        &self,
        projects: &[(String, PackageJson)],
        relink_bins: impl Fn() -> miette::Result<()>,
    ) -> miette::Result<()> {
        if self.scripts.in_project_script() {
            return Ok(());
        }
        let root_dir = self.copies.root_dir;
        let mut skipped = state::read_skipped_hooks(root_dir);
        let record = |skipped: &BTreeSet<String>| {
            state::write_skipped_hooks(root_dir, skipped)
                .into_diagnostic()
                .wrap_err("failed to record the projects whose scripts did not run")
        };
        let has = |manifest: &PackageJson, hook: &LifecycleHook| {
            manifest.scripts.contains_key(hook.script_name())
        };
        if self.scripts.ignored() {
            let before = skipped.len();
            skipped.extend(
                self.with_hooks(projects)
                    .map(|(importer, _)| importer.clone()),
            );
            return if skipped.len() == before {
                Ok(())
            } else {
                record(&skipped)
            };
        }

        let mut projects: Vec<_> = projects.iter().collect();
        match self.stages {
            ProjectStages::Npm => projects.sort_by_key(|(importer, _)| importer == "."),
            ProjectStages::NpmRebuild => projects.sort_by_key(|(importer, _)| importer != "."),
            ProjectStages::Install | ProjectStages::InstallSome | ProjectStages::PnpmRebuild => {}
        }
        // A hook can build the directory that later projects link to, and with it
        // the bins that their own hooks run.
        let mut unbuilt = unbuilt_links(root_dir, self.copies.graph);
        let mut relink_built = || -> miette::Result<()> {
            if unbuilt.iter().any(|link| is_built(root_dir, link)) {
                relink_bins()?;
                unbuilt.retain(|link| !is_built(root_dir, link));
            }
            Ok(())
        };
        for (importer_path, manifest) in projects {
            relink_built()?;
            let project_dir = importer_project_dir(root_dir, importer_path);
            let hooks = self.hooks(importer_path);
            // Other projects can have a copy of this one, which lacks what the
            // hooks build. Their own hooks come next and may load it.
            let copied = (self.has_workspace && hooks.iter().any(|hook| has(manifest, hook)))
                .then(|| self.copies.of(Some(importer_path)))
                .transpose()?;
            for &hook in hooks {
                if hook == LifecycleHook::PreInstall
                    && importer_path == "."
                    && self.root_preinstall_ran_early
                {
                    continue;
                }
                run_importer_lifecycle(
                    self.scripts,
                    root_dir,
                    &project_dir,
                    importer_path,
                    self.modules_dir_name,
                    manifest,
                    hook,
                )
                .await?;
            }
            if let Some(copied) = copied {
                self.copies.fill_again(importer_path, &copied)?;
            }
            let of_install = ProjectStages::Install.hooks(self.include_dev, importer_path == ".");
            let all_ran = of_install
                .iter()
                .all(|hook| hooks.contains(hook) || !has(manifest, hook));
            if all_ran && skipped.remove(importer_path) {
                record(&skipped)?;
            }
        }
        relink_built()
    }

    /// Those of `projects` that have a script to run.
    pub(crate) fn with_hooks<'p>(
        &self,
        projects: &'p [(String, PackageJson)],
    ) -> impl Iterator<Item = &'p (String, PackageJson)> {
        projects.iter().filter(|(importer, manifest)| {
            let mut hooks = self.hooks(importer).iter();
            hooks.any(|hook| manifest.scripts.contains_key(hook.script_name()))
        })
    }

    fn hooks(&self, importer: &str) -> &'static [LifecycleHook] {
        self.stages.hooks(self.include_dev, importer == ".")
    }
}
