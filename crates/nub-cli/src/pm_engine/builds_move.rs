//! What a project decided about builds, taken along when it changes its package manager. Each
//! of them reads that in a field of its own.
//!
//! An approval never gets wider on the way. Where the next field has no form for it, it stays
//! behind with a line that names it. The field it comes from isn't changed.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use anyhow::Result;
use aube_lockfile::LockfileGraph;
use aube_manifest::{AllowBuildRaw, PackageJson, ROOT_ALLOW_SCRIPTS_KEY};
use aube_scripts::{pattern_matches, split_name_and_versions};
use serde_json::{Map, Value, json};

use super::use_align::read_manifest;
use super::use_nub::{PnpmFiles, fold_build_lists, place_in_pnpm};
use super::{pnpm_settings, present};

/// Where a package manager reads which packages may build.
#[derive(Clone, Copy, PartialEq)]
pub(crate) enum BuildsField {
    /// The settings that pnpm has for it. A name there is for what a registry has, and an
    /// entry can also be for one version or one source.
    Pnpm,
    /// `allowScripts`, with the same entries. npm reads it, and Nub in every project.
    AllowScripts,
    /// Bun's `trustedDependencies`, a list of names. One approves every version, and also what
    /// a project has from elsewhere under that name.
    TrustedDependencies,
    /// `built` in `dependenciesMeta`, for Yarn 2 and later. An entry is for a name or for an
    /// exact version, wherever the package comes from, and the one for the version goes first.
    DependenciesMeta,
}

impl BuildsField {
    pub(crate) fn of(manager: &str, version: &str) -> Self {
        let yarn_1 = || nub_core::pm::resolve::yarn_range_major(version) == Some(1);
        match manager {
            "pnpm" => Self::Pnpm,
            "bun" => Self::TrustedDependencies,
            "yarn" if !yarn_1() => Self::DependenciesMeta,
            _ => Self::AllowScripts,
        }
    }
}

struct Decision {
    approved: bool,
    /// The setting or the file that has it.
    place: String,
}

/// What a project decided about builds, by the rules of the package manager it has.
pub(crate) struct BuildsMove {
    from: BuildsField,
    /// By the package, as pnpm names one in its settings.
    decided: BTreeMap<String, Decision>,
    /// Every place that has a say in it. An empty list of approvals has: nothing builds then.
    places: Vec<String>,
    /// The names of what the projects have from elsewhere than a registry, where a name
    /// doesn't approve that.
    from_elsewhere: BTreeSet<String>,
}

impl BuildsMove {
    /// The engine's brand preflight must already have run. `locked` is the lockfile that gets
    /// converted.
    pub(crate) fn find(root: &Path, locked: Option<&LockfileGraph>) -> Result<Self> {
        let own = read_manifest(root)?;
        let listed = aube_workspace::find_workspace_packages(root).map_err(present::carry)?;
        let projects = std::iter::once(root).chain(listed.iter().map(PathBuf::as_path));
        let projects: Vec<_> = projects.filter_map(|dir| read_manifest(dir).ok()).collect();

        let mut found = Self {
            from: BuildsField::AllowScripts,
            decided: BTreeMap::new(),
            places: Vec::new(),
            from_elsewhere: BTreeSet::new(),
        };
        let context = aube_util::engine_context();
        if context.read_branded_pnpm_config {
            found.from = BuildsField::Pnpm;
            let files = PnpmFiles::read(root)?;
            for field in pnpm_settings::build_settings_of(root) {
                if let Some((value, in_yaml)) = files.get(field) {
                    let setting = Map::from_iter([(field.to_string(), value.clone())]);
                    let builds = fold_build_lists(&setting).into_iter();
                    let builds = builds.filter_map(|(key, it)| Some((key, it.as_bool()?)));
                    let place = place_in_pnpm(field, in_yaml);
                    found.add(builds, &place, field.starts_with("onlyBuilt"));
                }
            }
        } else if context.read_bun_config {
            found.from = BuildsField::TrustedDependencies;
            for list in projects.iter().filter_map(PackageJson::declared_trust) {
                // One with a version is no package's name, so it approves nothing.
                let names = list.into_iter().filter(|it| version_of(it).is_empty());
                found.add(names.map(|it| (it, true)), "trustedDependencies", true);
            }
        } else if context.is_yarn_berry() {
            found.from = BuildsField::DependenciesMeta;
            for approved in [true, false] {
                let packages = own.dependencies_meta_built(approved).into_iter();
                let builds = packages.map(|it| (it, approved));
                found.add(builds, "dependenciesMeta", false);
            }
        } else {
            let builds = own.pnpm_allow_builds().into_iter();
            let builds = builds.filter_map(|(key, it)| match it {
                AllowBuildRaw::Bool(approved) => Some((key, approved)),
                AllowBuildRaw::Other(_) => None,
            });
            found.add(builds, ROOT_ALLOW_SCRIPTS_KEY, false);
        }

        // An approval says nothing beside a denial of the whole package.
        let denied: Vec<_> = found.keys(|_, it| !it.approved);
        let is_void = |key: &str| denied.iter().any(|it| denies(it, package_of(key)));
        found
            .decided
            .retain(|key, it| !it.approved || !is_void(key));

        if matches!(found.from, BuildsField::Pnpm | BuildsField::AllowScripts) {
            let locked = locked.iter().flat_map(|graph| {
                let rows = graph.importers.values().flatten();
                rows.filter(|row| {
                    let package = graph.packages.get(&row.dep_path);
                    package.is_some_and(|package| package.local_source.is_some())
                })
            });
            // There's no lockfile to convert in a switch to Yarn 2 and later.
            let asked = projects.iter().flat_map(|it| {
                let ranges = it.dependencies.iter().chain(&it.dev_dependencies);
                ranges.chain(&it.optional_dependencies)
            });
            let asked = asked.filter(|(_, range)| aube_resolver::is_non_registry_specifier(range));
            let names = asked
                .map(|(name, _)| name)
                .chain(locked.map(|row| &row.name));
            found.from_elsewhere = names.cloned().collect();
        }
        Ok(found)
    }

