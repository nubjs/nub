//! The copies that installs made of a package: its entries in the shared virtual store, those
//! in the project, and its extracted trees.
//!
//! An install takes a copy that is there for a good one and never reads it again. So when the
//! files behind it turn out to be damaged, the copy says so itself, with an empty file in its
//! folder, and whoever links the package next puts a new one in its place. That holds for every
//! project that shares the copy, and for an install that is cut short in between.

use crate::{PackageIndex, Store, tree_key};
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock, PoisonError};

/// Marks a directory that is being built or deleted. Nothing looks packages up
/// under this prefix, so a tree that carries it may be incomplete.
pub const STAGING_PREFIX: &str = ".tmp-";

/// Whether there is a copy of a package at `dir` that can stay. `dir` is an entry of a virtual
/// store, a link to one or, in a hoisted `node_modules`, the package's own folder.
pub fn copy_stays(dir: &Path) -> bool {
    // In this order, since another process may put a new one in its place right now.
    !mark_in(dir).exists() && dir.exists()
}

fn mark_in(dir: &Path) -> PathBuf {
    dir.join(format!(".{}-replace", aube_util::prog()))
}

/// The entries of the virtual store `dir` that are folders of their own, by name. In a project
/// that shares its packages most of them are links.
pub fn entries_in(dir: &Path) -> impl Iterator<Item = (String, PathBuf)> + use<> {
    let entries = std::fs::read_dir(dir).into_iter().flatten().flatten();
    entries.filter_map(|entry| {
        let name = entry.file_name().into_string().ok()?;
        // The other folder in a project's virtual store is for phantom dependencies.
        let is_package = !name.starts_with('.') && name != "node_modules";
        (is_package && entry.file_type().ok()?.is_dir()).then(|| (name, entry.path()))
    })
}

/// Take the mark off the copy at `dir`, which turned out to be whole, and say whether it stays.
pub fn keep_copy(dir: &Path) -> bool {
    let _ = std::fs::remove_file(mark_in(dir));
    copy_stays(dir)
}

type ListCopies = dyn Fn() -> Vec<(String, PathBuf)> + Send + Sync;

/// What a [`Store`] and its clones know of the copies while an install runs.
#[derive(Default)]
pub(crate) struct Copies {
    in_project: OnceLock<Box<ListCopies>>,
    /// Read once, before this install makes its first copy, so a new one is never in it.
    found: OnceLock<Found>,
    names: Mutex<Names>,
}

#[derive(Default)]
struct Names {
    /// The packages, as `name@version`, whose copies [`Store::save_index`] had replaced.
    imported: HashSet<String>,
    aliases: BTreeMap<String, BTreeSet<String>>,
}

enum Copy {
    Package(PathBuf),
    /// Only ever cloned from, with everything in it, so it goes at once and gets no mark.
    Tree(PathBuf),
}

struct Found {
    /// Sorted by name.
    copies: Vec<(String, Copy)>,
    /// How long the names are that `dep_path_to_filename` cut, without the hash it added.
    cut: BTreeSet<usize>,
}

/// `_` and 32 hex digits.
const HASH_TAIL: usize = 33;

impl Found {
    fn new(mut copies: Vec<(String, Copy)>) -> Self {
        copies.sort_unstable_by(|(a, _), (b, _)| a.cmp(b));
        let cut = copies.iter().filter_map(|(name, _)| {
            let (stem, tail) = name
                .as_bytes()
                .split_at_checked(name.len().checked_sub(HASH_TAIL)?)?;
            (tail[0] == b'_' && tail[1..].iter().all(u8::is_ascii_hexdigit)).then_some(stem.len())
        });
        let cut = cut.collect();
        Self { copies, cut }
    }

