//! The project's own patches in a switch. Each package manager that can patch packages reads
//! them in another place, and finds the package of one in another way:
//!
//! - Yarn 2+ in its ranges, see [`super::yarn_patches`].
//! - pnpm in `pnpm-workspace.yaml`, and up to pnpm 10 in its part of `package.json`.
//! - Nub, Bun, and npm 12 in the `patchedDependencies` of `package.json`. npm goes by the name of
//!   the package's folder there, which can be an alias. Bun takes no range: a package from a
//!   registry has its exact version in the key, and any other its address in `bun.lock`.
//!
//! npm before 12 and Yarn 1 can't patch a package. So `nub pm use` puts each patch where the next
//! package manager applies it, and stops where there is no such place.

use super::config_scope::Role;
use super::use_align::read_manifest;
use super::yarn_patches::{YarnPatches, write_ranges};
use anyhow::{Result, bail};
use aube_lockfile::patch_groups::{
    PatchGroups, PatchKeyForm, PatchNames, classify_patch_key, classify_pnpm_patch_key,
    resolve_patched_by_version,
};
use aube_lockfile::{LockedPackage, LockfileGraph};
use nub_core::pm::resolve::edit_manifest_at;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

const FIELD: &str = "patchedDependencies";

/// Where the project has its patches.
#[derive(Clone, Copy, PartialEq)]
enum Home {
    YarnRanges,
    Manifest,
    PnpmObject,
    PnpmWorkspace,
}

struct Patch {
    /// The project's key for the package.
    key: String,
    /// From the project's root.
    file: String,
    /// The keys by which the next package manager finds the same packages.
    next: BTreeSet<String>,
}

pub(super) struct SwitchPatches {
    from: Role,
    home: Home,
    /// Those that patch a package of the lockfile, or all of them without one.
    patches: Vec<Patch>,
    /// The patched packages that aren't from a registry.
    from_elsewhere: Vec<String>,
    /// The projects with ranges of Yarn's.
    ranges_in: Vec<PathBuf>,
    /// What patches nothing.
    unused: Vec<String>,
}

impl SwitchPatches {
    /// The patches that the package manager of the project at `root` applies: `yarn`, or those
    /// it declares. The engine's brand preflight must already have run.
    pub(super) fn find(root: &Path, yarn: Option<YarnPatches>) -> Result<Option<Self>> {
        let detected = super::resolve_project_identity(root, super::IdentityStrictness::Lenient);
        let from = super::active_role(detected.unwrap_or(None).as_ref(), root);
        let (home, files, ranges_in, unused) = match yarn {
            Some(yarn) => (Home::YarnRanges, yarn.files, yarn.projects, yarn.unused),
            None => {
                let (home, files) = declared(root, from)?;
                (home, files, Vec::new(), Vec::new())
            }
        };
        if files.is_empty() && ranges_in.is_empty() {
            return Ok(None);
        }
        let patches = files.into_iter().map(|(key, file)| Patch {
            next: [key.clone()].into(),
            key,
            file,
        });
        Ok(Some(Self {
            from,
            home,
            patches: patches.collect(),
            from_elsewhere: Vec::new(),
            ranges_in,
            unused,
        }))
    }