    /// A later one wins, as `allowBuilds` does over pnpm's lists. `even_empty` is for a list
    /// that nothing builds without.
    fn add(&mut self, builds: impl Iterator<Item = (String, bool)>, place: &str, even_empty: bool) {
        let mut builds = builds.peekable();
        if builds.peek().is_none() && !even_empty {
            return;
        }
        if !self.places.iter().any(|it| it == place) {
            self.places.push(place.to_string());
        }
        self.decided.extend(builds.map(|(key, approved)| {
            let place = place.to_string();
            (key, Decision { approved, place })
        }));
    }

    fn keys(&self, takes: impl Fn(&str, &Decision) -> bool) -> Vec<String> {
        let these = self.decided.iter().filter(|(key, it)| takes(key, it));
        these.map(|(key, _)| key.clone()).collect()
    }

    /// The places of `keys`.
    fn places_of(&self, keys: &[String]) -> String {
        let has = |place: &&String| keys.iter().any(|key| self.decided[key].place == **place);
        let places: Vec<_> = self.places.iter().filter(has).cloned().collect();
        places.join(" and ")
    }

    /// Such as "denied builds from pnpm-workspace.yaml".
    fn described(&self, keys: &[String]) -> String {
        let any = |approved| {
            keys.iter()
                .any(|key| self.decided[key].approved == approved)
        };
        let which = match (any(true), any(false)) {
            (true, true) => "approved and denied",
            (true, false) => "approved",
            (false, _) => "denied",
        };
        format!("{which} builds from {}", self.places_of(keys))
    }

    /// Adds it to `to`, which the next package manager reads, in the `package.json` at `root`.
    /// What is there already stays, unless it's denied.
    pub(crate) fn write(&self, root: &Path, to: BuildsField) -> Result<()> {
        use BuildsField::{AllowScripts, DependenciesMeta, Pnpm, TrustedDependencies};
        // The switch to pnpm moves `allowScripts` itself, whoever wrote it.
        let moves_on = self.from == AllowScripts && to == Pnpm;
        if self.places.is_empty() || to == self.from || moves_on {
            return Ok(());
        }
        let mut lines = Vec::new();
        nub_core::pm::resolve::edit_manifest_at(root, |manifest| {
            let rest = match to {
                TrustedDependencies => self.trust(manifest, &mut lines),
                DependenciesMeta => self.mark(manifest, &mut lines),
                AllowScripts | Pnpm => self.keys(|_, _| true),
            };
            if rest.is_empty() || self.from == AllowScripts {
                return;
            }
            let before = manifest.get(ROOT_ALLOW_SCRIPTS_KEY).cloned();
            let field = manifest.entry(ROOT_ALLOW_SCRIPTS_KEY);
            if let Some(scripts) = field.or_insert_with(|| json!({})).as_object_mut() {
                for key in &rest {
                    decide(scripts, key, self.decided[key].approved);
                }
            }
            if manifest.get(ROOT_ALLOW_SCRIPTS_KEY) != before.as_ref() {
                let field = match to {
                    Pnpm => "allowBuilds",
                    _ => "package.json: allowScripts",
                };
                let builds = self.described(&rest);
                lines.push(format!("{field} written with the {builds}"));
            }
        })?;
        for line in lines {
            println!("  {line}");
        }
        Ok(())
    }