    fn starting_with<'a>(&'a self, start: &str) -> impl Iterator<Item = &'a (String, Copy)> {
        let first = self
            .copies
            .partition_point(|(name, _)| name.as_str() < start);
        let rest = self.copies[first..].iter();
        rest.take_while(move |(name, _)| name.starts_with(start))
    }

    /// The copies of `package`. No digit follows it in their names, as one does in `1.0.10` after
    /// `1.0.1`. A name that was cut before the end of `package` can be another package's, whose
    /// copy is then made anew without need.
    fn of(&self, package: &str) -> Vec<&Copy> {
        let is_digit = |name: &str| {
            name.as_bytes()
                .get(package.len())
                .is_some_and(u8::is_ascii_digit)
        };
        let whole = self
            .starting_with(package)
            .filter(|(name, _)| !is_digit(name));
        let mut copies: Vec<&Copy> = whole.map(|(_, copy)| copy).collect();
        for &stem in self.cut.range(..package.len()) {
            let Some(start) = package.get(..stem) else {
                continue;
            };
            let start = format!("{start}_");
            let cut = self.starting_with(&start);
            copies.extend(
                cut.filter(|(name, _)| name.len() == stem + HASH_TAIL)
                    .map(|(_, copy)| copy),
            );
        }
        copies
    }
}

impl Store {
    /// Say how to list the copies that the project has for itself, by the names they would have
    /// in its virtual store.
    pub fn set_project_copies(
        &self,
        list: impl Fn() -> Vec<(String, PathBuf)> + Send + Sync + 'static,
    ) {
        let _ = self.copies.in_project.set(Box::new(list));
    }

    /// Say that the project has a package under the name `alias` too, which its copies have.
    pub fn add_alias(&self, name: &str, version: &str, alias: &str) {
        let package = format!("{name}@{version}");
        let mut names = self
            .copies
            .names
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let was_imported = names.imported.contains(&package);
        names
            .aliases
            .entry(package)
            .or_default()
            .insert(alias.to_string());
        drop(names);
        if was_imported {
            self.replace_copies(&format!("{alias}@{version}"));
        }
    }

    /// Have every copy of `package` replaced that is there, in whatever project, with whatever
    /// dependencies. `package` is its key in a lockfile's graph without them, which starts with
    /// the name it is installed under.
    pub fn replace_copies(&self, package: &str) {
        let package: String = package
            .chars()
            .map(aube_util::path::entry_name_char)
            .collect();
        for copy in self.found_copies().of(&package) {
            match copy {
                Copy::Package(dir) => mark(dir),
                Copy::Tree(dir) => {
                    remove(dir);
                }
            }
        }
    }

    /// [`copy_stays`] for the entry of a package in the shared virtual store, whose files are in
    /// `package`. They don't have to be the ones that the store has now: an entry can have copies
    /// or clones, or links to files that were damaged and then replaced in the store. So a look
    /// at these is due as well, unless the entry `is_changed`, by a build or a patch.
    pub fn shared_copy_stays(
        &self,
        entry: &Path,
        package: &Path,
        index: &PackageIndex,
        is_changed: impl FnOnce() -> bool,
    ) -> bool {
        if !copy_stays(entry) {
            return false;
        }
        let files = || match is_changed() {
            true => Vec::new(),
            false => {
                let package = aube_util::path::dir_for_files(package, index.keys());
                let files = index.iter().map(|(name, file)| (package.join(name), file));
                files.collect()
            }
        };
        if self.outlived_a_start(entry, files) {
            return true;
        }
        mark(entry);
        // The entry may have been cloned from it.
        if let Some(name) = entry.file_name().and_then(|name| name.to_str()) {
            remove(&self.tree_path(&tree_key(name, index)));
        }
        false
    }

    /// Have the copies replaced that only this project has.
    pub fn replace_project_copies(&self) {
        self.replace_project_copies_if(|_, _| true);
    }

    /// The same for those that `goes` says so of, by their name in its virtual store.
    pub fn replace_project_copies_if(&self, goes: impl Fn(&str, &Path) -> bool) {
        for (name, dir) in self.copies_in_project() {
            if goes(&name, &dir) {
                mark(&dir);
            }
        }
    }

    /// Have the copies of a package replaced that the store has no index of, before it gets one:
    /// whoever sees the index takes the package and its copies for good.
    ///
    /// Copies are listed before `is_indexed` is asked. So one that another install made of the
    /// same package just now stays: either it isn't in the list, or the index is there.
    pub(crate) fn replace_copies_on_import(
        &self,
        name: &str,
        version: &str,
        is_indexed: impl FnOnce() -> bool,
    ) {
        self.found_copies();
        if is_indexed() {
            return;
        }
        let package = format!("{name}@{version}");
        let mut names = self
            .copies
            .names
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let aliases = names.aliases.get(&package).cloned().unwrap_or_default();
        names.imported.insert(package.clone());
        drop(names);
        self.replace_copies(&package);
        for alias in aliases {
            self.replace_copies(&format!("{alias}@{version}"));
        }
    }

