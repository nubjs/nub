//! Taking a command out of a project's `.bin` once no package provides it.
//!
//! An install writes the commands its packages claim. Whatever else is in
//! `.bin` is not all stale: a package's install script, another tool or a
//! person can put a command there. So an unclaimed one goes only when a package
//! manager is known to have linked it ([`Origin`]).
//!
//! That its file is gone can't be the whole test. The virtual store keeps a
//! removed package for `modulesCacheMaxAge`, and its command runs until then.

use super::bin_linking::{ManagedBinLinks, declared_bins};
use super::workspace::importer_project_dir;
use aube_util::path::{lies_under, normalize_lexical};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

/// The commands in each `.bin` an install is about to link into. Read before
/// it links: in a hoisted tree the new version of a package replaces the
/// manifest that declared the old one's commands.
pub(super) struct PriorCommands(Vec<(PathBuf, Vec<(String, Origin)>)>);

enum Origin {
    /// The shim is in this engine's own format, or the package that holds the
    /// command's file declares it, which is how pnpm tells.
    Linked,
    /// Nobody known, starting this file of the installed tree.
    Unknown(PathBuf),
}

impl PriorCommands {
    /// Only the importers of `graph`: a `--filter` install leaves the others'
    /// `node_modules` as they are.
    pub(super) fn read(
        project_dir: &Path,
        modules_dir_name: &str,
        aube_dir: &Path,
        graph: &aube_lockfile::LockfileGraph,
    ) -> Self {
        let mut manifests = Manifests::default();
        let mut found = Vec::new();
        for importer in graph.importers.keys() {
            if !aube_linker::is_physical_importer(importer) {
                continue;
            }
            let modules_dir = importer_project_dir(project_dir, importer).join(modules_dir_name);
            let bin_dir = modules_dir.join(".bin");
            let tree =
                InstalledTree::new([&modules_dir, &project_dir.join(modules_dir_name), aube_dir]);
            let mut commands = Vec::new();
            for (name, path) in commands_in(&bin_dir) {
                let Some((target, ours)) = command_target(&path) else {
                    continue;
                };
                if ours || manifests.declare(&name, &target, &tree) {
                    commands.push((name, Origin::Linked));
                } else if tree.holds(&target) {
                    commands.push((name, Origin::Unknown(target)));
                }
            }
            if !commands.is_empty() {
                found.push((bin_dir, commands));
            }
        }
        Self(found)
    }

    /// Remove what `managed`, the commands just linked, doesn't claim.
    pub(super) fn remove_unclaimed(self, managed: &ManagedBinLinks) {
        for (bin_dir, commands) in self.0 {
            for (name, origin) in commands {
                if managed.claims(&bin_dir, &name) {
                    continue;
                }
                let stale = match origin {
                    Origin::Linked => true,
                    Origin::Unknown(target) => is_gone(&target),
                };
                if stale {
                    tracing::debug!("bin {name}: no package provides it any more");
                    aube_linker::remove_bin_shim(&bin_dir, &name);
                }
            }
        }
    }
}

/// The commands of `modules_dir` whose package was in the installed tree and is
/// gone, by name, each with its file. For `prune`, which deletes packages and links
/// nothing, so it knows no claims.
pub(crate) fn dangling_commands(
    modules_dir: &Path,
    root_modules_dir: &Path,
    aube_dir: &Path,
) -> Vec<(String, PathBuf)> {
    let tree = InstalledTree::new([modules_dir, root_modules_dir, aube_dir]);
    let mut commands = commands_in(&modules_dir.join(".bin"));
    commands.retain(|(_, path)| {
        command_target(path).is_some_and(|(target, _)| tree.lost_package_of(&target))
    });
    commands
}

/// Remove `commands` of `modules_dir`, as from [`dangling_commands`], and count them.
pub(crate) fn remove_commands(modules_dir: &Path, commands: &[(String, PathBuf)]) -> usize {
    let bin_dir = modules_dir.join(".bin");
    let mut removed = 0;
    for (name, path) in commands {
        aube_linker::remove_bin_shim(&bin_dir, name);
        removed += usize::from(path.symlink_metadata().is_err());
    }
    removed
}

/// The directories an install puts packages in.
struct InstalledTree(Vec<PathBuf>);

impl InstalledTree {
    fn new<const N: usize>(dirs: [&Path; N]) -> Self {
        Self(dirs.into_iter().map(Path::to_path_buf).collect())
    }

    /// `path` is not followed: a package directory is often a link out of the
    /// tree, into the shared store.
    fn holds(&self, path: &Path) -> bool {
        self.0.iter().any(|dir| lies_under(path, dir))
    }