    /// Find the packages of each patch in `locked`, the project's lockfile, and the keys by
    /// which `target` finds them. The records in `locked` get these too.
    pub(super) fn settle(
        &mut self,
        target: &str,
        locked: Option<&mut LockfileGraph>,
    ) -> Result<()> {
        let reads_alike = self.from.display() == target;
        let is_exact =
            |key: &str| matches!(classify_patch_key(key), Ok(PatchKeyForm::Exact { .. }));
        // Only Bun has the address of a package in a key.
        let is_address = |key: &str| classify_pnpm_patch_key(key).is_err();
        let is_read = |key: &str| match target {
            _ if reads_alike => true,
            "bun" => is_exact(key),
            _ => !is_address(key),
        };
        let Some(graph) = locked.filter(|graph| !graph.packages.is_empty()) else {
            let unread = self.keys().filter(|key| !is_read(key));
            let unread: Vec<_> = unread.map(str::to_string).collect();
            if !unread.is_empty() && matches!(target, "bun" | "pnpm" | "nub") {
                bail!(
                    "{target} finds a patched package by its version, and without a lockfile \
                     nub can't tell which one these are for:\n  {}\nRun `nub install` first.",
                    unread.join("\n  ")
                );
            }
            self.from_elsewhere = unread;
            return Ok(());
        };
        // Beside a patched package yarn.lock has the one without the patch, which nothing
        // depends on.
        let packages = graph.reached().packages;
        let names = match self.from {
            Role::Npm => PatchNames::Folder,
            _ => PatchNames::Registry,
        };
        let keys: BTreeMap<String, String> = (self.keys())
            .map(|key| (key.to_string(), key.to_string()))
            .collect();
        // Keys that no install takes are the next one's error.
        let Ok(now) = resolve_patched_by_version(&keys, &packages, names) else {
            return Ok(());
        };
        let read = keys.keys().map(String::as_str).filter(|key| is_read(key));
        let next = PatchGroups::build(read).ok();
        let finds = |pkg: &LockedPackage, key: &str| {
            let found = (next.as_ref()).map(|it| it.resolve(name_for(target, pkg), &pkg.version));
            reads_alike || found == Some(Ok(Some(key)))
        };
        let mut from_elsewhere = BTreeSet::new();
        for patch in &mut self.patches {
            let patched: Vec<_> = (packages.values())
                .filter(|pkg| now.get(&pkg.spec_key()) == Some(&patch.key))
                .collect();
            if patched.is_empty() || !patched.iter().all(|pkg| finds(pkg, &patch.key)) {
                let key = |pkg: &&LockedPackage| match pkg.recorded_version() {
                    Some(version) => format!("{}@{version}", name_for(target, pkg)),
                    // bun.lock has an address there. The name alone goes for any version.
                    None => name_for(target, pkg).to_string(),
                };
                patch.next = patched.iter().map(key).collect();
                let others = packages.values().filter(|pkg| {
                    patch.next.contains(name_for(target, pkg)) && !now.contains_key(&pkg.spec_key())
                });
                let others: Vec<_> = others
                    .map(|pkg| format!("{}@{}", pkg.registry_name(), pkg.version))
                    .collect();
                if !others.is_empty() && matches!(target, "nub" | "pnpm") {
                    bail!(
                        "{target} finds a patched package by its version, which the lockfile \
                         doesn't have for {}, and its name alone would also patch these:\n  {}\n\
                         Take the patch out of {FIELD} in package.json first, and patch the \
                         package again after the switch.",
                        patch.key,
                        others.join("\n  ")
                    );
                }
            }
            let elsewhere = patched.iter().filter(|pkg| pkg.local_source.is_some());
            from_elsewhere
                .extend(elsewhere.map(|pkg| format!("{}@{}", pkg.registry_name(), pkg.version)));
        }
        if !reads_alike {
            self.from_elsewhere = from_elsewhere.into_iter().collect();
        }

        let mut files = BTreeMap::new();
        for patch in &self.patches {
            for key in &patch.next {
                let other = files.insert(key, &patch.file);
                if let Some(other) = other.filter(|other| **other != patch.file) {
                    bail!(
                        "{target} can only have one patch for {key}, and this project has \
                         {other} and {}",
                        patch.file
                    );
                }
            }
        }
        let is_used = |patch: &Patch| !patch.next.is_empty();
        let patches = std::mem::take(&mut self.patches).into_iter();
        let (used, unused): (Vec<_>, Vec<_>) = patches.partition(is_used);
        self.patches = used;
        // An install of npm, pnpm, or Nub stops over one that patches nothing. Bun warns of it,
        // and leaves it out of the lockfile.
        if !reads_alike || self.home == Home::YarnRanges {
            self.unused
                .extend(unused.iter().map(|patch| place_of(&patch.key)));
        }
        for records in [
            &mut graph.patched_dependencies,
            &mut graph.patched_dependency_hashes,
        ] {
            for patch in &self.patches {
                if let Some(record) = records.remove(&patch.key) {
                    let next = patch.next.iter().cloned();
                    records.extend(next.map(|key| (key, record.clone())));
                }
            }
        }
        Ok(())
    }