    fn copies_in_project(&self) -> Vec<(String, PathBuf)> {
        self.copies
            .in_project
            .get()
            .map(|list| list())
            .unwrap_or_default()
    }

    fn found_copies(&self) -> &Found {
        self.copies.found.get_or_init(|| {
            let packages = entries_in(&self.virtual_store_dir()).chain(self.copies_in_project());
            let packages = packages.map(|(name, dir)| (name, Copy::Package(dir)));
            // A tree's name starts as the entry's does.
            let trees = entries_in(&self.trees_dir()).map(|(name, dir)| (name, Copy::Tree(dir)));
            Found::new(packages.chain(trees).collect())
        })
    }
}

/// A copy that can't be marked is one that nobody here can replace either.
fn mark(dir: &Path) {
    if let Err(e) = std::fs::write(mark_in(dir), "") {
        debug!("could not mark {} to be replaced: {e}", dir.display());
    }
}

/// Whether `dir` is gone. Nobody finds a part of it: its name goes first.
pub(crate) fn remove(dir: &Path) -> bool {
    let aside = format!("{STAGING_PREFIX}{}", aube_util::fs_atomic::unique_token());
    let aside = dir.with_file_name(aside);
    if let Err(e) = std::fs::rename(dir, &aside) {
        debug!("could not remove {}: {e}", dir.display());
        return false;
    }
    let _ = std::fs::remove_dir_all(&aside);
    true
}