    /// Whether `target` went with the package that held it. From a package that
    /// is still here a file can be missing too: a workspace member's, not built
    /// yet, which npm links through `node_modules/<member>`.
    fn lost_package_of(&self, target: &Path) -> bool {
        is_gone(target)
            && self.holds(target)
            && !normalize_lexical(target)
                .ancestors()
                .skip(1)
                .take_while(|dir| self.holds(dir) && !dir.ends_with("node_modules"))
                .any(|dir| dir.join("package.json").exists())
    }

    /// Whether the package at `dir`, a workspace member or a `link:` target, is
    /// installed here under its own `name`.
    fn links_to(&self, dir: &Path, name: &str) -> bool {
        crate::dirs::canonicalize(dir).is_ok_and(|dir| {
            self.0.iter().any(|modules_dir| {
                crate::dirs::canonicalize(&modules_dir.join(name)).is_ok_and(|link| link == dir)
            })
        })
    }
}

/// Every command name in `bin_dir`, with the file that says what it starts: the
/// `.cmd` of a command's three on Windows, which pnpm spells `.CMD`.
fn commands_in(bin_dir: &Path) -> Vec<(String, PathBuf)> {
    super::bin_linking::packages_in(bin_dir)
        .into_iter()
        .filter_map(|(name, path)| {
            if !cfg!(windows) {
                return Some((name, path));
            }
            let (command, extension) = name.rsplit_once('.')?;
            let is_cmd = extension.eq_ignore_ascii_case("cmd");
            is_cmd.then(|| (command.to_string(), path))
        })
        .collect()
}

/// The file the command at `path` starts, by its text, and whether this engine
/// wrote the text. `None` for a file of no shape a package manager writes.
fn command_target(path: &Path) -> Option<(PathBuf, bool)> {
    if let Ok(target) = std::fs::read_link(path) {
        return Some((path.parent()?.join(target), false));
    }
    if let Ok(Some(shim)) = aube_linker::sys::resolve_bin_shim(path) {
        return Some((shim.target, true));
    }
    Some((aube_linker::any_shim_target(path)?, false))
}

fn is_gone(path: &Path) -> bool {
    matches!(path.try_exists(), Ok(false))
}

/// What the manifest of each directory looked at says, `None` without one.
#[derive(Default)]
struct Manifests(BTreeMap<PathBuf, Option<Manifest>>);

struct Manifest {
    name: Option<String>,
    commands: BTreeSet<String>,
}

impl Manifests {
    /// Whether a package installed in `tree` holds `target` and declares the
    /// command `name`.
    fn declare(&mut self, name: &str, target: &Path, tree: &InstalledTree) -> bool {
        let target = normalize_lexical(target);
        target.ancestors().skip(1).any(|dir| {
            let manifest = self
                .0
                .entry(dir.to_path_buf())
                .or_insert_with(|| read_manifest(dir));
            manifest.as_ref().is_some_and(|manifest| {
                manifest.commands.contains(name)
                    && (tree.holds(dir)
                        || manifest
                            .name
                            .as_ref()
                            .is_some_and(|package| tree.links_to(dir, package)))
            })
        })
    }
}

fn read_manifest(dir: &Path) -> Option<Manifest> {
    let content = std::fs::read_to_string(dir.join("package.json")).ok()?;
    let json: serde_json::Value = serde_json::from_str(&content).ok()?;
    let name = json.get("name").and_then(|name| name.as_str());
    let commands = declared_bins(dir, name, &json).ok()?;
    Some(Manifest {
        name: name.map(str::to_string),
        commands: commands.into_iter().map(|(name, _)| name).collect(),
    })
}

#[cfg(test)]
mod tests {
    use super::super::bin_linking::{PkgJsonCache, WsPkgJsonCache, link_bins};
    use super::*;
    use aube_lockfile::{DepType, DirectDep, LockedPackage, LockfileGraph};

    /// A project whose `.bin` is linked as an install links it, and swept
    /// against what the install before it left.
    struct Project {
        _dir: tempfile::TempDir,
        /// A link, so everything in it has a second spelling.
        root: PathBuf,
        /// The commands are links rather than scripts. Windows has scripts alone.
        links: bool,
        ws_dirs: BTreeMap<String, PathBuf>,
    }

    impl Project {
        fn new(links: bool) -> Self {
            let dir = tempfile::tempdir().unwrap();
            let (root, disk) = (dir.path().join("project"), dir.path().join("disk"));
            std::fs::create_dir(&disk).unwrap();
            aube_linker::create_dir_link(&disk, &root).unwrap();
            Self {
                _dir: dir,
                root,
                links,
                ws_dirs: BTreeMap::new(),
            }
        }

        fn path(&self, path: &str) -> PathBuf {
            self.root.join(path)
        }