    /// Take the records of the patches that are left out from `graph`. `true` if it had one.
    pub(super) fn leave_unused_out_of(&self, graph: &mut LockfileGraph) -> bool {
        let mut had_one = false;
        for records in [
            &mut graph.patched_dependencies,
            &mut graph.patched_dependency_hashes,
        ] {
            let before = records.len();
            records.retain(|key, _| !self.unused.contains(&place_of(key)));
            had_one |= records.len() < before;
        }
        had_one
    }

    fn keys(&self) -> impl Iterator<Item = &str> {
        self.patches.iter().map(|patch| patch.key.as_str())
    }

    /// Whether the switch to `target` itself takes the patches to another place. Nub's and
    /// pnpm's own steps move the ones between those two.
    fn moves_to(&self, target: &str) -> bool {
        match self.home {
            Home::YarnRanges => true,
            Home::Manifest => false,
            Home::PnpmObject | Home::PnpmWorkspace => matches!(target, "npm" | "bun"),
        }
    }

    /// Reject `target` in this `version` where it would install a package without its patch.
    pub(super) fn refuse_to_drop(&self, target: &str, version: &str) -> Result<()> {
        if self.patches.is_empty() {
            return Ok(());
        }
        let go_on = match self.home {
            Home::YarnRanges => {
                "put the version in the place of each `patch:` range in package.json"
            }
            Home::Manifest => "take them out of patchedDependencies in package.json",
            Home::PnpmObject => "take them out of pnpm.patchedDependencies in package.json",
            Home::PnpmWorkspace => "take them out of patchedDependencies in pnpm-workspace.yaml",
        };
        let is_yarn_1 = nub_core::pm::resolve::yarn_range_major(version) == Some(1);
        let keys = self.keys().collect::<Vec<_>>().join("\n  ");
        let (why, which, packages) = match target {
            "npm" if !super::is_npm_12(version) => ("can't patch packages", "these", keys),
            "yarn" if is_yarn_1 => ("can't patch packages", "these", keys),
            "yarn" => ("doesn't read patchedDependencies", "these", keys),
            "npm" | "bun" if !self.from_elsewhere.is_empty() => (
                match target {
                    "npm" => "only patches packages from a registry",
                    _ => "needs another key for packages that aren't from a registry",
                },
                "these from elsewhere",
                self.from_elsewhere.join("\n  "),
            ),
            _ => return Ok(()),
        };
        let others: &[_] = match self.from_elsewhere.is_empty() {
            true => &["npm@12", "pnpm", "bun", "nub"],
            false => &["pnpm", "nub"],
        };
        let is_another = |other: &&str| !other.starts_with(self.from.display());
        let others: Vec<_> = others.iter().copied().filter(is_another).collect();
        let again = match target {
            "bun" => " `bun patch` can patch the packages again after the switch.",
            _ => "",
        };
        bail!(
            "{target} {version} {why}, and this project patches {which}:\n  {packages}\n\
             Pick another manager: nub pm use {}.\n\
             To go on without the patches, {go_on} first.{again}",
            others.join(" | ")
        );
    }

