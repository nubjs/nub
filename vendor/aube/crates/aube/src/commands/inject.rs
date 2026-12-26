//! The copies that the projects of a workspace have of one another: with
//! `dependenciesMeta.<name>.injected`, with `injectWorkspacePackages`, or for a `file:`
//! path to one.
//!
//! The lockfile has such a copy as a package in the directory of its project, one for each
//! set of peers, so the linker has put it in place like any other package. Here its files
//! become hard links to the project's own, as in pnpm: a build that writes to a file in
//! place reaches every copy. After a project's own scripts its copies are filled again, with
//! what `prepare` has just built. What a later `aube run build` adds or replaces waits for
//! the next install, which compares the copies of a project that has changed: pnpm's
//! `syncInjectedDepsAfterScripts` isn't read.

use super::install::materialized_pkg_dir;
use crate::state::FileMeta;
use aube_linker::HoistedPlacements;
use aube_lockfile::{LocalSource, LockfileGraph};
use aube_manifest::PackageJson;
use aube_util::path::with_literal_names;
use miette::{Context, miette};
use std::collections::btree_map::Entry;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

/// The copies of an install and the directory that each is of, both relative to the
/// workspace root.
pub(crate) type Copies = BTreeMap<PathBuf, PathBuf>;

/// Where an install puts the copies.
pub(crate) struct ProjectCopies<'a> {
    pub root_dir: &'a Path,
    pub graph: &'a LockfileGraph,
    pub aube_dir: &'a Path,
    pub virtual_store_dir_max_length: usize,
    pub placements: Option<&'a HoistedPlacements>,
}

/// The copies made of one directory.
pub(crate) struct Copied {
    /// What they get from there: its files, and their paths in the package.
    files: Vec<(PathBuf, String)>,
    places: Vec<PathBuf>,
}

impl ProjectCopies<'_> {
    /// Fill the copies of every project.
    pub(crate) fn fill(&self) -> miette::Result<Copies> {
        let mut filled = Copies::new();
        for (dir, copied) in self.of(None)? {
            copied.fill()?;
            let from_root = |place| pathdiff::diff_paths(place, self.root_dir);
            let places = copied.places.iter().filter_map(from_root);
            filled.extend(places.map(|place| (place, dir.to_path_buf())));
        }
        Ok(filled)
    }

    /// Fill the copies of the project at `source` again, after its scripts. What it had
    /// `before` them and has no longer goes. The rest of a copy stays: the copy's own
    /// scripts can have built something there.
    pub(crate) fn fill_again(
        &self,
        source: &str,
        before: &BTreeMap<&Path, Copied>,
    ) -> miette::Result<()> {
        for (dir, copied) in self.of(Some(source))? {
            let has: BTreeSet<&String> = copied.files.iter().map(|(_, path)| path).collect();
            let had = before.get(dir).into_iter().flat_map(|it| &it.files);
            for (_, gone) in had.filter(|(_, path)| !has.contains(path)) {
                for place in &copied.places {
                    super::remove_existing(&with_literal_names(place).join(gone))?;
                }
            }
            copied.fill()?;
        }
        Ok(())
    }

    /// The copies of the project at `source`, or of every project, by the directory they
    /// are made of. One whose published directory isn't built yet stays empty.
    pub(crate) fn of(&self, source: Option<&str>) -> miette::Result<BTreeMap<&Path, Copied>> {
        let mut all: BTreeMap<&Path, Copied> = BTreeMap::new();
        for (dep_path, pkg) in &self.graph.packages {
            let Some(local @ LocalSource::Directory(dir)) = &pkg.local_source else {
                continue;
            };
            let Some(project) = self.graph.project_at(&local.path_posix()) else {
                continue;
            };
            let dir = dir.as_path();
            if source.is_some_and(|source| source != project) {
                continue;
            }
            let from = self.root_dir.join(dir);
            let is_built = from.join("package.json").is_file();
            let copied = match all.entry(dir) {
                Entry::Occupied(known) => known.into_mut(),
                Entry::Vacant(open) => open.insert(Copied {
                    files: is_built
                        .then(|| packed_files(&from))
                        .transpose()?
                        .unwrap_or_default(),
                    places: Vec::new(),
                }),
            };
            copied.places.extend(self.places(dep_path, &pkg.name));
        }
        Ok(all)
    }

    fn places(&self, dep_path: &str, name: &str) -> Vec<PathBuf> {
        match self.placements {
            Some(placements) => placements.all_package_dirs(dep_path).to_vec(),
            None => {
                let max_length = self.virtual_store_dir_max_length;
                let dir = materialized_pkg_dir(self.aube_dir, dep_path, name, max_length, None);
                Vec::from_iter(dir.is_dir().then_some(dir))
            }
        }
    }
}

/// The files that `aube pack` takes from `dir`, and their paths in the package.
fn packed_files(dir: &Path) -> miette::Result<Vec<(PathBuf, String)>> {
    let manifest =
        PackageJson::from_path(&dir.join("package.json")).map_err(miette::Report::new)?;
    super::pack::collect_package_files(dir, &manifest)
        .wrap_err_with(|| format!("failed to list the packed files of {}", dir.display()))
}

impl Copied {
    /// Make each of the files the copies' own.
    fn fill(&self) -> miette::Result<()> {
        for copy in &self.places {
            let copy = with_literal_names(copy);
            for (from, path) in &self.files {
                let to = copy.join(path);
                if let Some(parent) = to.parent() {
                    std::fs::create_dir_all(parent)
                        .map_err(|e| miette!("failed to create {}: {e}", parent.display()))?;
                }
                super::remove_existing(&to)?;
                link_or_copy(from, &to).map_err(|e| {
                    miette!("failed to copy {} to {}: {e}", from.display(), to.display())
                })?;
            }
        }
        Ok(())
    }
}

/// Whether `copy` has all that `source` consists of by now, and nothing else. A file that
/// was written in place has reached it.
pub(crate) fn is_current(copy: &Path, source: &Path) -> bool {
    let (Ok(copied), Ok(built)) = (packed_files(copy), packed_files(source)) else {
        return false;
    };
    let same_file = |((copy, at), (source, to)): (&(PathBuf, String), &(PathBuf, String))| {
        at == to && has_same_content(copy, source)
    };
    copied.len() == built.len() && copied.iter().zip(&built).all(same_file)
}

/// Two names of one file have the same [`FileMeta`], and only others are read.
fn has_same_content(a: &Path, b: &Path) -> bool {
    let meta = FileMeta::capture(a);
    meta.is_some() && meta == FileMeta::capture(b)
        || std::fs::read(a).is_ok_and(|a| std::fs::read(b).is_ok_and(|b| a == b))
}

/// Hard-link `src` to `dst`, or copy it where the filesystem can't. A symlink is
/// copied too: a second name for one would lead somewhere else from there.
fn link_or_copy(src: &Path, dst: &Path) -> std::io::Result<()> {
    if src.symlink_metadata()?.is_file() && std::fs::hard_link(src, dst).is_ok() {
        return Ok(());
    }
    std::fs::copy(src, dst).map(drop)
}