/// Delete the entry of a virtual store at `path`, which is a link or a copy of a package.
///
/// Whoever finds the name takes the copy for a whole one, also after a deletion that was cut
/// short. So the name goes first. A folder can't be renamed in the lower layer of a container
/// image, or on Windows while a program has one of its files open. Its files can go all the
/// same, and until the last one has, the copy says that it has to be replaced.
pub fn remove_entry(path: &Path) -> std::io::Result<()> {
    if !aube_util::fs::is_real_dir(path) {
        return aube_util::fs::remove_link(path);
    }
    if remove(path) {
        return Ok(());
    }
    let mark_file = mark_in(path);
    std::fs::write(&mark_file, "")?;
    for entry in std::fs::read_dir(path)? {
        let entry = entry?.path();
        if aube_util::fs::is_real_dir(&entry) {
            std::fs::remove_dir_all(entry)?;
        } else if entry != mark_file {
            aube_util::fs::remove_link(&entry)?;
        }
    }
    std::fs::remove_file(mark_file)?;
    std::fs::remove_dir(path).inspect_err(|_| mark(path))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::PackageIndex;

    const HASH: &str = "0123456789abcdef";

    /// A store with a copy under each of `names` in its virtual store.
    fn store_with(dir: &Path, names: &[&str]) -> Store {
        let store = Store::with_dirs(dir.join("store/v1/files"), dir.join("cache"));
        for name in names {
            let package = store.virtual_store_dir().join(name).join("node_modules");
            std::fs::create_dir_all(package).unwrap();
        }
        store
    }

    fn fetch(store: &Store, name: &str, version: &str) {
        let index = PackageIndex::default();
        store.save_index(name, version, None, &index).unwrap();
    }

    /// The names in `dir` whose copies can't stay.
    fn replaced_in(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = entries_in(dir)
            .filter(|(_, dir)| !copy_stays(dir))
            .map(|(name, _)| name)
            .collect();
        names.sort();
        names
    }

    #[test]
    fn a_package_that_is_fetched_again_has_every_copy_of_it_replaced() {
        let dir = tempfile::tempdir().unwrap();
        let of_ms = [
            "ms@2.1.3".to_string(),
            format!("ms@2.1.3-{HASH}"),
            "ms@2.1.3_react@19.0.0".to_string(),
        ];
        let others = [
            format!("ms@2.1.30-{HASH}"),
            format!("@types+ms@2.1.3-{HASH}"),
            format!("debug@4.4.3-{HASH}"),
        ];
        let names: Vec<&str> = of_ms.iter().chain(&others).map(String::as_str).collect();
        let store = store_with(dir.path(), &names);

        fetch(&store, "ms", "2.1.3");
        assert_eq!(replaced_in(&store.virtual_store_dir()), of_ms);
        fetch(&store, "@types/ms", "2.1.3");
        assert!(replaced_in(&store.virtual_store_dir()).contains(&others[1]));
    }

    #[test]
    fn a_copy_of_a_package_that_the_store_has_stays() {
        let dir = tempfile::tempdir().unwrap();
        let dir = dir.path();
        fetch(&store_with(dir, &[]), "ms", "2.1.3");

        let store = store_with(dir, &["ms@2.1.3"]);
        let replaced = || replaced_in(&store.virtual_store_dir()).join(" ");
        fetch(&store, "ms", "2.1.3");
        assert_eq!(replaced(), "");

        // One that was made since this install began is of the files it found or put there.
        store_with(dir, &["ms@2.1.4"]);
        fetch(&store, "ms", "2.1.4");
        assert_eq!(replaced(), "");
    }

    #[test]
    fn a_projects_copies_go_by_the_name_that_it_has_the_package_under() {
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("node_modules/.nub");
        for name in ["one@2.1.3", "two@2.1.3", "ms@2.1.3", "debug@4.4.3"] {
            std::fs::create_dir_all(project.join(name)).unwrap();
        }
        let store = store_with(dir.path(), &[]);
        store.set_project_copies({
            let project = project.clone();
            move || entries_in(&project).collect()
        });

        store.add_alias("ms", "2.1.3", "one");
        fetch(&store, "ms", "2.1.3");
        assert_eq!(replaced_in(&project), ["ms@2.1.3", "one@2.1.3"]);
        // A fresh resolve downloads before it knows all names.
        store.add_alias("ms", "2.1.3", "two");
        assert_eq!(
            replaced_in(&project),
            ["ms@2.1.3", "one@2.1.3", "two@2.1.3"]
        );
        store.replace_project_copies();
        assert_eq!(replaced_in(&project).len(), 4);
    }

    /// Neither a folder that can't be emptied nor one that can't be renamed leaves a part of
    /// its package under the name.
    #[cfg(unix)]
    #[test]
    fn an_entry_is_removed_by_its_name_first() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let store = dir.path().join("store");
        let allow = |dir: &Path, mode| {
            std::fs::set_permissions(dir, PermissionsExt::from_mode(mode)).unwrap();
        };
        let entry = |name: &str| {
            let package = store.join(name).join("node_modules/lib");
            std::fs::create_dir_all(&package).unwrap();
            std::fs::write(package.join("index.js"), "").unwrap();
            store.join(name)
        };

        let held = entry("held@1.0.0");
        allow(&held.join("node_modules/lib"), 0o555);
        remove_entry(&held).unwrap();
        assert!(!held.exists());
        assert_eq!(entries_in(&store).count(), 0);

        let fixed = entry("fixed@1.0.0");
        allow(&store, 0o555);
        // Root renames it all the same.
        let failed = remove_entry(&fixed).is_err();
        allow(&store, 0o755);
        assert!(!copy_stays(&fixed));
        assert_eq!(failed, fixed.exists());

        std::os::unix::fs::symlink(&store, dir.path().join("link")).unwrap();
        remove_entry(&dir.path().join("link")).unwrap();
        assert!(store.exists());
        for left in std::fs::read_dir(&store).unwrap().flatten() {
            let lib = left.path().join("node_modules/lib");
            if lib.exists() {
                allow(&lib, 0o755);
            }
        }
    }

    #[test]
    fn a_tree_goes_at_once() {
        let dir = tempfile::tempdir().unwrap();
        let store = store_with(dir.path(), &[]);
        let tree = |name: &str| {
            let tree = store.trees_dir().join(format!("{name}={HASH}{HASH}"));
            std::fs::create_dir_all(&tree).unwrap();
            tree
        };
        let (ms, debug) = (tree("ms@2.1.3"), tree("debug@4.4.3"));

        fetch(&store, "ms", "2.1.3");
        assert!(!ms.exists() && debug.exists());
        assert_eq!(std::fs::read_dir(store.trees_dir()).unwrap().count(), 1);
    }
}