    /// Write the patches as `target` reads them. `true` if `pnpm-workspace.yaml` had them,
    /// which stays as it is until the switch can't fail any more.
    pub(super) fn write(&self, root: &Path, target: &str) -> Result<bool> {
        write_ranges(root, &self.ranges_in)?;
        let moves = self.moves_to(target);
        let is_renamed = |patch: &Patch| !patch.next.iter().eq([&patch.key]);
        let rewrites = !self.patches.is_empty() && (moves || self.patches.iter().any(is_renamed));
        let removes = !moves && !self.unused.is_empty();
        if !rewrites && !removes {
            self.note_unused();
            return Ok(false);
        }
        edit_manifest_at(root, |manifest| {
            if self.home == Home::PnpmObject
                && let Some(Value::Object(pnpm)) = manifest.get_mut("pnpm")
            {
                pnpm.shift_remove(FIELD);
                if pnpm.is_empty() {
                    manifest.shift_remove("pnpm");
                }
            }
            let declared = manifest.entry(FIELD).or_insert_with(|| json!({}));
            if !declared.is_object() {
                *declared = json!({});
            }
            let Value::Object(declared) = declared else {
                return;
            };
            let mut patches: BTreeMap<_, _> = self
                .patches
                .iter()
                .map(|it| (it.key.as_str(), it))
                .collect();
            let of = |patch: &Patch| -> Vec<(String, Value)> {
                let next = patch.next.iter();
                next.map(|key| (key.clone(), json!(patch.file))).collect()
            };
            // Each stays where it is in the field.
            for (key, file) in std::mem::take(declared) {
                match patches.remove(key.as_str()) {
                    Some(patch) => declared.extend(of(patch)),
                    None if self.unused.contains(&place_of(&key)) => {}
                    None => {
                        declared.insert(key, file);
                    }
                }
            }
            declared.extend(patches.into_values().flat_map(of));
            if declared.is_empty() {
                manifest.shift_remove(FIELD);
            }
        })?;
        let from = match self.home {
            Home::YarnRanges => "from Yarn's patches",
            Home::PnpmObject => "from pnpm.patchedDependencies",
            Home::PnpmWorkspace => "from pnpm-workspace.yaml",
            Home::Manifest => "as the new package manager reads them",
        };
        if rewrites {
            println!("  package.json: patchedDependencies written {from}");
        }
        self.note_unused();
        Ok(moves && self.home == Home::PnpmWorkspace)
    }

    fn note_unused(&self) {
        for place in &self.unused {
            println!("  note: {place} patched nothing in the lockfile, so its patch is left out");
        }
    }
}

/// Where the project declares the patch under `key`.
fn place_of(key: &str) -> String {
    format!("{FIELD}.{key}")
}

/// The name by which `target` finds the patch of `pkg`.
fn name_for<'a>(target: &str, pkg: &'a LockedPackage) -> &'a str {
    match target {
        "npm" => &pkg.name,
        _ => pkg.registry_name(),
    }
}

/// The patches that the project at `root` declares for its own package manager, `role`, by
/// their keys.
fn declared(root: &Path, role: Role) -> Result<(Home, BTreeMap<String, String>)> {
    let none = (Home::Manifest, BTreeMap::new());
    // One that can't be read is the next step's error.
    let Ok(manifest) = read_manifest(root) else {
        return Ok(none);
    };
    let files = |field: Option<&Value>| -> BTreeMap<String, String> {
        let entries = field.and_then(Value::as_object).into_iter().flatten();
        entries
            .filter_map(|(key, file)| Some((key.clone(), file.as_str()?.to_string())))
            .collect()
    };
    Ok(match role {
        // The field is another package manager's here.
        Role::Yarn => none,
        Role::Npm if super::manifest_extensions(role, root, &manifest).is_none() => none,
        Role::Npm | Role::Bun | Role::Nub => (Home::Manifest, files(manifest.extra.get(FIELD))),
        Role::Pnpm => {
            let own = manifest.extra.get("pnpm").and_then(|pnpm| pnpm.get(FIELD));
            // pnpm 10 leaves those in the workspace's file out then.
            if own.is_some() && aube_util::engine_context().pnpm_reads_manifest {
                return Ok((Home::PnpmObject, files(own)));
            }
            let yaml = super::use_nub::read_workspace_yaml(root)?;
            let own = yaml.as_ref().and_then(|yaml| yaml.get(FIELD));
            (Home::PnpmWorkspace, files(own))
        }
    })
}