        /// A package at `path` that ships `cli.js` and declares `commands` on it.
        fn package(&self, path: &str, name: &str, commands: &[&str]) {
            let dir = self.path(path);
            std::fs::create_dir_all(&dir).unwrap();
            let bin: BTreeMap<&str, &str> = commands.iter().map(|name| (*name, "cli.js")).collect();
            let manifest = serde_json::json!({ "name": name, "version": "1.0.0", "bin": bin });
            std::fs::write(dir.join("package.json"), manifest.to_string()).unwrap();
            std::fs::write(dir.join("cli.js"), "#!/usr/bin/env node\n").unwrap();
        }

        /// Link the root's dependencies from the virtual store.
        fn install(&self, deps: &[&str]) {
            self.link(deps, false, || ());
        }

        /// `replace_packages` runs where the linker does its work.
        fn link(&self, deps: &[&str], hoisted: bool, replace_packages: impl FnOnce()) {
            let (importers, mut packages): (Vec<_>, BTreeMap<_, _>) = deps
                .iter()
                .map(|name| {
                    let dep_path = format!("{name}@1.0.0");
                    let dep = DirectDep {
                        name: name.to_string(),
                        dep_path: dep_path.clone(),
                        dep_type: DepType::Production,
                        specifier: None,
                    };
                    let package = LockedPackage {
                        name: name.to_string(),
                        version: "1.0.0".to_string(),
                        dep_path: dep_path.clone(),
                        ..Default::default()
                    };
                    (dep, (dep_path, package))
                })
                .unzip();
            packages.retain(|_, package| !self.ws_dirs.contains_key(&package.name));
            let graph = LockfileGraph {
                importers: BTreeMap::from([(".".to_string(), importers)]),
                packages,
                ..Default::default()
            };
            let placements = hoisted.then(|| {
                let place = |name: &&str| {
                    let dir = self.path(&format!("node_modules/{name}"));
                    (format!("{name}@1.0.0"), vec![dir])
                };
                aube_linker::HoistedPlacements::from_package_dirs(deps.iter().map(place).collect())
            });
            let aube_dir = self.path("node_modules/.store");
            let prior = PriorCommands::read(&self.root, "node_modules", &aube_dir, &graph);
            replace_packages();
            let mut managed = ManagedBinLinks::default();
            link_bins(
                &self.root,
                "node_modules",
                &aube_dir,
                &graph,
                120,
                placements.as_ref(),
                aube_linker::BinShimOptions {
                    prefer_symlinked_executables: Some(self.links),
                    ..Default::default()
                },
                &mut PkgJsonCache::new(),
                Some(&self.ws_dirs),
                &mut WsPkgJsonCache::new(),
                &mut managed,
                None,
            )
            .unwrap();
            prior.remove_unclaimed(&managed);
        }

        /// Every command in `.bin`, with the package or file each starts.
        fn commands(&self) -> Vec<String> {
            let mut commands: Vec<String> = commands_in(&self.path("node_modules/.bin"))
                .into_iter()
                .map(|(name, path)| match command_target(&path) {
                    Some((target, _)) => {
                        let package = target.parent().and_then(Path::file_name).unwrap();
                        format!("{name}: {}", package.to_string_lossy())
                    }
                    None => name,
                })
                .collect();
            commands.sort();
            commands
        }
    }

    fn stored(name: &str) -> String {
        format!("node_modules/.store/{name}@1.0.0/node_modules/{name}")
    }

    /// The store still holds the removed package, so its command would run.
    #[test]
    fn a_removed_package_takes_its_commands_along() {
        for links in [false, true] {
            let project = Project::new(links);
            project.package(&stored("one"), "one", &["one", "@acme/one", "shared"]);
            project.package(&stored("two"), "two", &["two", "shared"]);
            project.install(&["one", "two"]);
            assert_eq!(
                project.commands(),
                ["@acme/one: one", "one: one", "shared: two", "two: two"],
                "links: {links}"
            );
            if cfg!(windows) {
                let bin_dir = project.path("node_modules/.bin");
                std::fs::rename(bin_dir.join("two.cmd"), bin_dir.join("two.CMD")).unwrap();
            }

            project.install(&["one"]);

            assert_eq!(
                project.commands(),
                ["@acme/one: one", "one: one", "shared: one"],
                "links: {links}"
            );

            project.install(&[]);

            assert!(project.commands().is_empty(), "links: {links}");
            assert_eq!(
                std::fs::read_dir(project.path("node_modules/.bin"))
                    .unwrap()
                    .count(),
                0,
                "links: {links}: a file or an empty scope is left"
            );
            assert!(project.path(&stored("one")).join("cli.js").exists());
        }
    }