    /// Writes Bun's list, and returns what else there is to write. Bun has no denials.
    fn trust(&self, manifest: &mut Map<String, Value>, lines: &mut Vec<String>) -> Vec<String> {
        const FIELD: &str = "trustedDependencies";
        let denied = self.keys(|_, it| !it.approved);
        let is_denied = |name: &str| denied.iter().any(|key| denies(package_of(key), name));
        let is_name_enough = |key: &String| {
            version_of(key).is_empty()
                && !key.contains('*')
                && !is_denied(key)
                && !self.from_elsewhere.contains(key)
        };
        let approved = self.keys(|_, it| it.approved).into_iter();
        let (names, mut left_out): (Vec<_>, Vec<_>) = approved.partition(is_name_enough);
        left_out.retain(|key| !names.iter().any(|name| name == package_of(key)));

        let list = manifest.get(FIELD).and_then(Value::as_array).cloned();
        if !names.is_empty() {
            let places = self.places_of(&names);
            lines.push(format!("package.json: {FIELD} written from {places}"));
        } else if list.is_none() {
            // Bun would go by a list of its own without this one.
            let places = self.places.join(" and ");
            lines.push(format!(
                "package.json: {FIELD} = [], with no package approved by name in {places}"
            ));
        }
        let mut list = list.unwrap_or_default();
        let withdrawn = list.extract_if(.., |it| it.as_str().is_some_and(is_denied));
        let withdrawn: Vec<_> = withdrawn
            .filter_map(|it| Some(it.as_str()?.into()))
            .collect();
        if !withdrawn.is_empty() {
            let (names, places) = (quoted(&withdrawn), self.places_of(&denied));
            lines.push(format!("{FIELD}: removed {names}, denied in {places}"));
        }
        let why = "a name there approves every version and source";
        lines.extend(line_for_left_out(FIELD, &left_out, why));
        for name in names {
            if !list.iter().any(|it| *it == name) {
                list.push(json!(name));
            }
        }
        manifest.insert(FIELD.into(), Value::Array(list));
        denied
    }

    /// Writes `built` for Yarn, and returns the denials that it has no form for.
    fn mark(&self, manifest: &mut Map<String, Value>, lines: &mut Vec<String>) -> Vec<String> {
        const FIELD: &str = "dependenciesMeta";
        let is_exact = |it: &str| node_semver::Version::parse(it.trim()).is_ok();
        let fits = |key: &str, it: &Decision| {
            let (name, versions) = split_name_and_versions(key);
            !name.contains('*')
                && (versions.is_empty() || versions.split("||").all(is_exact))
                && !(it.approved && self.from_elsewhere.contains(name))
        };
        let written = self.keys(fits);
        if !written.is_empty() {
            let field = manifest.entry(FIELD).or_insert_with(|| json!({}));
            if let Some(metas) = field.as_object_mut() {
                for key in &written {
                    for version in version_of(key).split("||").map(str::trim) {
                        let entry = match version {
                            "" => key.clone(),
                            _ => format!("{}@{version}", package_of(key)),
                        };
                        let meta = metas.entry(entry).or_insert_with(|| json!({}));
                        if let Some(meta) = meta.as_object_mut() {
                            decide(meta, "built", self.decided[key].approved);
                        }
                    }
                }
            }
            let written = self.described(&written);
            lines.push(format!("package.json: {FIELD} written with the {written}"));
        }
        let left_out = self.keys(|key, it| it.approved && !fits(key, it));
        let why = "an entry there approves every source";
        lines.extend(line_for_left_out(FIELD, &left_out, why));
        self.keys(|key, it| !it.approved && !fits(key, it))
    }
}

/// The package that `key` is for.
fn package_of(key: &str) -> &str {
    split_name_and_versions(key).0
}

/// The versions or the source that `key` is for alone.
fn version_of(key: &str) -> &str {
    split_name_and_versions(key).1
}

/// Whether the denial `key` is for all of `package`.
fn denies(key: &str, package: &str) -> bool {
    pattern_matches(key, package, "").unwrap_or(false)
}

/// Sets `key`, in a field that Nub reads in every project. So a denial there counted in this one
/// as well, and it stays.
fn decide(field: &mut Map<String, Value>, key: &str, approved: bool) {
    if !approved || field.get(key) != Some(&json!(false)) {
        field.insert(key.into(), json!(approved));
    }
}

fn line_for_left_out(field: &str, keys: &[String], why: &str) -> Option<String> {
    let line = format!("{field}: left out {}, as {why}", quoted(keys));
    (!keys.is_empty()).then_some(line)
}

fn quoted(keys: &[String]) -> String {
    let quoted: Vec<_> = keys.iter().map(|it| format!("`{it}`")).collect();
    quoted.join(", ")
}