    /// In a hoisted tree the new version stands where the old one stood, so
    /// only the old manifest says that a package manager linked the command.
    #[test]
    fn a_command_a_new_version_drops_goes_with_the_old_one() {
        for links in [false, true] {
            let project = Project::new(links);
            project.package("node_modules/tool", "tool", &["keep", "dropped"]);
            project.link(&["tool"], true, || ());
            assert_eq!(project.commands(), ["dropped: tool", "keep: tool"]);

            project.link(&["tool"], true, || {
                project.package("node_modules/tool", "tool", &["keep"]);
            });

            assert_eq!(project.commands(), ["keep: tool"], "links: {links}");
        }
    }

    /// A package's install script, another tool or a person put these there.
    #[cfg(unix)]
    #[test]
    fn a_command_no_package_declares_stays_until_its_file_is_gone() {
        use std::os::unix::fs::symlink;
        let project = Project::new(true);
        project.package(&stored("one"), "one", &["one"]);
        project.install(&["one"]);
        let bin_dir = project.path("node_modules/.bin");
        std::fs::write(bin_dir.join("script"), "#!/bin/sh\necho hi\n").unwrap();
        symlink("/nonexistent/tool", bin_dir.join("elsewhere")).unwrap();
        std::fs::create_dir(project.path("node_modules/generated")).unwrap();
        let generated = crate::dirs::canonicalize(&project.path("node_modules/generated")).unwrap();
        symlink(generated.join("tool.js"), bin_dir.join("generated")).unwrap();
        std::fs::write(project.path("node_modules/generated/tool.js"), "").unwrap();

        project.install(&["one"]);

        let kept = [
            "elsewhere: nonexistent",
            "generated: generated",
            "one: one",
            "script",
        ];
        assert_eq!(project.commands(), kept);

        std::fs::remove_dir_all(project.path("node_modules/generated")).unwrap();
        project.install(&["one"]);

        assert_eq!(project.commands(), [kept[0], kept[2], kept[3]]);
    }

    /// A workspace member's file is outside `node_modules`, where it stays when
    /// the dependency on it goes.
    #[cfg(unix)]
    #[test]
    fn a_members_command_goes_with_the_dependency_on_it() {
        use std::os::unix::fs::symlink;
        for links in [false, true] {
            let mut project = Project::new(links);
            project.package("packages/dep", "dep", &["dep"]);
            project.package("packages/loose", "loose", &["loose"]);
            let dep_dir = project.path("packages/dep");
            project.ws_dirs.insert("dep".to_string(), dep_dir.clone());
            project.install(&["dep"]);
            symlink(&dep_dir, project.path("node_modules/dep")).unwrap();
            // Linked by hand: nothing here ever depended on `loose`.
            symlink(
                "../../packages/loose/cli.js",
                project.path("node_modules/.bin/loose"),
            )
            .unwrap();
            assert_eq!(project.commands(), ["dep: dep", "loose: loose"]);

            project.install(&[]);

            assert_eq!(project.commands(), ["loose: loose"], "links: {links}");
        }
    }

    /// `--filter` leaves a member out of the graph.
    #[test]
    fn an_importer_that_is_not_linked_is_not_swept() {
        let project = Project::new(false);
        project.package(&stored("one"), "one", &["one"]);
        let member = project.path("packages/a/node_modules/.bin");
        let target = project.path(&stored("one")).join("cli.js");
        aube_linker::create_bin_shim(&member, "one", &target, Default::default()).unwrap();

        project.install(&[]);

        assert_eq!(commands_in(&member).len(), 1);
    }

    #[test]
    fn prune_removes_a_command_whose_package_it_deleted() {
        for links in [false, true] {
            let project = Project::new(links);
            project.package(&stored("one"), "one", &["one"]);
            project.package("packages/dep", "dep", &["dep"]);
            project.install(&["one"]);
            let modules_dir = project.path("node_modules");
            let member = project.path("packages/dep");
            aube_linker::create_dir_link(&member, &modules_dir.join("dep")).unwrap();
            // As Nub links a member's command, and as npm does.
            for (name, member) in [("dep", member), ("dep-npm", modules_dir.join("dep"))] {
                aube_linker::create_bin_shim(
                    &modules_dir.join(".bin"),
                    name,
                    &member.join("dist/cli.js"),
                    aube_linker::BinShimOptions {
                        prefer_symlinked_executables: Some(links),
                        ..Default::default()
                    },
                )
                .unwrap();
            }
            let store = modules_dir.join(".store");
            let dangling = || dangling_commands(&modules_dir, &modules_dir, &store);
            assert!(dangling().is_empty());

            std::fs::remove_dir_all(store.join("one@1.0.0")).unwrap();

            assert_eq!(remove_commands(&modules_dir, &dangling()), 1);
            assert_eq!(
                project.commands(),
                ["dep-npm: dist", "dep: dist"],
                "links: {links}: the member is not built yet"
            );
        }
    }
}
